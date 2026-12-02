# `rvisor-image` Storage Guest Workload Benchmarks (`native | runsc | rvisor`)

Reproducible three-column (`native | runsc | rvisor`) storage guest workload benchmarks comparing native Linux, gVisor's `runsc` (`--platform=systrap`) and `rvisor-warden`, per `AGENTS.md` ("gVisor is the comparison point"). Runs the exact same static musl x86-64 ELF workload binary interleaved across columns in one invocation on the same host.

## Command

```sh
RVISOR_WARDEN_BIN=<path to rvisor-warden> \
  cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/storage_runsc_bench.rs`](tests/storage_runsc_bench.rs). Without `RVISOR_WARDEN_BIN` the `rvisor` column is empty with the reason. `RVISOR_WARDEN_PLATFORM` picks the warden's `--platform` (default `systrap`); `RVISOR_RUNSC_PLATFORM` does the same for `runsc`.

What each column runs:

- **native:** the binary on the host, against the fixture tree materialized out of the `RVIM` image onto the host file system (`ext4`).
- **`runsc`:** the same binary against the same host tree. `rootfs`: `--overlay2=none do -quiet -force-overlay=false` (directfs to host `ext4`, writes and `fsync` reach the disk); `volume`: the same plus `-volume=<dir>`; `coldstart`: plain `runsc do -quiet`.
- **`rvisor`:** `rvisor-warden --platform systrap --image <image_id> --blob-dir <store> -- /bin/storage_workload ...`. The fixture image holds the workload binary, `/fixture` (the tree) and an empty `/rw`; the warden serves it as the guest's `/` through `ExtentFs` over the `LocalDirStore` data blobs with an in-memory copy-up overlay, and loads the binary from it. `rootfs` reads come from the image and its writes go to the overlay (`/rw`, memory: `fsync` reaches no disk); `volume` runs on the warden's tmpfs `/tmp` (record locks included), because the warden has no shared-volume mount yet; `coldstart` reads `/fixture/usr/lib/payload.bin` from the image.
- **Cold vs warm** (`coldstart`): before each cold iteration the host page cache of the payload's backing file is dropped with `POSIX_FADV_DONTNEED` (native and `runsc`: the host file; `rvisor`: the payload's data blob file in the store); before each warm one it is read on the host. Every `rvisor` boot is a new warden process, so the guest page cache starts empty in both cases.

---

## Three columns, warden and bench at `main` `71412487` (2026-11-29, evening)

- **Command:** `RVISOR_WARDEN_BIN=<warden> timeout 3000 cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1`, three invocations back to back, all exit `0` (`1 passed; 0 failed`). Each invocation runs 3 interleaved rounds, so each cell has 9 samples. 1-minute load average at the start and end of each invocation: 57 → 72, 72 → 70, 70 → 62.
- **Commit:** `main` at `71412487` (includes #273 `--image`, #372 `fcntl` record and OFD locks and `flock`, #491 this bench). The bench ran from that checkout and the warden was built there with `CARGO_BUILD_JOBS=12 cargo build --release -p rvisor-warden`, run with `--platform systrap` (KVM on this host is nested).
- **Toolchain & build profile, machine, `runsc`:** as in the superseded section below (`rustc 1.100.0`, `--release`, the same 66,752-byte `musl-gcc -O2 -static` workload; AMD Ryzen 9 9950X3D, 32 threads, WSL2 Linux `6.18.58.1`, `ext4` on a virtual disk, shared and loaded; `runsc release-20261123.2 --platform=systrap`).

### Table (median [min .. max] over 9 samples)

The "vs" columns compare medians, in the metric's direction. Where the two `[min .. max]` ranges overlap, nothing is decided. Where `rvisor` does different work, the ratio is left out.

| Metric | native | `runsc` | `rvisor` | `runsc` vs native | `rvisor` vs `runsc` |
|---|---|---|---|---|---|
| `rootfs_seq_read_mibs` (4 MiB, 64 KiB reads) | 7890 MiB/s [6336 .. 10510] | 1303 [359 .. 2057] | 320 [157 .. 491] | 6.05x slower | 4.07x slower, ranges overlap |
| `rootfs_rand_read_us` (1,000 x 4 KiB `pread`) | 0.66 µs [0.43 .. 3.85] | 42.9 [13.8 .. 57.0] | 33.8 [4.4 .. 116.5] | 65x slower | 1.27x faster, ranges overlap |
| `rootfs_walk_ms` (200 files `readdir` + `lstat`) | 0.97 ms [0.80 .. 11.80] | 67.2 [51.0 .. 131.4] | 11.7 [1.9 .. 38.1] | 69x slower | 5.76x faster |
| `rootfs_small_write_us` (200 x 4 KiB create+write) | 109.5 µs [43.4 .. 248.0] | 815.5 [513.2 .. 3398.3] | 101.3 [15.7 .. 394.7] (memory overlay) | 7.45x slower | not the same work |
| `rootfs_small_fsync_us` (50 x 4 KiB write+`fsync`) | 7012 µs [4222 .. 37306] | 6287 [2813 .. 34832] | 76.7 [19.8 .. 649.1] (memory overlay; no disk) | 1.12x faster, ranges overlap | not the same work (no disk) |
| `vol_lock_write_unlock_us` (200 x `fcntl(F_SETLKW)` + 4 KiB `pwrite` + unlock) | 3.58 µs [2.41 .. 20.47] | 110.0 [40.0 .. 606.0] | 20.1 [8.0 .. 412.2] (tmpfs `/tmp`) | 30.8x slower | not the same work |
| `vol_lock_write_fsync_us` (50 x the same + `fdatasync`) | 1012 µs [662 .. 1874] | 1741 [1012 .. 2300] | 14.1 [11.2 .. 607.6] (tmpfs `/tmp`; no disk) | 1.72x slower, ranges overlap | not the same work (no disk) |
| `vol_create_tree_ms` (500 x 1 KiB in 20 dirs) | 84.6 ms [37.8 .. 191.6] | 388.2 [271.4 .. 1231.5] | 121.3 [8.4 .. 331.2] (tmpfs `/tmp`) | 4.59x slower | not the same work |
| `vol_seq_rw_mibs` (4 MiB write + verified read) | 1369 MiB/s [436 .. 2793] | 458 [185 .. 870] | 456 [181 .. 2081] (tmpfs `/tmp`) | 2.99x slower, ranges overlap | not the same work |
| `coldstart_cold_wall_ms` (spawn + 4 MiB read + exit, host cache dropped) | 4.23 ms [2.65 .. 11.02] | 204.1 [81.5 .. 477.3] | 44.7 [22.1 .. 110.1] | 48x slower | 4.57x faster, ranges overlap |
| `coldstart_cold_read_ms` (in-guest part of the above) | 3.29 ms [2.10 .. 3.80] | 10.27 [6.43 .. 40.11] | 16.73 [12.03 .. 51.64] | 3.13x slower | 1.63x slower, ranges overlap |
| `coldstart_warm_wall_ms` (spawn + 4 MiB read + exit, host cache warm) | 1.26 ms [0.93 .. 4.95] | 141.6 [72.8 .. 266.9] | 33.4 [19.4 .. 67.7] | 113x slower | 4.24x faster |
| `coldstart_warm_read_ms` (in-guest part of the above) | 0.540 ms [0.357 .. 0.639] | 4.72 [2.94 .. 7.57] | 12.54 [9.71 .. 16.59] | 8.74x slower | 2.66x slower |

(`rootfs_seq_read_ms` is the same measurement as `rootfs_seq_read_mibs` and is in the raw output.)

### What it shows

- **The lock cells now run.** With #372, `fcntl(F_SETLKW)` succeeds in the guest: no `_error` line was printed, the `rvisor` column has no gaps, and every checksum and count verified in all three columns.
- **Lock cells are not like-for-like.** Under `rvisor`, the guest locks and writes a file on the warden's tmpfs `/tmp`: the lock is the warden's own, the `pwrite` lands in memory, and `fdatasync` has no disk under it. Under `runsc`, the file is on the `-volume=<dir>` host mount: the `pwrite` goes to the host file and `fdatasync` reaches the host disk. As far as I know, gVisor keeps record locks in the sentry and does not take them on the host file, so the lock itself is in-sandbox in both runtimes; neither column measures a lock that another sandbox would see. The write half differs, so the table gives no ratio, and `vol_lock_write_fsync_us` measures no disk at all for `rvisor`.
- **Decided in this run (direction only; ranges separate):** the metadata walk is faster under `rvisor` (11.7 against 67.2 ms). `rvisor` answers `readdir` and `lstat` from the image index in memory, while `runsc` makes a host call per entry. Warm start-up plus teardown is faster under `rvisor-warden --image` than under `runsc do` with this bench's flags (33.4 against 141.6 ms). The warm in-guest read of the 4 MiB image file is slower under `rvisor` (12.5 against 4.7 ms).
- **Not decided in this run:** cold-start wall time is 4.57x faster by median, but the ranges overlap (`rvisor` max 110.1 ms, `runsc` min 81.5 ms), unlike in the superseded section. Sequential and random reads, cold in-guest read: ranges overlap.
- **Factors move with load.** This run was at a 1-minute load of 57 to 72; the superseded section has runs at 91 to 133 and 34 to 36 with different factors in the same directions.

### Gaps

- **Shared-volume mount:** the warden still has no host-backed or volume mount, so the `volume` cells run on tmpfs `/tmp` and are labelled that way.

### Not measured

- `rvisor` through `rvisor-worker-pager` (`PagerClientBlobStore`) instead of `LocalDirStore`, `--platform kvm` (nested here), a quiet host, arm64.

### Raw output

Invocation 1:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=816ab2b645a9c8cb8c1ad353c242c705229e14baf0759d84dadbfb606921353e6f (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=22.92 ms, materialize=1140.79 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=7016.694 rootfs_seq_read_ms=0.570 rootfs_rand_read_us=0.989 rootfs_walk_ms=0.969 rootfs_small_write_us=82.296 rootfs_small_fsync_us=5060.977 vol_lock_write_unlock_us=20.474 vol_lock_write_fsync_us=1545.763 vol_create_tree_ms=57.182 vol_seq_rw_mibs=1387.703 coldstart_cold_wall_ms=3.150 coldstart_cold_read_ms=2.607 coldstart_warm_wall_ms=1.212 coldstart_warm_read_ms=0.514
  [runsc  run 1/3] rootfs_seq_read_mibs=1303.230 rootfs_seq_read_ms=3.069 rootfs_rand_read_us=33.608 rootfs_walk_ms=107.482 rootfs_small_write_us=572.575 rootfs_small_fsync_us=8879.357 vol_lock_write_unlock_us=89.400 vol_lock_write_fsync_us=2299.847 vol_create_tree_ms=388.219 vol_seq_rw_mibs=422.678 coldstart_cold_wall_ms=247.580 coldstart_cold_read_ms=10.622 coldstart_warm_wall_ms=230.578 coldstart_warm_read_ms=2.943
  [rvisor run 1/3] rootfs_seq_read_mibs=212.786 rootfs_seq_read_ms=18.798 rootfs_rand_read_us=5.580 rootfs_walk_ms=3.462 rootfs_small_write_us=200.117 rootfs_small_fsync_us=627.030 vol_lock_write_unlock_us=412.221 vol_lock_write_fsync_us=607.585 vol_create_tree_ms=219.298 vol_seq_rw_mibs=424.091 coldstart_cold_wall_ms=60.775 coldstart_cold_read_ms=36.823 coldstart_warm_wall_ms=19.351 coldstart_warm_read_ms=9.712
  [native run 2/3] rootfs_seq_read_mibs=10509.721 rootfs_seq_read_ms=0.381 rootfs_rand_read_us=0.429 rootfs_walk_ms=0.796 rootfs_small_write_us=74.365 rootfs_small_fsync_us=37305.774 vol_lock_write_unlock_us=2.407 vol_lock_write_fsync_us=719.476 vol_create_tree_ms=40.671 vol_seq_rw_mibs=2793.458 coldstart_cold_wall_ms=2.975 coldstart_cold_read_ms=2.372 coldstart_warm_wall_ms=0.932 coldstart_warm_read_ms=0.435
  [runsc  run 2/3] rootfs_seq_read_mibs=2056.834 rootfs_seq_read_ms=1.945 rootfs_rand_read_us=42.861 rootfs_walk_ms=71.831 rootfs_small_write_us=1208.485 rootfs_small_fsync_us=6463.001 vol_lock_write_unlock_us=132.597 vol_lock_write_fsync_us=1886.747 vol_create_tree_ms=320.884 vol_seq_rw_mibs=185.173 coldstart_cold_wall_ms=477.270 coldstart_cold_read_ms=40.114 coldstart_warm_wall_ms=266.890 coldstart_warm_read_ms=7.573
  [rvisor run 2/3] rootfs_seq_read_mibs=157.037 rootfs_seq_read_ms=25.472 rootfs_rand_read_us=85.512 rootfs_walk_ms=11.655 rootfs_small_write_us=101.284 rootfs_small_fsync_us=49.634 vol_lock_write_unlock_us=9.735 vol_lock_write_fsync_us=14.132 vol_create_tree_ms=212.306 vol_seq_rw_mibs=341.095 coldstart_cold_wall_ms=60.843 coldstart_cold_read_ms=19.659 coldstart_warm_wall_ms=40.618 coldstart_warm_read_ms=15.015
  [native run 3/3] rootfs_seq_read_mibs=6336.182 rootfs_seq_read_ms=0.631 rootfs_rand_read_us=0.624 rootfs_walk_ms=1.776 rootfs_small_write_us=43.430 rootfs_small_fsync_us=11656.800 vol_lock_write_unlock_us=3.726 vol_lock_write_fsync_us=987.212 vol_create_tree_ms=37.774 vol_seq_rw_mibs=2070.044 coldstart_cold_wall_ms=4.960 coldstart_cold_read_ms=3.641 coldstart_warm_wall_ms=4.037 coldstart_warm_read_ms=0.588
  [runsc  run 3/3] rootfs_seq_read_mibs=359.299 rootfs_seq_read_ms=11.133 rootfs_rand_read_us=57.013 rootfs_walk_ms=77.044 rootfs_small_write_us=940.385 rootfs_small_fsync_us=6287.159 vol_lock_write_unlock_us=204.564 vol_lock_write_fsync_us=1552.760 vol_create_tree_ms=380.530 vol_seq_rw_mibs=612.994 coldstart_cold_wall_ms=261.097 coldstart_cold_read_ms=10.272 coldstart_warm_wall_ms=99.835 coldstart_warm_read_ms=6.896
  [rvisor run 3/3] rootfs_seq_read_mibs=362.725 rootfs_seq_read_ms=11.028 rootfs_rand_read_us=116.453 rootfs_walk_ms=35.321 rootfs_small_write_us=381.621 rootfs_small_fsync_us=649.120 vol_lock_write_unlock_us=263.580 vol_lock_write_fsync_us=12.457 vol_create_tree_ms=331.195 vol_seq_rw_mibs=308.710 coldstart_cold_wall_ms=110.073 coldstart_cold_read_ms=51.641 coldstart_warm_wall_ms=67.717 coldstart_warm_read_ms=16.586

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 7016.7 MiB/s [6336.2 .. 10509.7] | 1303.2 MiB/s [359.3 .. 2056.8] | 212.8 MiB/s [157.0 .. 362.7] | 5.38x slower | 6.12x slower (ranges overlap) |
| rootfs_seq_read_ms (4 MiB total) | 0.570 ms [0.381 .. 0.631] | 3.069 ms [1.945 .. 11.133] | 18.798 ms [11.028 .. 25.472] | 5.38x slower | 6.12x slower (ranges overlap) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.62 us/op [0.43 .. 0.99] | 42.86 us/op [33.61 .. 57.01] | 85.51 us/op [5.58 .. 116.45] | 68.70x slower | 2.00x slower (ranges overlap) |
| rootfs_walk_ms (200 nested files lstat) | 0.969 ms [0.796 .. 1.776] | 77.044 ms [71.831 .. 107.482] | 11.655 ms [3.462 .. 35.321] | 79.49x slower | 6.61x faster |
| rootfs_small_write_us (200 x 4 KiB create+write) | 74.36 us/file [43.43 .. 82.30] | 940.38 us/file [572.57 .. 1208.49] | 200.12 us/file [101.28 .. 381.62] (into the image's in-memory copy-up overlay) | 12.65x slower | not the same work |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 11656.8 us/file [5061.0 .. 37305.8] | 6463.0 us/file [6287.2 .. 8879.4] | 627.0 us/file [49.6 .. 649.1] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 1.80x faster (ranges overlap) | not the same work |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 3.73 us/txn [2.41 .. 20.47] | 132.60 us/txn [89.40 .. 204.56] | 263.58 us/txn [9.74 .. 412.22] (warden tmpfs /tmp, not a shared volume) | 35.59x slower | not the same work |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 987.2 us/txn [719.5 .. 1545.8] | 1886.7 us/txn [1552.8 .. 2299.8] | 14.1 us/txn [12.5 .. 607.6] (warden tmpfs /tmp, not a shared volume; fdatasync reaches no disk) | 1.91x slower | not the same work |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 40.67 ms [37.77 .. 57.18] | 380.53 ms [320.88 .. 388.22] | 219.30 ms [212.31 .. 331.20] (warden tmpfs /tmp, not a shared volume) | 9.36x slower | not the same work |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2070.0 MiB/s [1387.7 .. 2793.5] | 422.7 MiB/s [185.2 .. 613.0] | 341.1 MiB/s [308.7 .. 424.1] (warden tmpfs /tmp, not a shared volume) | 4.90x slower | not the same work |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 3.15 ms [2.97 .. 4.96] | 261.10 ms [247.58 .. 477.27] | 60.84 ms [60.77 .. 110.07] | 82.90x slower | 4.29x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.607 ms [2.372 .. 3.641] | 10.622 ms [10.272 .. 40.114] | 36.823 ms [19.659 .. 51.641] | 4.07x slower | 3.47x slower (ranges overlap) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 1.21 ms [0.93 .. 4.04] | 230.58 ms [99.84 .. 266.89] | 40.62 ms [19.35 .. 67.72] | 190.19x slower | 5.68x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.514 ms [0.435 .. 0.588] | 6.896 ms [2.943 .. 7.573] | 15.015 ms [9.712 .. 16.586] | 13.40x slower | 2.18x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 34.36s
```

Invocation 2:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=81664b8a738b24dade53a1d5833e82d201f4dcc45819fd7e9373f0acd84d62c515 (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=121.17 ms, materialize=1815.16 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=9376.091 rootfs_seq_read_ms=0.427 rootfs_rand_read_us=0.540 rootfs_walk_ms=1.046 rootfs_small_write_us=109.531 rootfs_small_fsync_us=7012.031 vol_lock_write_unlock_us=3.576 vol_lock_write_fsync_us=662.495 vol_create_tree_ms=96.585 vol_seq_rw_mibs=758.746 coldstart_cold_wall_ms=11.017 coldstart_cold_read_ms=3.797 coldstart_warm_wall_ms=4.952 coldstart_warm_read_ms=0.639
  [runsc  run 1/3] rootfs_seq_read_mibs=1703.402 rootfs_seq_read_ms=2.348 rootfs_rand_read_us=54.777 rootfs_walk_ms=50.965 rootfs_small_write_us=815.486 rootfs_small_fsync_us=11761.391 vol_lock_write_unlock_us=92.283 vol_lock_write_fsync_us=1344.112 vol_create_tree_ms=271.350 vol_seq_rw_mibs=869.760 coldstart_cold_wall_ms=321.943 coldstart_cold_read_ms=12.482 coldstart_warm_wall_ms=205.438 coldstart_warm_read_ms=3.077
  [rvisor run 1/3] rootfs_seq_read_mibs=224.496 rootfs_seq_read_ms=17.818 rootfs_rand_read_us=58.934 rootfs_walk_ms=23.946 rootfs_small_write_us=61.668 rootfs_small_fsync_us=109.180 vol_lock_write_unlock_us=217.414 vol_lock_write_fsync_us=17.936 vol_create_tree_ms=153.062 vol_seq_rw_mibs=455.640 coldstart_cold_wall_ms=49.134 coldstart_cold_read_ms=18.220 coldstart_warm_wall_ms=35.474 coldstart_warm_read_ms=12.536
  [native run 2/3] rootfs_seq_read_mibs=8438.178 rootfs_seq_read_ms=0.474 rootfs_rand_read_us=3.854 rootfs_walk_ms=1.041 rootfs_small_write_us=248.032 rootfs_small_fsync_us=9080.561 vol_lock_write_unlock_us=4.373 vol_lock_write_fsync_us=1764.051 vol_create_tree_ms=86.830 vol_seq_rw_mibs=634.024 coldstart_cold_wall_ms=6.258 coldstart_cold_read_ms=2.264 coldstart_warm_wall_ms=1.609 coldstart_warm_read_ms=0.540
  [runsc  run 2/3] rootfs_seq_read_mibs=867.537 rootfs_seq_read_ms=4.611 rootfs_rand_read_us=44.587 rootfs_walk_ms=51.140 rootfs_small_write_us=513.243 rootfs_small_fsync_us=2813.362 vol_lock_write_unlock_us=110.048 vol_lock_write_fsync_us=1011.667 vol_create_tree_ms=384.176 vol_seq_rw_mibs=185.714 coldstart_cold_wall_ms=81.485 coldstart_cold_read_ms=7.808 coldstart_warm_wall_ms=141.558 coldstart_warm_read_ms=6.035
  [rvisor run 2/3] rootfs_seq_read_mibs=332.089 rootfs_seq_read_ms=12.045 rootfs_rand_read_us=5.605 rootfs_walk_ms=4.398 rootfs_small_write_us=33.864 rootfs_small_fsync_us=32.109 vol_lock_write_unlock_us=12.250 vol_lock_write_fsync_us=13.415 vol_create_tree_ms=17.317 vol_seq_rw_mibs=1158.169 coldstart_cold_wall_ms=26.217 coldstart_cold_read_ms=13.555 coldstart_warm_wall_ms=22.606 coldstart_warm_read_ms=11.595
  [native run 3/3] rootfs_seq_read_mibs=7127.825 rootfs_seq_read_ms=0.561 rootfs_rand_read_us=0.800 rootfs_walk_ms=0.962 rootfs_small_write_us=182.549 rootfs_small_fsync_us=7696.136 vol_lock_write_unlock_us=12.724 vol_lock_write_fsync_us=1071.259 vol_create_tree_ms=62.295 vol_seq_rw_mibs=1368.756 coldstart_cold_wall_ms=2.649 coldstart_cold_read_ms=2.098 coldstart_warm_wall_ms=0.941 coldstart_warm_read_ms=0.357
  [runsc  run 3/3] rootfs_seq_read_mibs=1490.055 rootfs_seq_read_ms=2.684 rootfs_rand_read_us=13.792 rootfs_walk_ms=131.396 rootfs_small_write_us=621.835 rootfs_small_fsync_us=3520.416 vol_lock_write_unlock_us=39.971 vol_lock_write_fsync_us=1740.662 vol_create_tree_ms=473.793 vol_seq_rw_mibs=362.177 coldstart_cold_wall_ms=86.126 coldstart_cold_read_ms=6.425 coldstart_warm_wall_ms=152.632 coldstart_warm_read_ms=3.514
  [rvisor run 3/3] rootfs_seq_read_mibs=319.814 rootfs_seq_read_ms=12.507 rootfs_rand_read_us=33.834 rootfs_walk_ms=38.103 rootfs_small_write_us=394.722 rootfs_small_fsync_us=480.200 vol_lock_write_unlock_us=20.123 vol_lock_write_fsync_us=15.389 vol_create_tree_ms=121.309 vol_seq_rw_mibs=180.908 coldstart_cold_wall_ms=44.674 coldstart_cold_read_ms=16.548 coldstart_warm_wall_ms=41.864 coldstart_warm_read_ms=14.612

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 8438.2 MiB/s [7127.8 .. 9376.1] | 1490.1 MiB/s [867.5 .. 1703.4] | 319.8 MiB/s [224.5 .. 332.1] | 5.66x slower | 4.66x slower |
| rootfs_seq_read_ms (4 MiB total) | 0.474 ms [0.427 .. 0.561] | 2.684 ms [2.348 .. 4.611] | 12.507 ms [12.045 .. 17.818] | 5.66x slower | 4.66x slower |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.80 us/op [0.54 .. 3.85] | 44.59 us/op [13.79 .. 54.78] | 33.83 us/op [5.60 .. 58.93] | 55.75x slower | 1.32x faster (ranges overlap) |
| rootfs_walk_ms (200 nested files lstat) | 1.041 ms [0.962 .. 1.046] | 51.140 ms [50.965 .. 131.396] | 23.946 ms [4.398 .. 38.103] | 49.11x slower | 2.14x faster |
| rootfs_small_write_us (200 x 4 KiB create+write) | 182.55 us/file [109.53 .. 248.03] | 621.84 us/file [513.24 .. 815.49] | 61.67 us/file [33.86 .. 394.72] (into the image's in-memory copy-up overlay) | 3.41x slower | not the same work |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 7696.1 us/file [7012.0 .. 9080.6] | 3520.4 us/file [2813.4 .. 11761.4] | 109.2 us/file [32.1 .. 480.2] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 2.19x faster (ranges overlap) | not the same work |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 4.37 us/txn [3.58 .. 12.72] | 92.28 us/txn [39.97 .. 110.05] | 20.12 us/txn [12.25 .. 217.41] (warden tmpfs /tmp, not a shared volume) | 21.10x slower | not the same work |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 1071.3 us/txn [662.5 .. 1764.1] | 1344.1 us/txn [1011.7 .. 1740.7] | 15.4 us/txn [13.4 .. 17.9] (warden tmpfs /tmp, not a shared volume; fdatasync reaches no disk) | 1.25x slower (ranges overlap) | not the same work |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 86.83 ms [62.29 .. 96.58] | 384.18 ms [271.35 .. 473.79] | 121.31 ms [17.32 .. 153.06] (warden tmpfs /tmp, not a shared volume) | 4.42x slower | not the same work |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 758.7 MiB/s [634.0 .. 1368.8] | 362.2 MiB/s [185.7 .. 869.8] | 455.6 MiB/s [180.9 .. 1158.2] (warden tmpfs /tmp, not a shared volume) | 2.09x slower (ranges overlap) | not the same work |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 6.26 ms [2.65 .. 11.02] | 86.13 ms [81.49 .. 321.94] | 44.67 ms [26.22 .. 49.13] | 13.76x slower | 1.93x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.264 ms [2.098 .. 3.797] | 7.808 ms [6.425 .. 12.482] | 16.548 ms [13.555 .. 18.220] | 3.45x slower | 2.12x slower |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 1.61 ms [0.94 .. 4.95] | 152.63 ms [141.56 .. 205.44] | 35.47 ms [22.61 .. 41.86] | 94.83x slower | 4.30x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.540 ms [0.357 .. 0.639] | 3.514 ms [3.077 .. 6.035] | 12.536 ms [11.595 .. 14.612] | 6.51x slower | 3.57x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 24.19s
```

Invocation 3:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=81c0e56e15fb26ef35cee21f2263fd33d8081ee621231ec16eaa0b9c745e64baaf (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=73.60 ms, materialize=1691.90 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=7890.029 rootfs_seq_read_ms=0.507 rootfs_rand_read_us=0.708 rootfs_walk_ms=11.795 rootfs_small_write_us=143.518 rootfs_small_fsync_us=4222.325 vol_lock_write_unlock_us=2.687 vol_lock_write_fsync_us=947.748 vol_create_tree_ms=191.614 vol_seq_rw_mibs=435.552 coldstart_cold_wall_ms=4.417 coldstart_cold_read_ms=3.540 coldstart_warm_wall_ms=1.226 coldstart_warm_read_ms=0.591
  [runsc  run 1/3] rootfs_seq_read_mibs=439.406 rootfs_seq_read_ms=9.103 rootfs_rand_read_us=26.644 rootfs_walk_ms=67.170 rootfs_small_write_us=1282.611 rootfs_small_fsync_us=5500.482 vol_lock_write_unlock_us=83.616 vol_lock_write_fsync_us=1786.702 vol_create_tree_ms=452.509 vol_seq_rw_mibs=551.542 coldstart_cold_wall_ms=168.359 coldstart_cold_read_ms=11.014 coldstart_warm_wall_ms=84.271 coldstart_warm_read_ms=5.862
  [rvisor run 1/3] rootfs_seq_read_mibs=395.952 rootfs_seq_read_ms=10.102 rootfs_rand_read_us=5.329 rootfs_walk_ms=3.815 rootfs_small_write_us=24.918 rootfs_small_fsync_us=30.199 vol_lock_write_unlock_us=8.861 vol_lock_write_fsync_us=11.228 vol_create_tree_ms=11.443 vol_seq_rw_mibs=1065.212 coldstart_cold_wall_ms=23.658 coldstart_cold_read_ms=12.514 coldstart_warm_wall_ms=25.890 coldstart_warm_read_ms=12.196
  [native run 2/3] rootfs_seq_read_mibs=7851.543 rootfs_seq_read_ms=0.509 rootfs_rand_read_us=0.657 rootfs_walk_ms=0.943 rootfs_small_write_us=94.777 rootfs_small_fsync_us=6960.041 vol_lock_write_unlock_us=2.687 vol_lock_write_fsync_us=1873.836 vol_create_tree_ms=88.442 vol_seq_rw_mibs=842.406 coldstart_cold_wall_ms=4.121 coldstart_cold_read_ms=3.285 coldstart_warm_wall_ms=1.446 coldstart_warm_read_ms=0.509
  [runsc  run 2/3] rootfs_seq_read_mibs=547.787 rootfs_seq_read_ms=7.302 rootfs_rand_read_us=38.971 rootfs_walk_ms=60.290 rootfs_small_write_us=630.688 rootfs_small_fsync_us=4327.421 vol_lock_write_unlock_us=159.810 vol_lock_write_fsync_us=2209.601 vol_create_tree_ms=480.599 vol_seq_rw_mibs=458.312 coldstart_cold_wall_ms=86.852 coldstart_cold_read_ms=7.884 coldstart_warm_wall_ms=72.766 coldstart_warm_read_ms=4.307
  [rvisor run 2/3] rootfs_seq_read_mibs=490.543 rootfs_seq_read_ms=8.154 rootfs_rand_read_us=4.415 rootfs_walk_ms=1.891 rootfs_small_write_us=15.718 rootfs_small_fsync_us=19.820 vol_lock_write_unlock_us=7.989 vol_lock_write_fsync_us=11.551 vol_create_tree_ms=8.434 vol_seq_rw_mibs=2080.669 coldstart_cold_wall_ms=22.112 coldstart_cold_read_ms=12.030 coldstart_warm_wall_ms=23.386 coldstart_warm_read_ms=11.847
  [native run 3/3] rootfs_seq_read_mibs=9150.449 rootfs_seq_read_ms=0.437 rootfs_rand_read_us=0.663 rootfs_walk_ms=0.877 rootfs_small_write_us=233.658 rootfs_small_fsync_us=4402.914 vol_lock_write_unlock_us=2.705 vol_lock_write_fsync_us=1011.771 vol_create_tree_ms=84.593 vol_seq_rw_mibs=2097.841 coldstart_cold_wall_ms=4.229 coldstart_cold_read_ms=3.614 coldstart_warm_wall_ms=1.257 coldstart_warm_read_ms=0.543
  [runsc  run 3/3] rootfs_seq_read_mibs=1412.877 rootfs_seq_read_ms=2.831 rootfs_rand_read_us=46.781 rootfs_walk_ms=51.485 rootfs_small_write_us=3398.268 rootfs_small_fsync_us=34832.447 vol_lock_write_unlock_us=605.994 vol_lock_write_fsync_us=1076.644 vol_create_tree_ms=1231.489 vol_seq_rw_mibs=815.593 coldstart_cold_wall_ms=204.124 coldstart_cold_read_ms=8.286 coldstart_warm_wall_ms=101.487 coldstart_warm_read_ms=4.720
  [rvisor run 3/3] rootfs_seq_read_mibs=290.658 rootfs_seq_read_ms=13.762 rootfs_rand_read_us=65.466 rootfs_walk_ms=15.256 rootfs_small_write_us=343.762 rootfs_small_fsync_us=76.736 vol_lock_write_unlock_us=358.091 vol_lock_write_fsync_us=124.212 vol_create_tree_ms=12.774 vol_seq_rw_mibs=707.944 coldstart_cold_wall_ms=34.020 coldstart_cold_read_ms=16.731 coldstart_warm_wall_ms=33.355 coldstart_warm_read_ms=13.538

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 7890.0 MiB/s [7851.5 .. 9150.4] | 547.8 MiB/s [439.4 .. 1412.9] | 396.0 MiB/s [290.7 .. 490.5] | 14.40x slower | 1.38x slower (ranges overlap) |
| rootfs_seq_read_ms (4 MiB total) | 0.507 ms [0.437 .. 0.509] | 7.302 ms [2.831 .. 9.103] | 10.102 ms [8.154 .. 13.762] | 14.40x slower | 1.38x slower (ranges overlap) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.66 us/op [0.66 .. 0.71] | 38.97 us/op [26.64 .. 46.78] | 5.33 us/op [4.41 .. 65.47] | 58.80x slower | 7.31x faster (ranges overlap) |
| rootfs_walk_ms (200 nested files lstat) | 0.943 ms [0.877 .. 11.795] | 60.290 ms [51.485 .. 67.170] | 3.815 ms [1.891 .. 15.256] | 63.96x slower | 15.80x faster |
| rootfs_small_write_us (200 x 4 KiB create+write) | 143.52 us/file [94.78 .. 233.66] | 1282.61 us/file [630.69 .. 3398.27] | 24.92 us/file [15.72 .. 343.76] (into the image's in-memory copy-up overlay) | 8.94x slower | not the same work |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 4402.9 us/file [4222.3 .. 6960.0] | 5500.5 us/file [4327.4 .. 34832.4] | 30.2 us/file [19.8 .. 76.7] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 1.25x slower (ranges overlap) | not the same work |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 2.69 us/txn [2.69 .. 2.70] | 159.81 us/txn [83.62 .. 605.99] | 8.86 us/txn [7.99 .. 358.09] (warden tmpfs /tmp, not a shared volume) | 59.47x slower | not the same work |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 1011.8 us/txn [947.7 .. 1873.8] | 1786.7 us/txn [1076.6 .. 2209.6] | 11.6 us/txn [11.2 .. 124.2] (warden tmpfs /tmp, not a shared volume; fdatasync reaches no disk) | 1.77x slower (ranges overlap) | not the same work |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 88.44 ms [84.59 .. 191.61] | 480.60 ms [452.51 .. 1231.49] | 11.44 ms [8.43 .. 12.77] (warden tmpfs /tmp, not a shared volume) | 5.43x slower | not the same work |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 842.4 MiB/s [435.6 .. 2097.8] | 551.5 MiB/s [458.3 .. 815.6] | 1065.2 MiB/s [707.9 .. 2080.7] (warden tmpfs /tmp, not a shared volume) | 1.53x slower (ranges overlap) | not the same work |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 4.23 ms [4.12 .. 4.42] | 168.36 ms [86.85 .. 204.12] | 23.66 ms [22.11 .. 34.02] | 39.81x slower | 7.12x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 3.540 ms [3.285 .. 3.614] | 8.286 ms [7.884 .. 11.014] | 12.514 ms [12.030 .. 16.731] | 2.34x slower | 1.51x slower |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 1.26 ms [1.23 .. 1.45] | 84.27 ms [72.77 .. 101.49] | 25.89 ms [23.39 .. 33.35] | 67.04x slower | 3.25x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.543 ms [0.509 .. 0.591] | 4.720 ms [4.307 .. 5.862] | 12.196 ms [11.847 .. 13.538] | 8.69x slower | 2.58x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 23.16s
```

---

## Superseded: three columns with the warden from PR #273 before it merged (2026-11-29)

Superseded by the section above: the warden here was built from PR #273 at `6331db27` before it merged, and had no `fcntl` record locks yet (PR #372 added them). Kept as recorded.

- **Command:** `RVISOR_WARDEN_BIN=<warden> timeout 3000 cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1`, four invocations, all exit `0` (`1 passed; 0 failed`). Each invocation runs 3 interleaved rounds (native, `runsc`, `rvisor`). Invocations 1–3 ran back to back at a 1-minute load average of 91 to 133 and are pooled (9 samples per cell). Invocation 4 ran 30 minutes later at a 1-minute load average of 34 to 36 (3 samples per cell).
- **Bench commit:** invocations 1–3 at `ab987646`; invocation 4 at `709d5cb4`. The diff between them is output labelling and timeouts on the compiler and `runsc --version` calls; the workload and the measured paths are unchanged.
- **Warden:** built from PR #273 at `6331db27` (before it merged), run with `--platform systrap` (KVM on this host is nested).
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`; workload built with `musl-gcc` (`x86_64-linux-gnu-gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0`, `-O2 -static`), 66,752 bytes.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), ~78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`, `ext4` on a virtual disk. Shared with other agents' builds and tests, and heavily loaded: every column moves with the load (for example `runsc`'s cold-start wall time is 232 ms in invocations 1–3, 51 ms in invocation 4, and 39 ms in the quiet earlier record below). Numbers from the two records are not comparable with each other, and neither are the factors between columns from runs at different loads.
- **`runsc`:** `release-20261123.2` (`spec: 1.2.1`), `--platform=systrap --rootless --ignore-cgroups --network=none`.

### Invocations 1–3, 1-minute load average 91 to 133 (median [min .. max] over 9 samples)

The "vs" columns compare medians, in the metric's direction. Where the two `[min .. max]` ranges overlap, the spread is wider than the gap and nothing is decided for that cell. The factors depend on the host load (see invocation 4); only a direction that holds with separated ranges at both loads is taken as decided.

| Metric | native | `runsc` | `rvisor` | `runsc` vs native | `rvisor` vs `runsc` |
|---|---|---|---|---|---|
| `rootfs_seq_read_mibs` (4 MiB, 64 KiB reads) | 8437 MiB/s [6903 .. 9360] | 1552 [368 .. 2532] | 331 [122 .. 452] | 5.44x slower | 4.69x slower, ranges overlap |
| `rootfs_rand_read_us` (1,000 x 4 KiB `pread`) | 0.63 µs [0.55 .. 0.80] | 35.6 [30.3 .. 89.0] | 107.8 [4.8 .. 135.6] | 56x slower | 3.03x slower, ranges overlap |
| `rootfs_walk_ms` (200 files `readdir` + `lstat`) | 0.88 ms [0.78 .. 3.26] | 58.3 [40.3 .. 83.8] | 4.16 [2.06 .. 48.7] | 67x slower | 14x faster, ranges overlap |
| `rootfs_small_write_us` (200 x 4 KiB create+write) | 81.6 µs [53.0 .. 238.9] | 477.6 [302.1 .. 863.6] | 48.8 [21.8 .. 499.8] (into the memory overlay) | 5.85x slower | not the same work |
| `rootfs_small_fsync_us` (50 x 4 KiB write+`fsync`) | 10565 µs [6104 .. 96129] | 6575 [4457 .. 13511] | 459 [29 .. 573] (memory overlay; no disk) | 1.61x faster, ranges overlap | not the same work (no disk) |
| `vol_lock_write_unlock_us` (200 x `fcntl` lock + 4 KiB `pwrite` + unlock) | 3.74 µs [2.92 .. 5.79] | 133.4 [52.3 .. 343.3] | — (`fcntl(F_SETLKW)` → `EINVAL`) | 36x slower | — |
| `vol_lock_write_fsync_us` (50 x the same + `fdatasync`) | 894 µs [673 .. 2066] | 1765 [1047 .. 3401] | — (`fcntl(F_SETLKW)` → `EINVAL`) | 1.97x slower, ranges overlap | — |
| `vol_create_tree_ms` (500 x 1 KiB in 20 dirs) | 64.4 ms [39.1 .. 84.0] | 304.8 [239.1 .. 432.0] | 197.2 [12.0 .. 271.8] (tmpfs `/tmp`) | 4.73x slower | not the same work |
| `vol_seq_rw_mibs` (4 MiB write + verified read) | 2231 MiB/s [1261 .. 2449] | 844 [209 .. 1175] | 449 [211 .. 469] (tmpfs `/tmp`) | 2.64x slower | not the same work |
| `coldstart_cold_wall_ms` (spawn + 4 MiB read + exit, host cache dropped) | 7.22 ms [5.32 .. 12.23] | 231.9 [109.8 .. 324.6] | 49.3 [39.0 .. 64.7] | 32x slower | 4.71x faster |
| `coldstart_cold_read_ms` (in-guest part of the above) | 2.74 ms [2.36 .. 5.03] | 7.85 [4.40 .. 14.52] | 17.44 [13.38 .. 22.45] | 2.86x slower, ranges overlap | 2.22x slower, ranges overlap |
| `coldstart_warm_wall_ms` (spawn + 4 MiB read + exit, host cache warm) | 3.88 ms [1.77 .. 4.79] | 175.6 [122.1 .. 488.8] | 45.1 [34.0 .. 62.1] | 45x slower | 3.89x faster |
| `coldstart_warm_read_ms` (in-guest part of the above) | 0.585 ms [0.532 .. 0.606] | 2.94 [2.46 .. 6.95] | 11.97 [11.16 .. 20.62] | 5.03x slower | 4.07x slower |

(`rootfs_seq_read_ms` is the same measurement as `rootfs_seq_read_mibs` and is in the raw output.)

### Invocation 4, 1-minute load average 34 to 36 (median [min .. max] over 3 samples)

| Metric | native | `runsc` | `rvisor` | `runsc` vs native | `rvisor` vs `runsc` |
|---|---|---|---|---|---|
| `rootfs_seq_read_mibs` | 14232 MiB/s [12805 .. 14301] | 1720 [1421 .. 1855] | 555 [525 .. 589] | 8.27x slower | 3.10x slower |
| `rootfs_rand_read_us` | 0.41 µs [0.39 .. 0.45] | 5.68 [5.20 .. 8.53] | 2.89 [2.37 .. 3.10] | 13.7x slower | 1.96x faster |
| `rootfs_walk_ms` | 0.616 ms [0.571 .. 0.653] | 55.0 [51.2 .. 62.6] | 1.68 [1.39 .. 1.78] | 89x slower | 33x faster |
| `rootfs_small_write_us` | 31.9 µs [29.6 .. 35.2] | 408.8 [378.0 .. 501.2] | 14.7 [12.5 .. 15.1] (memory overlay) | 12.8x slower | not the same work |
| `rootfs_small_fsync_us` | 1672 µs [1417 .. 2165] | 2190 [1887 .. 3172] | 18.2 [18.0 .. 20.7] (memory overlay; no disk) | 1.31x slower, ranges overlap | not the same work (no disk) |
| `vol_lock_write_unlock_us` | 1.93 µs [1.92 .. 1.95] | 16.7 [15.4 .. 19.0] | — (`fcntl(F_SETLKW)` → `EINVAL`) | 8.68x slower | — |
| `vol_lock_write_fsync_us` | 552 µs [542 .. 826] | 700 [677 .. 757] | — (`fcntl(F_SETLKW)` → `EINVAL`) | 1.27x slower, ranges overlap | — |
| `vol_create_tree_ms` | 22.8 ms [19.8 .. 23.4] | 275.3 [263.3 .. 296.3] | 5.42 [4.99 .. 5.85] (tmpfs `/tmp`) | 12.1x slower | not the same work |
| `vol_seq_rw_mibs` | 4157 MiB/s [4133 .. 4478] | 571 [546 .. 578] | 2020 [1701 .. 2321] (tmpfs `/tmp`) | 7.28x slower | not the same work |
| `coldstart_cold_wall_ms` | 2.26 ms [2.17 .. 2.36] | 51.1 [50.8 .. 54.6] | 15.3 [15.3 .. 16.2] | 22.7x slower | 3.33x faster |
| `coldstart_cold_read_ms` | 1.83 ms [1.77 .. 1.93] | 5.75 [4.88 .. 5.78] | 8.50 [8.45 .. 8.68] | 3.14x slower | 1.48x slower |
| `coldstart_warm_wall_ms` | 0.60 ms [0.56 .. 0.74] | 47.8 [47.2 .. 50.7] | 14.3 [14.1 .. 14.6] | 79x slower | 3.35x faster |
| `coldstart_warm_read_ms` | 0.223 ms [0.222 .. 0.259] | 2.89 [2.76 .. 3.17] | 7.50 [7.13 .. 7.52] | 13.0x slower | 2.59x slower |

### What it shows

Only directions are decided; the factors move with the host load. A direction counts as decided when it held, with separated ranges, at both loads (invocations 1–3 at 1-minute load average 91 to 133, invocation 4 at 34 to 36).

- **Decided (direction):** start-up plus teardown is faster under `rvisor-warden --image` than under `runsc do` with this bench's flags (`--rootless --ignore-cgroups --network=none`, default overlay, `--platform=systrap`). Cold-start wall time was 49.3 against 231.9 ms (4.71x) in invocations 1–3 and 15.3 against 51.1 ms (3.33x) in invocation 4; warm, 45.1 against 175.6 ms (3.89x) and 14.3 against 47.8 ms (3.35x). This says nothing about `runsc` in other configurations.
- **Decided (direction):** `rvisor`'s in-guest read of the 4 MiB image file with a warm host cache is slower than `runsc`'s read of the same bytes from a host file: 12.0 against 2.9 ms (4.07x) in invocations 1–3, 7.5 against 2.9 ms (2.59x) in invocation 4. The size of the gap halved between the two loads.
- The storage lead's reviewer ran one invocation (at `36b5240a`, 1-minute load 42 to 54; raw output in the review on PR #491, not in this file). It got the same directions: cold wall 3.56x faster, warm wall 3.66x faster, warm in-guest read 1.95x slower, ranges separated.
- **Where the `rvisor` read time goes:** with a warm host cache the guest still takes 12.0 ms (invocation 4: 7.5 ms) for 4 MiB, and dropping the host cache adds 5.5 ms (1.0 ms). Most of the cost does not depend on the host page cache. It is the warden's path from a guest `read` to the `ExtentFs` page-in. Every boot pays it, because the guest page cache starts empty. Per 64 KiB window, `RvimExtentImageSource::read_blob_range` calls `LocalDirStore::get_range`, which opens the blob file, `fstat`s it, reads into a freshly allocated `Vec`, and is then copied into the caller's buffer. Holding the fd and reading straight into the destination is a concrete storage-swath lead, though nothing here measures its share. That fits the `pread` micro-benchmark in [`crates/rvisor-warden/BENCHMARKS.md`](../rvisor-warden/BENCHMARKS.md), whose numbers come from another day and are not compared here.
- **Random reads:** nothing is decided. `rvisor` was 3.03x slower than `runsc` with overlapping ranges in invocations 1–3 (108 against 36 µs, at load 91 to 133), and 1.96x faster with separated ranges in invocation 4 (2.9 against 5.7 µs). The direction flipped with the load.
- **Sequential reads:** `rvisor` was slower in both runs (4.69x with overlapping ranges, then 3.10x with separated ranges), so the direction is not decided under the rule above.
- **Metadata walk:** `rvisor` answers `readdir` and `lstat` from the image index it holds in memory, while `runsc` makes a host call per entry through directfs, so the two do the same guest-visible work by different means. In invocations 1–3, 5 of 9 `rvisor` samples were 2.1 to 4.2 ms against 40 to 84 ms for `runsc`. The other four were 25 to 49 ms, and one of them (48.7 ms) reaches into `runsc`'s range, so nothing is decided there. Invocation 4 separates: 1.7 against 55.0 ms. The direction is not decided under the rule above.
- **Boot overhead** (warm wall time minus warm in-guest read) was about 33 ms for `rvisor` against about 173 ms for `runsc` in invocations 1–3, and about 7 ms against about 45 ms in invocation 4.
- **Writes are not the same work:** `rvisor`'s `rootfs` writes land in the image's in-memory copy-up overlay and its `volume` phases run on tmpfs, while native and `runsc` write to host `ext4`. Those cells say what `rvisor` does today, not a like-for-like win; the `fsync`/`fdatasync` cells in particular measure no disk at all.

### Gaps the warden has (cells left empty)

1. **`fcntl` record locks.** `fcntl(fd, F_SETLKW, &(struct flock){ .l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 4096 })` on a file opened `O_CREAT | O_RDWR` in the warden's `/tmp` (and in the image overlay) returns `-1 EINVAL`; Linux returns `0` (uncontended lock). `rvisor-kernel-sys/src/sys/fcntl.rs` handles only `F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_GETFD`, `F_SETFD`, `F_GETFL`, `F_SETFL`, `F_GETPIPE_SZ` and `F_SETPIPE_SZ`, so `F_GETLK`, `F_SETLK`, `F_SETLKW` and the `F_OFD_*` variants all fall through to `EINVAL`. Both `vol_lock_*` cells wait on it: open PR #372 adds these commands (and `flock`), and the cells should be re-run when it merges. The workload probes one lock before the lock phases; on failure it prints `<metric>_error=...` for the two lock metrics and still runs its lock-free phases, in all three columns.
2. **No shared-volume mount.** The warden has no way to mount a host directory or an `rvisor-warden-volume` volume into the guest, so the `volume` cells run on its tmpfs `/tmp` and are labelled so. They wait on a volume mount in the warden.

### Not measured

- The `rvisor` column with `main`'s warden: `--image` is in PR #273, not yet merged.
- `rvisor` through `rvisor-worker-pager` (`PagerClientBlobStore`) instead of `LocalDirStore`, and `--platform kvm` (nested here) for either runtime.
- A quiet host: the lowest load here was invocation 4 at a 1-minute load average of 34 to 36 on 32 threads.
- arm64.

### Raw output

Invocation 1:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=817b1bc05eae0d678e22cc460496ba920e68d10709718502e4eaf5d526df020adc (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=22.85 ms, materialize=2521.63 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=9359.615 rootfs_seq_read_ms=0.427 rootfs_rand_read_us=0.740 rootfs_walk_ms=3.260 rootfs_small_write_us=101.630 rootfs_small_fsync_us=6109.044 vol_lock_write_unlock_us=3.387 vol_lock_write_fsync_us=1157.174 vol_create_tree_ms=64.428 vol_seq_rw_mibs=2366.533 coldstart_cold_wall_ms=7.452 coldstart_cold_read_ms=2.363 coldstart_warm_wall_ms=2.528 coldstart_warm_read_ms=0.604
  [runsc  run 1/3] rootfs_seq_read_mibs=367.885 rootfs_seq_read_ms=10.873 rootfs_rand_read_us=89.022 rootfs_walk_ms=79.995 rootfs_small_write_us=863.629 rootfs_small_fsync_us=11331.392 vol_lock_write_unlock_us=156.262 vol_lock_write_fsync_us=1949.682 vol_create_tree_ms=400.077 vol_seq_rw_mibs=449.617 coldstart_cold_wall_ms=324.581 coldstart_cold_read_ms=13.295 coldstart_warm_wall_ms=488.845 coldstart_warm_read_ms=6.848
  [rvisor run 1/3] rootfs_seq_read_mibs=405.366 rootfs_seq_read_ms=9.868 rootfs_rand_read_us=107.847 rootfs_walk_ms=4.160 rootfs_small_write_us=21.847 rootfs_small_fsync_us=37.196 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=207.775 vol_seq_rw_mibs=450.770 coldstart_cold_wall_ms=64.733 coldstart_cold_read_ms=14.093 coldstart_warm_wall_ms=44.350 coldstart_warm_read_ms=11.369
  [rvisor run 1/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 1/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 2/3] rootfs_seq_read_mibs=7857.882 rootfs_seq_read_ms=0.509 rootfs_rand_read_us=0.596 rootfs_walk_ms=0.778 rootfs_small_write_us=238.937 rootfs_small_fsync_us=96129.086 vol_lock_write_unlock_us=4.217 vol_lock_write_fsync_us=2066.323 vol_create_tree_ms=59.040 vol_seq_rw_mibs=1260.601 coldstart_cold_wall_ms=12.234 coldstart_cold_read_ms=5.033 coldstart_warm_wall_ms=4.787 coldstart_warm_read_ms=0.606
  [runsc  run 2/3] rootfs_seq_read_mibs=1053.963 rootfs_seq_read_ms=3.795 rootfs_rand_read_us=30.390 rootfs_walk_ms=65.891 rootfs_small_write_us=475.155 rootfs_small_fsync_us=10783.639 vol_lock_write_unlock_us=235.303 vol_lock_write_fsync_us=1824.579 vol_create_tree_ms=431.964 vol_seq_rw_mibs=208.811 coldstart_cold_wall_ms=296.446 coldstart_cold_read_ms=14.519 coldstart_warm_wall_ms=175.556 coldstart_warm_read_ms=2.544
  [rvisor run 2/3] rootfs_seq_read_mibs=279.195 rootfs_seq_read_ms=14.327 rootfs_rand_read_us=132.369 rootfs_walk_ms=2.813 rootfs_small_write_us=185.712 rootfs_small_fsync_us=521.590 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=235.387 vol_seq_rw_mibs=366.657 coldstart_cold_wall_ms=40.860 coldstart_cold_read_ms=17.141 coldstart_warm_wall_ms=45.549 coldstart_warm_read_ms=11.300
  [rvisor run 2/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 2/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 3/3] rootfs_seq_read_mibs=8437.092 rootfs_seq_read_ms=0.474 rootfs_rand_read_us=0.634 rootfs_walk_ms=1.588 rootfs_small_write_us=53.017 rootfs_small_fsync_us=29061.353 vol_lock_write_unlock_us=4.025 vol_lock_write_fsync_us=733.411 vol_create_tree_ms=74.120 vol_seq_rw_mibs=2230.829 coldstart_cold_wall_ms=8.642 coldstart_cold_read_ms=4.670 coldstart_warm_wall_ms=4.424 coldstart_warm_read_ms=0.549
  [runsc  run 3/3] rootfs_seq_read_mibs=2532.202 rootfs_seq_read_ms=1.580 rootfs_rand_read_us=42.971 rootfs_walk_ms=51.491 rootfs_small_write_us=302.105 rootfs_small_fsync_us=4457.402 vol_lock_write_unlock_us=133.393 vol_lock_write_fsync_us=1272.812 vol_create_tree_ms=276.441 vol_seq_rw_mibs=1114.656 coldstart_cold_wall_ms=124.183 coldstart_cold_read_ms=7.551 coldstart_warm_wall_ms=122.064 coldstart_warm_read_ms=3.450
  [rvisor run 3/3] rootfs_seq_read_mibs=355.317 rootfs_seq_read_ms=11.258 rootfs_rand_read_us=126.255 rootfs_walk_ms=38.070 rootfs_small_write_us=363.899 rootfs_small_fsync_us=507.169 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=178.031 vol_seq_rw_mibs=466.480 coldstart_cold_wall_ms=39.023 coldstart_cold_read_ms=13.384 coldstart_warm_wall_ms=41.215 coldstart_warm_read_ms=11.159
  [rvisor run 3/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 3/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 8437.1 MiB/s [7857.9 .. 9359.6] | 1054.0 MiB/s [367.9 .. 2532.2] | 355.3 MiB/s [279.2 .. 405.4] | 8.01x slower | 2.97x slower (ranges overlap) |
| rootfs_seq_read_ms (4 MiB total) | 0.474 ms [0.427 .. 0.509] | 3.795 ms [1.580 .. 10.873] | 11.258 ms [9.868 .. 14.327] | 8.01x slower | 2.97x slower (ranges overlap) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.63 us/op [0.60 .. 0.74] | 42.97 us/op [30.39 .. 89.02] | 126.25 us/op [107.85 .. 132.37] | 67.80x slower | 2.94x slower |
| rootfs_walk_ms (200 nested files lstat) | 1.588 ms [0.778 .. 3.260] | 65.891 ms [51.491 .. 79.995] | 4.160 ms [2.813 .. 38.070] | 41.49x slower | 15.84x faster |
| rootfs_small_write_us (200 x 4 KiB create+write) | 101.63 us/file [53.02 .. 238.94] | 475.15 us/file [302.11 .. 863.63] | 185.71 us/file [21.85 .. 363.90] (into the image's in-memory copy-up overlay) | 4.68x slower | 2.56x faster (ranges overlap) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 29061.4 us/file [6109.0 .. 96129.1] | 10783.6 us/file [4457.4 .. 11331.4] | 507.2 us/file [37.2 .. 521.6] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 2.69x faster (ranges overlap) | 21.26x faster |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 4.03 us/txn [3.39 .. 4.22] | 156.26 us/txn [133.39 .. 235.30] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 38.82x slower | — |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 1157.2 us/txn [733.4 .. 2066.3] | 1824.6 us/txn [1272.8 .. 1949.7] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 1.58x slower (ranges overlap) | — |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 64.43 ms [59.04 .. 74.12] | 400.08 ms [276.44 .. 431.96] | 207.78 ms [178.03 .. 235.39] (warden tmpfs /tmp, not a shared volume) | 6.21x slower | 1.93x faster |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2230.8 MiB/s [1260.6 .. 2366.5] | 449.6 MiB/s [208.8 .. 1114.7] | 450.8 MiB/s [366.7 .. 466.5] (warden tmpfs /tmp, not a shared volume) | 4.96x slower | 1.00x faster (ranges overlap) |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 8.64 ms [7.45 .. 12.23] | 296.45 ms [124.18 .. 324.58] | 40.86 ms [39.02 .. 64.73] | 34.30x slower | 7.26x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 4.670 ms [2.363 .. 5.033] | 13.295 ms [7.551 .. 14.519] | 14.093 ms [13.384 .. 17.141] | 2.85x slower | 1.06x slower (ranges overlap) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 4.42 ms [2.53 .. 4.79] | 175.56 ms [122.06 .. 488.85] | 44.35 ms [41.22 .. 45.55] | 39.68x slower | 3.96x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.604 ms [0.549 .. 0.606] | 3.450 ms [2.544 .. 6.848] | 11.300 ms [11.159 .. 11.369] | 5.71x slower | 3.28x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 42.96s
```

Invocation 2:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=81073afa205e164df7fa8e758453b32145f0a500df33a2af24b3f8c87f64a081a5 (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=20.14 ms, materialize=1606.11 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=7253.302 rootfs_seq_read_ms=0.551 rootfs_rand_read_us=0.551 rootfs_walk_ms=0.811 rootfs_small_write_us=127.018 rootfs_small_fsync_us=10565.049 vol_lock_write_unlock_us=5.720 vol_lock_write_fsync_us=681.439 vol_create_tree_ms=39.116 vol_seq_rw_mibs=2119.322 coldstart_cold_wall_ms=6.615 coldstart_cold_read_ms=2.563 coldstart_warm_wall_ms=1.925 coldstart_warm_read_ms=0.557
  [runsc  run 1/3] rootfs_seq_read_mibs=1872.897 rootfs_seq_read_ms=2.136 rootfs_rand_read_us=35.606 rootfs_walk_ms=53.403 rootfs_small_write_us=421.168 rootfs_small_fsync_us=6194.869 vol_lock_write_unlock_us=52.286 vol_lock_write_fsync_us=1764.606 vol_create_tree_ms=327.094 vol_seq_rw_mibs=838.754 coldstart_cold_wall_ms=160.079 coldstart_cold_read_ms=5.774 coldstart_warm_wall_ms=129.800 coldstart_warm_read_ms=2.854
  [rvisor run 1/3] rootfs_seq_read_mibs=331.012 rootfs_seq_read_ms=12.084 rootfs_rand_read_us=4.840 rootfs_walk_ms=4.120 rootfs_small_write_us=33.204 rootfs_small_fsync_us=466.420 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=197.215 vol_seq_rw_mibs=448.692 coldstart_cold_wall_ms=45.876 coldstart_cold_read_ms=22.446 coldstart_warm_wall_ms=34.025 coldstart_warm_read_ms=11.953
  [rvisor run 1/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 1/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 2/3] rootfs_seq_read_mibs=8348.883 rootfs_seq_read_ms=0.479 rootfs_rand_read_us=0.800 rootfs_walk_ms=0.876 rootfs_small_write_us=81.359 rootfs_small_fsync_us=8534.667 vol_lock_write_unlock_us=5.786 vol_lock_write_fsync_us=894.317 vol_create_tree_ms=65.858 vol_seq_rw_mibs=2448.753 coldstart_cold_wall_ms=6.516 coldstart_cold_read_ms=2.954 coldstart_warm_wall_ms=1.767 coldstart_warm_read_ms=0.535
  [runsc  run 2/3] rootfs_seq_read_mibs=1552.194 rootfs_seq_read_ms=2.577 rootfs_rand_read_us=33.082 rootfs_walk_ms=41.385 rootfs_small_write_us=551.255 rootfs_small_fsync_us=6340.624 vol_lock_write_unlock_us=131.688 vol_lock_write_fsync_us=1949.737 vol_create_tree_ms=239.055 vol_seq_rw_mibs=1124.906 coldstart_cold_wall_ms=124.679 coldstart_cold_read_ms=4.517 coldstart_warm_wall_ms=144.662 coldstart_warm_read_ms=2.940
  [rvisor run 2/3] rootfs_seq_read_mibs=195.578 rootfs_seq_read_ms=20.452 rootfs_rand_read_us=127.071 rootfs_walk_ms=24.994 rootfs_small_write_us=48.795 rootfs_small_fsync_us=282.803 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=271.762 vol_seq_rw_mibs=211.044 coldstart_cold_wall_ms=55.866 coldstart_cold_read_ms=17.439 coldstart_warm_wall_ms=45.075 coldstart_warm_read_ms=16.052
  [rvisor run 2/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 2/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 3/3] rootfs_seq_read_mibs=8823.828 rootfs_seq_read_ms=0.453 rootfs_rand_read_us=0.558 rootfs_walk_ms=1.411 rootfs_small_write_us=86.311 rootfs_small_fsync_us=6104.059 vol_lock_write_unlock_us=3.739 vol_lock_write_fsync_us=727.885 vol_create_tree_ms=83.963 vol_seq_rw_mibs=2128.864 coldstart_cold_wall_ms=6.531 coldstart_cold_read_ms=3.347 coldstart_warm_wall_ms=4.025 coldstart_warm_read_ms=0.606
  [runsc  run 3/3] rootfs_seq_read_mibs=1064.091 rootfs_seq_read_ms=3.759 rootfs_rand_read_us=30.269 rootfs_walk_ms=83.770 rootfs_small_write_us=477.644 rootfs_small_fsync_us=6574.690 vol_lock_write_unlock_us=162.359 vol_lock_write_fsync_us=1654.514 vol_create_tree_ms=271.793 vol_seq_rw_mibs=843.664 coldstart_cold_wall_ms=109.812 coldstart_cold_read_ms=4.399 coldstart_warm_wall_ms=126.760 coldstart_warm_read_ms=2.809
  [rvisor run 3/3] rootfs_seq_read_mibs=355.558 rootfs_seq_read_ms=11.250 rootfs_rand_read_us=25.330 rootfs_walk_ms=2.683 rootfs_small_write_us=25.295 rootfs_small_fsync_us=29.257 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=195.000 vol_seq_rw_mibs=469.121 coldstart_cold_wall_ms=42.277 coldstart_cold_read_ms=15.784 coldstart_warm_wall_ms=45.701 coldstart_warm_read_ms=14.575
  [rvisor run 3/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 3/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 8348.9 MiB/s [7253.3 .. 8823.8] | 1552.2 MiB/s [1064.1 .. 1872.9] | 331.0 MiB/s [195.6 .. 355.6] | 5.38x slower | 4.69x slower |
| rootfs_seq_read_ms (4 MiB total) | 0.479 ms [0.453 .. 0.551] | 2.577 ms [2.136 .. 3.759] | 12.084 ms [11.250 .. 20.452] | 5.38x slower | 4.69x slower |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.56 us/op [0.55 .. 0.80] | 33.08 us/op [30.27 .. 35.61] | 25.33 us/op [4.84 .. 127.07] | 59.23x slower | 1.31x faster (ranges overlap) |
| rootfs_walk_ms (200 nested files lstat) | 0.876 ms [0.811 .. 1.411] | 53.403 ms [41.385 .. 83.770] | 4.120 ms [2.683 .. 24.994] | 60.95x slower | 12.96x faster |
| rootfs_small_write_us (200 x 4 KiB create+write) | 86.31 us/file [81.36 .. 127.02] | 477.64 us/file [421.17 .. 551.26] | 33.20 us/file [25.30 .. 48.79] (into the image's in-memory copy-up overlay) | 5.53x slower | 14.39x faster |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 8534.7 us/file [6104.1 .. 10565.0] | 6340.6 us/file [6194.9 .. 6574.7] | 282.8 us/file [29.3 .. 466.4] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 1.35x faster (ranges overlap) | 22.42x faster |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 5.72 us/txn [3.74 .. 5.79] | 131.69 us/txn [52.29 .. 162.36] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 23.02x slower | — |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 727.9 us/txn [681.4 .. 894.3] | 1764.6 us/txn [1654.5 .. 1949.7] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 2.42x slower | — |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 65.86 ms [39.12 .. 83.96] | 271.79 ms [239.05 .. 327.09] | 197.21 ms [195.00 .. 271.76] (warden tmpfs /tmp, not a shared volume) | 4.13x slower | 1.38x faster (ranges overlap) |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2128.9 MiB/s [2119.3 .. 2448.8] | 843.7 MiB/s [838.8 .. 1124.9] | 448.7 MiB/s [211.0 .. 469.1] (warden tmpfs /tmp, not a shared volume) | 2.52x slower | 1.88x slower |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 6.53 ms [6.52 .. 6.62] | 124.68 ms [109.81 .. 160.08] | 45.88 ms [42.28 .. 55.87] | 19.09x slower | 2.72x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.954 ms [2.563 .. 3.347] | 4.517 ms [4.399 .. 5.774] | 17.439 ms [15.784 .. 22.446] | 1.53x slower | 3.86x slower |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 1.92 ms [1.77 .. 4.03] | 129.80 ms [126.76 .. 144.66] | 45.08 ms [34.03 .. 45.70] | 67.43x slower | 2.88x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.557 ms [0.535 .. 0.606] | 2.854 ms [2.809 .. 2.940] | 14.575 ms [11.953 .. 16.052] | 5.12x slower | 5.11x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 22.03s
```

Invocation 3:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=81efa0d3acf10db5005f1a8c6997f73493c1516d0885baacc7318eedffe8d6a431 (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=18.22 ms, materialize=1847.21 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=8946.684 rootfs_seq_read_ms=0.447 rootfs_rand_read_us=0.763 rootfs_walk_ms=1.002 rootfs_small_write_us=56.712 rootfs_small_fsync_us=31964.528 vol_lock_write_unlock_us=3.009 vol_lock_write_fsync_us=1324.126 vol_create_tree_ms=69.869 vol_seq_rw_mibs=2345.665 coldstart_cold_wall_ms=7.223 coldstart_cold_read_ms=2.476 coldstart_warm_wall_ms=3.884 coldstart_warm_read_ms=0.585
  [runsc  run 1/3] rootfs_seq_read_mibs=705.175 rootfs_seq_read_ms=5.672 rootfs_rand_read_us=39.562 rootfs_walk_ms=40.289 rootfs_small_write_us=482.981 rootfs_small_fsync_us=8123.928 vol_lock_write_unlock_us=343.347 vol_lock_write_fsync_us=3401.272 vol_create_tree_ms=352.923 vol_seq_rw_mibs=1174.654 coldstart_cold_wall_ms=249.809 coldstart_cold_read_ms=9.923 coldstart_warm_wall_ms=226.935 coldstart_warm_read_ms=6.950
  [rvisor run 1/3] rootfs_seq_read_mibs=238.257 rootfs_seq_read_ms=16.789 rootfs_rand_read_us=92.669 rootfs_walk_ms=37.541 rootfs_small_write_us=411.086 rootfs_small_fsync_us=458.720 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=11.961 vol_seq_rw_mibs=356.488 coldstart_cold_wall_ms=50.537 coldstart_cold_read_ms=19.965 coldstart_warm_wall_ms=62.060 coldstart_warm_read_ms=20.620
  [rvisor run 1/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 1/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 2/3] rootfs_seq_read_mibs=8865.582 rootfs_seq_read_ms=0.451 rootfs_rand_read_us=0.569 rootfs_walk_ms=0.834 rootfs_small_write_us=75.080 rootfs_small_fsync_us=89388.324 vol_lock_write_unlock_us=3.302 vol_lock_write_fsync_us=902.127 vol_create_tree_ms=47.416 vol_seq_rw_mibs=1856.286 coldstart_cold_wall_ms=8.323 coldstart_cold_read_ms=2.633 coldstart_warm_wall_ms=3.983 coldstart_warm_read_ms=0.585
  [runsc  run 2/3] rootfs_seq_read_mibs=2296.615 rootfs_seq_read_ms=1.742 rootfs_rand_read_us=34.080 rootfs_walk_ms=60.015 rootfs_small_write_us=459.749 rootfs_small_fsync_us=13510.880 vol_lock_write_unlock_us=129.285 vol_lock_write_fsync_us=1715.961 vol_create_tree_ms=294.259 vol_seq_rw_mibs=533.488 coldstart_cold_wall_ms=251.447 coldstart_cold_read_ms=8.828 coldstart_warm_wall_ms=218.646 coldstart_warm_read_ms=5.878
  [rvisor run 2/3] rootfs_seq_read_mibs=122.055 rootfs_seq_read_ms=32.772 rootfs_rand_read_us=135.642 rootfs_walk_ms=48.663 rootfs_small_write_us=499.849 rootfs_small_fsync_us=572.908 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=203.995 vol_seq_rw_mibs=450.711 coldstart_cold_wall_ms=62.903 coldstart_cold_read_ms=20.695 coldstart_warm_wall_ms=46.922 coldstart_warm_read_ms=16.944
  [rvisor run 2/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 2/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 3/3] rootfs_seq_read_mibs=6902.681 rootfs_seq_read_ms=0.580 rootfs_rand_read_us=0.799 rootfs_walk_ms=0.874 rootfs_small_write_us=81.603 rootfs_small_fsync_us=6721.443 vol_lock_write_unlock_us=2.918 vol_lock_write_fsync_us=672.782 vol_create_tree_ms=43.570 vol_seq_rw_mibs=2293.745 coldstart_cold_wall_ms=5.316 coldstart_cold_read_ms=2.743 coldstart_warm_wall_ms=2.047 coldstart_warm_read_ms=0.532
  [runsc  run 3/3] rootfs_seq_read_mibs=2522.420 rootfs_seq_read_ms=1.586 rootfs_rand_read_us=38.109 rootfs_walk_ms=58.282 rootfs_small_write_us=625.234 rootfs_small_fsync_us=5497.600 vol_lock_write_unlock_us=95.596 vol_lock_write_fsync_us=1047.332 vol_create_tree_ms=304.824 vol_seq_rw_mibs=968.847 coldstart_cold_wall_ms=231.919 coldstart_cold_read_ms=7.854 coldstart_warm_wall_ms=200.446 coldstart_warm_read_ms=2.464
  [rvisor run 3/3] rootfs_seq_read_mibs=451.507 rootfs_seq_read_ms=8.859 rootfs_rand_read_us=106.787 rootfs_walk_ms=2.058 rootfs_small_write_us=23.921 rootfs_small_fsync_us=31.236 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=67.337 vol_seq_rw_mibs=350.408 coldstart_cold_wall_ms=49.286 coldstart_cold_read_ms=20.009 coldstart_warm_wall_ms=38.755 coldstart_warm_read_ms=11.965
  [rvisor run 3/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 3/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 8865.6 MiB/s [6902.7 .. 8946.7] | 2296.6 MiB/s [705.2 .. 2522.4] | 238.3 MiB/s [122.1 .. 451.5] | 3.86x slower | 9.64x slower |
| rootfs_seq_read_ms (4 MiB total) | 0.451 ms [0.447 .. 0.580] | 1.742 ms [1.586 .. 5.672] | 16.789 ms [8.859 .. 32.772] | 3.86x slower | 9.64x slower |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.76 us/op [0.57 .. 0.80] | 38.11 us/op [34.08 .. 39.56] | 106.79 us/op [92.67 .. 135.64] | 49.95x slower | 2.80x slower |
| rootfs_walk_ms (200 nested files lstat) | 0.874 ms [0.834 .. 1.002] | 58.282 ms [40.289 .. 60.015] | 37.541 ms [2.058 .. 48.663] | 66.69x slower | 1.55x faster (ranges overlap) |
| rootfs_small_write_us (200 x 4 KiB create+write) | 75.08 us/file [56.71 .. 81.60] | 482.98 us/file [459.75 .. 625.23] | 411.09 us/file [23.92 .. 499.85] (into the image's in-memory copy-up overlay) | 6.43x slower | 1.17x faster (ranges overlap) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 31964.5 us/file [6721.4 .. 89388.3] | 8123.9 us/file [5497.6 .. 13510.9] | 458.7 us/file [31.2 .. 572.9] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 3.93x faster (ranges overlap) | 17.71x faster |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 3.01 us/txn [2.92 .. 3.30] | 129.28 us/txn [95.60 .. 343.35] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 42.97x slower | — |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 902.1 us/txn [672.8 .. 1324.1] | 1716.0 us/txn [1047.3 .. 3401.3] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 1.90x slower (ranges overlap) | — |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 47.42 ms [43.57 .. 69.87] | 304.82 ms [294.26 .. 352.92] | 67.34 ms [11.96 .. 203.99] (warden tmpfs /tmp, not a shared volume) | 6.43x slower | 4.53x faster |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2293.7 MiB/s [1856.3 .. 2345.7] | 968.8 MiB/s [533.5 .. 1174.7] | 356.5 MiB/s [350.4 .. 450.7] (warden tmpfs /tmp, not a shared volume) | 2.37x slower | 2.72x slower |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 7.22 ms [5.32 .. 8.32] | 249.81 ms [231.92 .. 251.45] | 50.54 ms [49.29 .. 62.90] | 34.58x slower | 4.94x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.633 ms [2.476 .. 2.743] | 8.828 ms [7.854 .. 9.923] | 20.009 ms [19.965 .. 20.695] | 3.35x slower | 2.27x slower |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 3.88 ms [2.05 .. 3.98] | 218.65 ms [200.45 .. 226.94] | 46.92 ms [38.75 .. 62.06] | 56.29x slower | 4.66x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.585 ms [0.532 .. 0.585] | 5.878 ms [2.464 .. 6.950] | 16.944 ms [11.965 .. 20.620] | 10.05x slower | 2.88x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 40.52s
```

Invocation 4:

```text
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66752 bytes)
RVIM fixture: image_id=817b522f510efa9118fe2505384e9c4f829236b3149179eb32f44c823281b08688 (219 inodes, 3 data blobs, payload=4194304 B in 1 blob file(s), nested_files=200, ingest=44.98 ms, materialize=486.95 ms)
runsc: release-20261123.2 (platform=systrap)
rvisor: rvisor-warden --platform systrap --image <image_id> --blob-dir <store>
columns: native runs the binary on the host against the image tree materialized to the host file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: its data blob file(s)).

--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs_seq_read_mibs=14231.685 rootfs_seq_read_ms=0.281 rootfs_rand_read_us=0.387 rootfs_walk_ms=0.616 rootfs_small_write_us=31.864 rootfs_small_fsync_us=2164.555 vol_lock_write_unlock_us=1.916 vol_lock_write_fsync_us=826.171 vol_create_tree_ms=19.787 vol_seq_rw_mibs=4478.203 coldstart_cold_wall_ms=2.359 coldstart_cold_read_ms=1.926 coldstart_warm_wall_ms=0.737 coldstart_warm_read_ms=0.259
  [runsc  run 1/3] rootfs_seq_read_mibs=1719.936 rootfs_seq_read_ms=2.326 rootfs_rand_read_us=8.533 rootfs_walk_ms=62.594 rootfs_small_write_us=501.228 rootfs_small_fsync_us=3171.801 vol_lock_write_unlock_us=16.722 vol_lock_write_fsync_us=757.227 vol_create_tree_ms=263.323 vol_seq_rw_mibs=545.651 coldstart_cold_wall_ms=54.586 coldstart_cold_read_ms=4.884 coldstart_warm_wall_ms=50.651 coldstart_warm_read_ms=2.893
  [rvisor run 1/3] rootfs_seq_read_mibs=589.441 rootfs_seq_read_ms=6.786 rootfs_rand_read_us=3.099 rootfs_walk_ms=1.784 rootfs_small_write_us=14.688 rootfs_small_fsync_us=20.694 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=5.853 vol_seq_rw_mibs=1700.578 coldstart_cold_wall_ms=16.222 coldstart_cold_read_ms=8.684 coldstart_warm_wall_ms=14.548 coldstart_warm_read_ms=7.501
  [rvisor run 1/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 1/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 2/3] rootfs_seq_read_mibs=14301.190 rootfs_seq_read_ms=0.280 rootfs_rand_read_us=0.414 rootfs_walk_ms=0.571 rootfs_small_write_us=29.587 rootfs_small_fsync_us=1672.094 vol_lock_write_unlock_us=1.954 vol_lock_write_fsync_us=551.797 vol_create_tree_ms=23.390 vol_seq_rw_mibs=4157.222 coldstart_cold_wall_ms=2.258 coldstart_cold_read_ms=1.830 coldstart_warm_wall_ms=0.602 coldstart_warm_read_ms=0.222
  [runsc  run 2/3] rootfs_seq_read_mibs=1854.807 rootfs_seq_read_ms=2.157 rootfs_rand_read_us=5.677 rootfs_walk_ms=51.203 rootfs_small_write_us=408.834 rootfs_small_fsync_us=2189.613 vol_lock_write_unlock_us=15.373 vol_lock_write_fsync_us=699.725 vol_create_tree_ms=296.254 vol_seq_rw_mibs=570.786 coldstart_cold_wall_ms=51.138 coldstart_cold_read_ms=5.748 coldstart_warm_wall_ms=47.781 coldstart_warm_read_ms=3.171
  [rvisor run 2/3] rootfs_seq_read_mibs=554.989 rootfs_seq_read_ms=7.207 rootfs_rand_read_us=2.371 rootfs_walk_ms=1.390 rootfs_small_write_us=15.070 rootfs_small_fsync_us=18.229 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=5.417 vol_seq_rw_mibs=2019.705 coldstart_cold_wall_ms=15.250 coldstart_cold_read_ms=8.502 coldstart_warm_wall_ms=14.131 coldstart_warm_read_ms=7.126
  [rvisor run 2/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 2/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [native run 3/3] rootfs_seq_read_mibs=12805.245 rootfs_seq_read_ms=0.312 rootfs_rand_read_us=0.451 rootfs_walk_ms=0.653 rootfs_small_write_us=35.196 rootfs_small_fsync_us=1417.130 vol_lock_write_unlock_us=1.927 vol_lock_write_fsync_us=541.902 vol_create_tree_ms=22.770 vol_seq_rw_mibs=4133.316 coldstart_cold_wall_ms=2.175 coldstart_cold_read_ms=1.765 coldstart_warm_wall_ms=0.560 coldstart_warm_read_ms=0.223
  [runsc  run 3/3] rootfs_seq_read_mibs=1420.699 rootfs_seq_read_ms=2.816 rootfs_rand_read_us=5.197 rootfs_walk_ms=55.005 rootfs_small_write_us=378.041 rootfs_small_fsync_us=1886.612 vol_lock_write_unlock_us=19.010 vol_lock_write_fsync_us=676.790 vol_create_tree_ms=275.340 vol_seq_rw_mibs=577.844 coldstart_cold_wall_ms=50.831 coldstart_cold_read_ms=5.783 coldstart_warm_wall_ms=47.222 coldstart_warm_read_ms=2.758
  [rvisor run 3/3] rootfs_seq_read_mibs=525.262 rootfs_seq_read_ms=7.615 rootfs_rand_read_us=2.893 rootfs_walk_ms=1.675 rootfs_small_write_us=12.522 rootfs_small_fsync_us=17.964 vol_lock_write_unlock_us=— vol_lock_write_fsync_us=— vol_create_tree_ms=4.992 vol_seq_rw_mibs=2321.283 coldstart_cold_wall_ms=15.344 coldstart_cold_read_ms=8.453 coldstart_warm_wall_ms=14.274 coldstart_warm_read_ms=7.518
  [rvisor run 3/3] gap vol_lock_write_fsync_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)
  [rvisor run 3/3] gap vol_lock_write_unlock_us: fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)

--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | rvisor | runsc vs native | rvisor vs runsc |
|---|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 14231.7 MiB/s [12805.2 .. 14301.2] | 1719.9 MiB/s [1420.7 .. 1854.8] | 555.0 MiB/s [525.3 .. 589.4] | 8.27x slower | 3.10x slower |
| rootfs_seq_read_ms (4 MiB total) | 0.281 ms [0.280 .. 0.312] | 2.326 ms [2.157 .. 2.816] | 7.207 ms [6.786 .. 7.615] | 8.27x slower | 3.10x slower |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.41 us/op [0.39 .. 0.45] | 5.68 us/op [5.20 .. 8.53] | 2.89 us/op [2.37 .. 3.10] | 13.72x slower | 1.96x faster |
| rootfs_walk_ms (200 nested files lstat) | 0.616 ms [0.571 .. 0.653] | 55.005 ms [51.203 .. 62.594] | 1.675 ms [1.390 .. 1.784] | 89.25x slower | 32.84x faster |
| rootfs_small_write_us (200 x 4 KiB create+write) | 31.86 us/file [29.59 .. 35.20] | 408.83 us/file [378.04 .. 501.23] | 14.69 us/file [12.52 .. 15.07] (into the image's in-memory copy-up overlay) | 12.83x slower | not the same work |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 1672.1 us/file [1417.1 .. 2164.6] | 2189.6 us/file [1886.6 .. 3171.8] | 18.2 us/file [18.0 .. 20.7] (into the image's in-memory copy-up overlay; fsync reaches no disk) | 1.31x slower (ranges overlap) | not the same work |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 1.93 us/txn [1.92 .. 1.95] | 16.72 us/txn [15.37 .. 19.01] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 8.68x slower | — |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 551.8 us/txn [541.9 .. 826.2] | 699.7 us/txn [676.8 .. 757.2] | — (fcntl(fd, F_SETLKW, {F_WRLCK, SEEK_SET, 0, 4096}) failed: errno 22 (Invalid argument)) | 1.27x slower (ranges overlap) | — |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 22.77 ms [19.79 .. 23.39] | 275.34 ms [263.32 .. 296.25] | 5.42 ms [4.99 .. 5.85] (warden tmpfs /tmp, not a shared volume) | 12.09x slower | not the same work |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 4157.2 MiB/s [4133.3 .. 4478.2] | 570.8 MiB/s [545.7 .. 577.8] | 2019.7 MiB/s [1700.6 .. 2321.3] (warden tmpfs /tmp, not a shared volume) | 7.28x slower | not the same work |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 2.26 ms [2.17 .. 2.36] | 51.14 ms [50.83 .. 54.59] | 15.34 ms [15.25 .. 16.22] | 22.65x slower | 3.33x faster |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 1.830 ms [1.765 .. 1.926] | 5.748 ms [4.884 .. 5.783] | 8.502 ms [8.453 .. 8.684] | 3.14x slower | 1.48x slower |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 0.60 ms [0.56 .. 0.74] | 47.78 ms [47.22 .. 50.65] | 14.27 ms [14.13 .. 14.55] | 79.38x slower | 3.35x faster |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.223 ms [0.222 .. 0.259] | 2.893 ms [2.758 .. 3.171] | 7.501 ms [7.126 .. 7.518] | 12.99x slower | 2.59x slower |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 7.89s
```

---

## Earlier record: two columns at `ec4ea03`, before the warden had a file system

Kept as recorded, minus its projections of how `rvisor` would perform (written before `rvisor` could run the workload, and contradicted by the measured path above) and its note that the warden was not wired.

### Environment & Metadata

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

### Summary Table (3 Interleaved Back-to-Back Runs)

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

### Methodology & Truthful Reporting Notes

1. **Real `rvisor-blob` + `rvisor-image` (`RVIM`) fixture pipeline:** Both Workload 1's rootfs tree (`215` inodes: `200` nested files across `10` subdirectories + `4 MiB` structured/PRNG payload) and Workload 3's `4 MiB` blob payload are ingested into a fresh `rvisor_blob::LocalDirStore` via `rvisor_image::ingest_dir` (`10.88 ms`, `2` data blobs, `RVIM` image `5905529a270108bd..`) and materialized back out via `rvisor_image::ImageReader`. Every run verifies exact sequential XOR checksum (streaming across arbitrary short `read()` boundaries), deterministic random-`pread` XOR checksum, walked file count, and walked byte count.
2. **Why Workload 1 disables `runsc do`'s default tmpfs overlay:** By default, `runsc do` enables `-force-overlay=true`, wrapping `/` in an in-memory tmpfs upper layer where `fsync()` completes in ~40 µs without flushing to host `ext4` (which would falsely appear ~30× faster than native Linux `ext4` `fsync()`). Passing `--overlay2=none` + `-force-overlay=false` routes both reads (`directfs`, `cache=fscache`) and writes/`fsync` to the exact same host `ext4` filesystem as native Linux.
3. **Cold vs. warm host page cache via `POSIX_FADV_DONTNEED` (no root `drop_caches`):** Before each cold iteration in Workload 3, the harness runs the C workload natively in `evict` mode (`posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED)`). On WSL2 Linux `6.18.58.1` (`ext4` on `/dev/sdd`), this reliably evicts the Linux VM's guest page cache and forces a virtual-disk read:
   - **Native Linux:** `coldstart_cold_read_ms` rises **9.18×** (`0.193 ms` warm -> `1.771 ms` cold, `+1.578 ms`), and end-to-end `coldstart_cold_wall_ms` rises **4.35×** (`0.49 ms` -> `2.13 ms`).
   - **`runsc`:** `coldstart_cold_read_ms` rises **1.55×** with zero overlap across runs (`2.310 ms [2.262 .. 2.566]` warm -> `3.584 ms [3.357 .. 3.738]` cold, `+1.274 ms`). Because `runsc` sandbox startup (~34–36 ms) dominates end-to-end wall time, `coldstart_cold_wall_ms` (`38.84 ms [37.51 .. 38.91]`) and `coldstart_warm_wall_ms` (`36.86 ms [36.39 .. 37.65]`) have a small range overlap (`37.51..37.65 ms`) even though the in-guest read delta is cleanly separated.
   - Note that `POSIX_FADV_DONTNEED` evicts only the Linux kernel's page cache inside WSL2; it cannot flush the outer Windows host's VHDX cache or NVMe drive DRAM.
4. **Host `fsync`/`fdatasync` overhead separation:** Both `rootfs_small_fsync_us` (`1200.2 µs [1129.6 .. 1237.4]` native vs `1356.9 µs [1330.9 .. 1439.9]` `runsc`, `+157 µs`) and `vol_lock_write_fsync_us` (`448.6 µs [442.0 .. 487.5]` native vs `543.5 µs [520.5 .. 574.4]` `runsc`, `+95 µs`) show non-overlapping spreads where host ext4/VHDX commit latency dominates both columns while `runsc` adds ~95–157 µs of sentry/directfs overhead per transaction.

---

### Verbatim Raw Output (Commit `ec4ea03702d5f361b9afcfd9b1100cdf0e82177c`)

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

### Not Measured on This Host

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

---

## Overlay Small-Write Patch Scaling (`#232` follow-up, `overlay_patch_scaling`)

Benchmarks `apply_overlay_to_image` for many small 4 KiB `patch_file_extents` writes into a 64 MiB file, both when the file starts as a buffered `write_file` (`NewBytes`) and when it starts as a committed 64 MiB base-extent file (`MemoryStore`, 3 trials each).

- **Command:** `cargo bench -p rvisor-image --bench overlay_patch_scaling` (exit `0`)
- **Benchmark source:** [`benches/overlay_patch_scaling.rs`](benches/overlay_patch_scaling.rs)
- **Commit:** `f01802fa`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` (`--release` / optimized)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), ~78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`, shared host (1-minute load average `41.29` before and after the run).

### Summary (median [min .. max] across 3 trials)

| Workload (64 MiB file, `MemoryStore`) | Median [min .. max] | Key Counters |
|---|---|---|
| `buffered_64mib_1000_seq_4k` (64 MiB `write_file` + 1,000 seq 4 KiB patches) | 82.094 ms [79.065 .. 100.840] | 9 data blobs, 67,108,864 B written, 9 extents |
| `buffered_64mib_4000_rand_4k` (64 MiB `write_file` + 4,000 rand 4 KiB patches) | 97.681 ms [90.547 .. 132.584] | 63 data blobs, 67,108,864 B written, 118 extents |
| `base_64mib_1000_seq_4k` (64 MiB base extents + 1,000 seq 4 KiB patches) | 6.517 ms [6.431 .. 7.642] | 1 data blob, 4,096,000 B written, 8 reused base extents, 9 extents |
| `base_64mib_4000_rand_4k` (64 MiB base extents + 4,000 rand 4 KiB patches) | 46.876 ms [29.059 .. 48.925] | 2 data blobs, 14,589,952 B written, 2,786 reused base extents, 5,567 extents |

### What was decided

Borrowing `&'a [u8]` slices inside `OverlayTree<'a>` / `PatchSet<'a>` (`PatchEntry<'a>` / `PatchDataRef<'a>`) eliminates the O(N × file\_size) `Vec::to_vec()` copies on every `slice_patch` split as well as the upfront `bytes.clone()` / `patches.clone()` copies during overlay replay, and replacing `Vec::splice` in `splice_extents` with a single-pass O(N + M) merge keeps heavily fragmented extent splicing linear. Under load average `41.29`, 64 MiB + 1,000 sequential 4 KiB buffered patches commits in 82 ms median (storing exactly 64 MiB once) rather than copying ~64 GiB.

### Not measured

- Disk-backed `LocalDirStore`, quiet host, and `arm64` Linux hardware.

### Raw output

```text
=== rvisor-image Overlay Small-Write Patch Scaling Benchmark (64 MiB file, 3 trials, MemoryStore) ===
  [buffered_64mib_1000_seq_4k trial 1/3] commit_ms=100.840 data_blobs=9 data_bytes=67108864 extents=9
  [buffered_64mib_1000_seq_4k trial 2/3] commit_ms=82.094 data_blobs=9 data_bytes=67108864 extents=9
  [buffered_64mib_1000_seq_4k trial 3/3] commit_ms=79.065 data_blobs=9 data_bytes=67108864 extents=9
SUMMARY buffered_64mib_1000_seq_4k: median=82.094 ms [79.065 .. 100.840] | data_blobs=9 data_bytes=67108864 extents=9
  [buffered_64mib_4000_rand_4k trial 1/3] commit_ms=132.584 data_blobs=63 data_bytes=67108864 extents=118
  [buffered_64mib_4000_rand_4k trial 2/3] commit_ms=90.547 data_blobs=63 data_bytes=67108864 extents=118
  [buffered_64mib_4000_rand_4k trial 3/3] commit_ms=97.681 data_blobs=63 data_bytes=67108864 extents=118
SUMMARY buffered_64mib_4000_rand_4k: median=97.681 ms [90.547 .. 132.584] | data_blobs=63 data_bytes=67108864 extents=118
  [base_64mib_1000_seq_4k trial 1/3] commit_ms=6.517 data_blobs=1 data_bytes=4096000 reused_base_extents=8 extents=9
  [base_64mib_1000_seq_4k trial 2/3] commit_ms=7.642 data_blobs=1 data_bytes=4096000 reused_base_extents=8 extents=9
  [base_64mib_1000_seq_4k trial 3/3] commit_ms=6.431 data_blobs=1 data_bytes=4096000 reused_base_extents=8 extents=9
SUMMARY base_64mib_1000_seq_4k: median=6.517 ms [6.431 .. 7.642] | data_blobs=1 data_bytes=4096000 reused_base_extents=8 extents=9
  [base_64mib_4000_rand_4k trial 1/3] commit_ms=46.876 data_blobs=2 data_bytes=14589952 reused_base_extents=2786 extents=5567
  [base_64mib_4000_rand_4k trial 2/3] commit_ms=48.925 data_blobs=2 data_bytes=14589952 reused_base_extents=2786 extents=5567
  [base_64mib_4000_rand_4k trial 3/3] commit_ms=29.059 data_blobs=2 data_bytes=14589952 reused_base_extents=2786 extents=5567
SUMMARY base_64mib_4000_rand_4k: median=46.876 ms [29.059 .. 48.925] | data_blobs=2 data_bytes=14589952 reused_base_extents=2786 extents=5567
```

---

## `ExtentFs` Overlay Export: In-Place `commit_image_delta` vs Path-Replay `apply_overlay_to_image`

Measures exporting a single-file 4 KiB write from a mounted `ExtentFs` overlay into a new `RVIM` image across synthetic base images of 5,051 / 50,501 / 500,501 inodes (index sizes `554 KB` / `5.54 MB` / `55.04 MB`), comparing `ExtentFs::overlay_changes` + inode-addressed `commit_image_delta` against path-replaying `apply_overlay_to_image` in the same invocation.

- **Command:** `cargo test --release -p rvisor-warden --test rootfs_overlay_export -- --ignored --nocapture --test-threads=1` (3 back-to-back invocations)
- **Commit:** `storage-overlay-export` (`39f67609` merged with `main` `681a1881`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), shared host (1-min load average ~5.25 at end)
- **Exit status:** `0` across all 3 runs

### Raw Output (3 Runs)

```text
Run 1:
| inodes | index bytes | scan + delta (ms) | in-place commit (ms) | replay commit (ms) | data blobs |
|---|---|---|---|---|---|
| 5051 | 554416 | 0.02 (0.02-0.02) | 1.06 (0.68-2.44) | 3.27 (1.89-5.12) | 1 |
| 50501 | 5543116 | 0.03 (0.02-0.03) | 7.67 (5.68-10.87) | 32.50 (26.98-44.17) | 1 |
| 500501 | 55043116 | 0.02 (0.02-0.03) | 114.83 (106.70-207.09) | 412.65 (337.68-718.79) | 1 |

Run 2:
| inodes | index bytes | scan + delta (ms) | in-place commit (ms) | replay commit (ms) | data blobs |
|---|---|---|---|---|---|
| 5051 | 554416 | 0.01 (0.01-0.02) | 0.54 (0.49-1.25) | 1.91 (1.55-2.82) | 1 |
| 50501 | 5543116 | 0.02 (0.02-0.05) | 5.15 (4.98-8.77) | 18.35 (16.76-25.70) | 1 |
| 500501 | 55043116 | 0.02 (0.02-0.02) | 112.80 (92.69-129.65) | 312.60 (297.79-386.66) | 1 |

Run 3:
| inodes | index bytes | scan + delta (ms) | in-place commit (ms) | replay commit (ms) | data blobs |
|---|---|---|---|---|---|
| 5051 | 554416 | 0.02 (0.01-0.02) | 0.58 (0.52-1.23) | 1.79 (1.58-2.87) | 1 |
| 50501 | 5543116 | 0.02 (0.02-0.02) | 5.15 (5.08-8.06) | 21.04 (19.01-25.76) | 1 |
| 500501 | 55043116 | 0.02 (0.02-0.02) | 98.35 (68.71-135.73) | 323.75 (272.93-394.24) | 1 |
```

### Decision

Ship inode-addressed `ImageDelta` + `commit_image_delta` for `ExtentFs` rootfs export:
- `ExtentFs::overlay_changes` scan + delta construction is **0.01–0.03 ms** independent of base image size (O(dirty), not O(image)).
- `commit_image_delta` is **2.8x–4.2x faster** than path-replay `apply_overlay_to_image` across every image size (`0.54–1.06 ms` vs `1.79–3.27 ms` at 5k inodes; `5.15–7.67 ms` vs `18.35–32.50 ms` at 50k; `98.35–114.83 ms` vs `312.60–412.65 ms` at 500k), writes only **1 data blob** for the changed extent, and preserves all base inode IDs and untouched extents directly without path ordering.
- Not measured: `arm64` Linux or live S3 store upload latency.

## Vivid Root Disk: Image to ext4 with e2fsprogs (`vivid_disk`, `measure_synthetic_large_images`)

What it costs to turn a stored image into the ext4 root disk a Vivid job boots from (#1918), with the first mechanism (#1936): the image's tree is staged in a work directory, `mke2fs -d` builds the file system from it, and `debugfs` sets owners, modes, times, special files and extended attributes per inode. Two synthetic images: about 300 MiB in 20,000 files and about 1 GiB in 100,000 files, read from a local store.

### Command

```sh
cargo test --release -p rvisor-image --test vivid_disk measure_synthetic_large_images -- --ignored --nocapture
```

### Environment

- **Commit:** `877bd716cbc32cdcc752b8dda650d23caff06775` (`storage/vivid-root-disk`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Tools:** e2fsprogs 1.47.0 (`mke2fs`, `debugfs`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **File system of the temporary directory:** ext4
- Three invocations back to back. Everything is page cache to page cache; nothing is synced except what the tools sync themselves.

### Summary (3 Invocations, median `[min..max]`, seconds)

| Image | Staging | `mke2fs -d` | `debugfs` | Total |
|---|---|---|---|---|
| 300 MiB, 20,000 files | 0.460 `[0.449..0.478]` | 0.709 `[0.709..0.810]` | 0.960 `[0.935..0.986]` | 2.129 `[2.092..2.274]` |
| 1 GiB, 100,000 files | 2.193 `[2.172..2.199]` | 3.700 `[3.271..3.796]` | 5.556 `[5.355..5.579]` | 11.428 `[10.826..11.568]` |

Work directory at its peak: 304 MiB (300 MiB image) and 1,047 MiB (1 GiB image) apparent. Output: 353 MiB allocated of a 376 MiB disk, and 1,234 MiB of a 1,389 MiB disk; the disks here are sized at the estimated minimum, so little of them is free space.

After this record the builder was changed to give `mke2fs` its own configuration, with one inode per 16 KiB at every size where the host's file gave a disk under 512 MiB one per 4 KiB. The 300 MiB image's disk has fewer inodes since and allocates 336 MiB instead of 353 MiB; the 1 GiB image's disk is unchanged. One invocation after the change, same machine and command: totals 2.290 s and 11.286 s, inside the ranges above. The table is not re-recorded.

### Reading

- **Acceptable for the first slice, where a conversion happens once per image and guest-support version and never at a job's start:** about 2 s for the smaller image and about 11 s for the larger.
- **The per-inode `debugfs` pass is the largest part,** 43% to 50% of the total across the six runs, 48 µs per inode for the smaller image and 55 µs for the larger at the medians. It exists because the tree is staged without root. It is the first thing a writer of our own, or a privileged staging path, would remove.
- **The image's bytes are written twice,** once into the staging tree and once into the file system, and the work directory needs as much room as the image's data on top of the output.
- This is the baseline for the comparison #1936 asks for once a guest boots end to end (conversion time, bytes newly written to the store, and reuse on the next revision of an image). Bytes written to the store and reuse across revisions are not measured here: this measurement ends at the ext4 file.
- Not measured: images with many hard links, extended attributes or special files; a store behind the pager or a network; arm64.

### Raw Output (All 3 Invocations)

```text
MEASURE 300MiB-20k: files=20000 inodes=20201 logical_mib=300.0 disk_mib=375.9 stage_s=0.478 mke2fs_s=0.810 debugfs_s=0.986 total_s=2.274 peak_work_apparent_mib=304.2 peak_work_alloc_mib=317.5 out_alloc_mib=353.1 out_apparent_mib=375.9 (gen_s=0.012)
MEASURE 1GiB-100k: files=100000 inodes=100501 logical_mib=1025.4 disk_mib=1389.3 stage_s=2.172 mke2fs_s=3.700 debugfs_s=5.556 total_s=11.428 peak_work_apparent_mib=1046.5 peak_work_alloc_mib=1194.9 out_alloc_mib=1233.8 out_apparent_mib=1389.3 (gen_s=0.039)
```

```text
MEASURE 300MiB-20k: files=20000 inodes=20201 logical_mib=300.0 disk_mib=375.9 stage_s=0.460 mke2fs_s=0.709 debugfs_s=0.960 total_s=2.129 peak_work_apparent_mib=304.2 peak_work_alloc_mib=317.5 out_alloc_mib=353.1 out_apparent_mib=375.9 (gen_s=0.012)
MEASURE 1GiB-100k: files=100000 inodes=100501 logical_mib=1025.4 disk_mib=1389.3 stage_s=2.193 mke2fs_s=3.796 debugfs_s=5.579 total_s=11.568 peak_work_apparent_mib=1046.5 peak_work_alloc_mib=1194.9 out_alloc_mib=1233.8 out_apparent_mib=1389.3 (gen_s=0.031)
```

```text
MEASURE 300MiB-20k: files=20000 inodes=20201 logical_mib=300.0 disk_mib=375.9 stage_s=0.449 mke2fs_s=0.709 debugfs_s=0.935 total_s=2.092 peak_work_apparent_mib=304.2 peak_work_alloc_mib=317.5 out_alloc_mib=353.1 out_apparent_mib=375.9 (gen_s=0.012)
MEASURE 1GiB-100k: files=100000 inodes=100501 logical_mib=1025.4 disk_mib=1389.3 stage_s=2.199 mke2fs_s=3.271 debugfs_s=5.355 total_s=10.826 peak_work_apparent_mib=1046.5 peak_work_alloc_mib=1194.9 out_alloc_mib=1233.8 out_apparent_mib=1389.3 (gen_s=0.031)
```

## Root-Disk Control Row, Host Side: a Corpus from its Tar to a Private Disk per Job (`root_disk_control`, #1971)

The control row of the root-disk comparison (#1971): what the path a Vivid job takes today costs on the host for the comparison's corpora, before any guest runs. One invocation takes one corpus through every step and prints a line per phase:

1. the corpus as a tar (`CorpusSpec`, the generator of the comparison);
2. ingest of that tar into a local store (`ingest_rootfs_tar`);
3. the image as an ext4 disk (`build_root_disk`: staging, `mke2fs -d`, `debugfs`);
4. `e2fsck` on the disk, and the first, middle and last file read back and compared with the manifest;
5. the disk as an extent tree in the store (`write_disk_tree`);
6. the base file on a worker with an empty cache (`BaseDiskCache::ensure`), and again with it cached;
7. a private copy for each of two jobs (`JobDisk::create`);
8. the built disk, the base and a job's copy hashed, which must be the same bytes;
9. 1,024 pages written in one job and a capture (`JobDisk::capture`).

Each phase has its wall time, the CPU time of the process and of the tools it waited for, and the process's own peak memory. Nothing boots a guest; the guest rows of the comparison are measured elsewhere.

The work directory was on the host's ext4 file system, a network block volume, for most runs, and on a memory file system (`tmpfs`) for one run of each corpus. The two differ by a factor of four on the largest corpus, and the record keeps them apart: the memory file system run is what the code costs, the ext4 runs are what it cost on this host's disk.

Corpora: `files-1000`, `files-50000` and `files-2000000` (small files in nested, wide and deep directories, with hard links, symlinks and extended attributes) and `payload` (2,000 files, 7.96 GB, mostly large).

### Command

```sh
cargo bench -q -p rvisor-image --bench root_disk_control -- <corpus> --work <dir> --jobs 2
```

### Environment

- **Commits** (`storage/root-disk-control`): ext4 run 1 of `files-2000000` and of `payload` at `92dffdd6`, which printed one peak for the whole process; ext4 runs 1 to 3 of the small corpora and run 2 of the large ones at `b980ce65`, which prints the peak per phase; the last ext4 run of each corpus and every memory file system run at `7cbfde0b`, which also prints the conversion's staging, `mke2fs` and `debugfs` times. The three differ only in what the benchmark prints; `7cbfde0b` also has `main` merged in, which changed none of the crates the benchmark uses. After the review of #2094 the benchmark refuses a run directory that already exists, and the disk builder takes a relative work directory; no phase changed and no run here was repeated for it.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Tools:** e2fsprogs 1.47.0 (`mke2fs`, `debugfs`, `e2fsck`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **File system of the work directory:** ext4 on a network block volume (no reflinks) for the ext4 runs; `tmpfs` for the memory file system runs (`--work` on a directory under `/dev/shm`)
- **Host load:** the host was shared throughout. 1-minute load average 11.0 at the start of run 1 of `files-2000000`, 2.9 at the start of run 2, 7.5 at the start of run 3. During run 3 the author's own test and build jobs ran on the host at low priority. The ext4 runs of a large corpus were 35 to 50 minutes apart; those of a small one back to back, except the last. The memory file system runs followed the last ext4 run, at a load average of 2.8 to 5.6.
- No network, no pager daemon, and nothing synced except what the tools sync themselves. The ext4 runs were meant to be page cache to page cache and were not; see "What the ext4 runs waited for" below.

### Summary (seconds, every run)

A blank cell is a figure that run's commit did not print.

**`files-1000`** (4 runs on ext4, one on the memory file system)

| phase | ext4 run 1 | ext4 run 2 | ext4 run 3 | ext4 run 4 | memory fs |
|---|---|---|---|---|---|
| corpus tar | 0.008 | 0.008 | 0.008 | 0.011 | 0.008 |
| ingest | 0.011 | 0.010 | 0.010 | 0.013 | 0.010 |
| image to ext4, wall | 0.164 | 0.162 | 0.166 | 0.162 | 0.102 |
| image to ext4, CPU of this process and the tools | 0.08 | 0.09 | 0.08 | 0.09 | 0.09 |
| of which staging |  |  |  | 0.017 | 0.010 |
| of which `mke2fs -d` |  |  |  | 0.056 | 0.031 |
| of which `debugfs` |  |  |  | 0.081 | 0.056 |
| `e2fsck` and three files read back | 0.016 | 0.018 | 0.011 | 0.016 | 0.010 |
| disk to extent tree | 0.010 | 0.009 | 0.009 | 0.010 | 0.009 |
| base file, empty worker cache | 0.009 | 0.010 | 0.013 | 0.010 | 0.002 |
| private copy, job 0 | 0.002 | 0.002 | 0.002 | 0.002 | 0.002 |
| private copy, job 1 | 0.002 | 0.002 | 0.002 | 0.002 | 0.002 |
| 1,024 pages written | 0.014 | 0.015 | 0.017 | 0.013 | 0.002 |
| capture | 0.007 | 0.007 | 0.007 | 0.008 | 0.006 |
| peak memory of the process during ingest, kB | 9240 | 9244 | 9272 | 9240 | 9248 |

Disk 67,108,864 bytes, 11,390,976 allocated, 1,055 inodes; tree 6,328,320 data bytes in 1 blob; a job's copy 6,328,320 bytes allocated; capture added 4,241,312 bytes to the store.

**`files-50000`** (4 runs on ext4, one on the memory file system)

| phase | ext4 run 1 | ext4 run 2 | ext4 run 3 | ext4 run 4 | memory fs |
|---|---|---|---|---|---|
| corpus tar | 0.336 | 0.329 | 0.334 | 0.331 | 0.337 |
| ingest | 0.445 | 0.442 | 0.448 | 0.445 | 0.454 |
| image to ext4, wall | 13.896 | 12.665 | 12.305 | 12.256 | 11.394 |
| image to ext4, CPU of this process and the tools | 12.14 | 12.17 | 12.10 | 12.09 | 11.37 |
| of which staging |  |  |  | 0.909 | 0.489 |
| of which `mke2fs -d` |  |  |  | 3.297 | 3.120 |
| of which `debugfs` |  |  |  | 7.593 | 7.566 |
| `e2fsck` and three files read back | 0.229 | 0.041 | 0.037 | 0.043 | 0.039 |
| disk to extent tree | 0.238 | 0.240 | 0.237 | 0.248 | 0.227 |
| base file, empty worker cache | 0.145 | 0.136 | 0.145 | 0.148 | 0.108 |
| private copy, job 0 | 0.101 | 0.105 | 0.110 | 0.104 | 0.104 |
| private copy, job 1 | 0.103 | 0.102 | 0.104 | 0.105 | 0.105 |
| 1,024 pages written | 0.047 | 0.048 | 0.048 | 0.048 | 0.002 |
| capture | 0.027 | 0.027 | 0.027 | 0.027 | 0.018 |
| peak memory of the process during ingest, kB | 198984 | 200604 | 198196 | 199500 | 200560 |

Disk 469,762,048 bytes, 316,985,344 allocated, 50,674 inodes; tree 298,831,872 data bytes in 36 blobs; a job's copy 298,831,872 bytes allocated; capture added 4,361,331 bytes to the store.

**`payload`** (3 runs on ext4, one on the memory file system)

| phase | ext4 run 1 | ext4 run 2 | ext4 run 3 | memory fs |
|---|---|---|---|---|
| corpus tar | 16.955 | 16.634 | 17.772 | 16.597 |
| ingest | 42.114 | 32.650 | 22.726 | 21.558 |
| image to ext4, wall | 83.253 | 70.289 | 72.684 | 34.291 |
| image to ext4, CPU of this process and the tools | 38.94 | 37.94 | 38.41 | 34.29 |
| of which staging |  |  | 30.436 | 2.653 |
| of which `mke2fs -d` |  |  | 41.780 | 31.166 |
| of which `debugfs` |  |  | 0.131 | 0.106 |
| `e2fsck` and three files read back | 2.643 | 2.523 | 8.901 | 2.449 |
| disk to extent tree | 5.185 | 4.752 | 15.846 | 4.444 |
| base file, empty worker cache | 32.054 | 8.151 | 6.947 | 2.003 |
| private copy, job 0 | 13.917 | 2.144 | 2.068 | 1.886 |
| private copy, job 1 | 8.074 | 2.119 | 2.115 | 1.880 |
| 1,024 pages written | 0.047 | 0.113 | 0.050 | 0.003 |
| capture | 0.079 | 0.078 | 0.082 | 0.054 |
| peak memory of the process during ingest, kB |  | 4108296 | 4109888 | 4110224 |

Disk 11,341,398,016 bytes, 6,333,952,000 allocated, 2,070 inodes; tree 6,090,088,448 data bytes in 726 blobs; a job's copy 6,090,088,448 bytes allocated; capture added 4,872,727 bytes to the store.

**`files-2000000`** (3 runs on ext4, one on the memory file system)

| phase | ext4 run 1 | ext4 run 2 | ext4 run 3 | memory fs |
|---|---|---|---|---|
| corpus tar | 13.533 | 13.647 | 14.052 | 13.579 |
| ingest | 33.012 | 27.207 | 34.097 | 21.335 |
| image to ext4, wall | 2056.487 | 2051.142 | 2092.098 | 481.410 |
| image to ext4, CPU of this process and the tools | 588.60 | 569.46 | 575.48 | 481.45 |
| of which staging |  |  | 50.218 | 19.701 |
| of which `mke2fs -d` |  |  | 1666.816 | 134.757 |
| of which `debugfs` |  |  | 343.167 | 318.313 |
| `e2fsck` and three files read back | 3.055 | 2.341 | 1.307 | 1.295 |
| disk to extent tree | 45.870 | 44.787 | 40.958 | 8.584 |
| base file, empty worker cache | 29.821 | 28.755 | 65.892 | 3.861 |
| private copy, job 0 | 15.337 | 3.862 | 15.628 | 3.601 |
| private copy, job 1 | 5.632 | 3.884 | 9.079 | 3.561 |
| 1,024 pages written | 0.097 | 0.097 | 0.169 | 0.002 |
| capture | 0.205 | 0.151 | 0.185 | 0.078 |
| peak memory of the process during ingest, kB |  | 8054152 | 8052968 | 8068716 |

Disk 17,112,760,320 bytes, 12,099,022,848 allocated, 2,025,337 inodes; tree 11,979,878,400 data bytes in 1429 blobs; a job's copy 11,979,890,688 bytes allocated; capture added 5,354,307 bytes to the store.

Every built disk passed `e2fsck` and the three files read back matched the manifest, in every run. The built disk, the materialised base and a job's copy hashed to the same bytes, and to the same digest in every run of a corpus on either file system (`627b4be3…` for `files-1000`, `0383047a…` for `files-50000`, `7982564f…` for `files-2000000`, `a47e0cd2…` for `payload`).

### What the ext4 runs waited for

The conversion of `files-2000000` took 2,051 to 2,092 s on ext4 and 481 s on the memory file system, with 569 to 589 s and 481 s of CPU. The difference is `mke2fs -d` waiting for reads from the volume: 1,667 s on ext4 in run 3 against 135 s. Observed during that run, about 22 minutes into `mke2fs`:

- `mke2fs` used about 6% of a CPU and was in disk sleep in eight of ten samples half a second apart. Its `/proc/<pid>/io` showed 9.8 GB read from the device and 10.4 GB written.
- Of seven directories of staged files sampled while `mke2fs` was part-way through them (300 files each, by `mincore`), five were fully resident and two not at all; 300 files sampled elsewhere in the staging tree were not resident either. The benchmark's process had written all of them 25 minutes earlier. 17% of the disk image `mke2fs` was writing was resident.
- The host's page cache stayed between 10.6 and 11.4 GiB from the first sample, 22 minutes into `mke2fs`, to the end of `debugfs` twelve minutes later, with over 320 GiB of memory free, and grew by 45 GiB in the four minutes of phases that followed.
- Over ten minutes that covered the end of `mke2fs` and all of `debugfs`, the kernel's reclaim counters did not move (`pgsteal_kswapd`, `pgsteal_direct`), and `drop_pagecache` was zero since boot. The process's control group had no memory limit.

So the files left the page cache without memory pressure and without anyone dropping caches, and what removes them was not established. It is not constant on this host either: at a quiet moment a 200 MiB file was fully resident 40 s after it was written, and in an earlier check during the run another was 18% resident after 20 s. Until that is understood, a wall time from this volume that involves reading back a large file just written is a property of the host as much as of the code. The other phases show the same gap: the base file took 28.8 to 65.9 s on ext4 and 3.9 s on the memory file system, the extent tree 41 to 46 s against 8.6 s, a job's copy 3.9 to 15.6 s against 3.6 s.

### Reading

- **The conversion's compute cost is linear in the file count, about 0.24 ms a file.** On the memory file system: 0.10 s for 1,000 files, 11.4 s for 50,000 (228 µs a file), 481 s for 2,000,000 (241 µs a file). The CPU time on ext4 agrees (242 µs a file at 50,000, 285 to 294 µs at 2,000,000).
- **Two thirds of it is the per-inode `debugfs` pass:** 318 s of the 481 s at 2,000,000 files (157 µs an inode) and 7.6 s of 11.4 s at 50,000 (149 µs). `mke2fs -d` is 135 s (67 µs a file) and staging 20 s. For `payload`, where the bytes dominate, `mke2fs` is 31 s of 34 s, about 255 MB/s.
- **Eight minutes for 2,000,000 files is the number storage's own ext4 writer (slice 3 of #1971) has to beat,** and it says where: the `debugfs` pass and the staging copy exist only because the tree is staged as files without root, and a writer that lays out the file system itself needs neither.
- **On this host's network volume the same conversion took 34 to 35 minutes,** three times, within 41 s of each other. A builder that stages onto such a volume pays that. Where the image's data fits, a memory or local file system for the builder's work directory is the cheap fix; that is an operational choice and is not made here.
- **A job's private copy is the whole image:** 11.98 GB allocated and 3.6 s at memory speed for `files-2000000`, 6.09 GB and 1.9 s for `payload`; 3.9 to 15.6 s and 2.1 to 13.9 s on ext4. This is the per-job cost the lazy disk removes (`lazy_disk` record in `rvisor-worker-pager`, on two smaller disks).
- **The base file on a worker that has not seen the image** is one write of the image's data: 3.9 s for 12 GB and 2.0 s for 6 GB on the memory file system, 29 to 66 s and 7 to 32 s on ext4.
- **A capture costs what the job wrote.** 1,024 written pages are captured in 0.08 s on the 17 GB disk on the memory file system and 0.15 to 0.21 s on ext4, 0.006 to 0.008 s on the 64 MiB disk, and add 4.2 to 5.4 MB to the store.
- **Ingest holds every small file in memory until it finishes:** 8.05 to 8.07 GB resident for `files-2000000`, and the process stays near 6.8 GB through every later phase. Tracked in #2078.
- **What this decides:** nothing is switched. It is the row the other layouts of #1971 are read against, and it names the two costs worth removing first: the conversion's `debugfs` pass at build time and the whole-image copy per job.
- **Not measured:** anything in a guest (boot, first exec, first file read); a deliberately cold page cache; a local disk; a file system with reflinks, where the private copy would be cheap; a remote store or a pager; more than two jobs; arm64. The memory file system figures are one run a corpus.

### Raw Output (ext4, `files-1000`, runs 1 to 4)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3212 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.011 cpu_seconds=0.02 peak_rss_kib=9240 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4 seconds=0.164 cpu_seconds=0.08 peak_rss_kib=8040 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.016 cpu_seconds=0.02 peak_rss_kib=8948 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.010 cpu_seconds=0.01 peak_rss_kib=17184 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.009 cpu_seconds=0.00 peak_rss_kib=12020 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12020 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12020 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12020 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.141 cpu_seconds=0.14 peak_rss_kib=12020 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.014 cpu_seconds=0.01 peak_rss_kib=12020 dirty_pages=1024
phase=job_capture seconds=0.007 cpu_seconds=0.00 peak_rss_kib=12024 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3140 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=9244 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4 seconds=0.162 cpu_seconds=0.09 peak_rss_kib=7988 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.018 cpu_seconds=0.01 peak_rss_kib=8896 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.009 cpu_seconds=0.01 peak_rss_kib=17196 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.010 cpu_seconds=0.00 peak_rss_kib=11968 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=11968 
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=11968 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=11968 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.140 cpu_seconds=0.13 peak_rss_kib=11968 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.015 cpu_seconds=0.01 peak_rss_kib=11968 dirty_pages=1024
phase=job_capture seconds=0.007 cpu_seconds=0.01 peak_rss_kib=11972 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3140 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=9272 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4 seconds=0.166 cpu_seconds=0.08 peak_rss_kib=9272 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.011 cpu_seconds=0.02 peak_rss_kib=9272 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.009 cpu_seconds=0.02 peak_rss_kib=16952 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.013 cpu_seconds=0.00 peak_rss_kib=11968 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=11968 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=11968 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=11968 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.139 cpu_seconds=0.13 peak_rss_kib=11968 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.017 cpu_seconds=0.01 peak_rss_kib=11968 dirty_pages=1024
phase=job_capture seconds=0.007 cpu_seconds=0.01 peak_rss_kib=11972 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.011 cpu_seconds=0.00 peak_rss_kib=3144 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.013 cpu_seconds=0.01 peak_rss_kib=9240 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4 seconds=0.162 cpu_seconds=0.09 peak_rss_kib=8028 stage_seconds=0.017 mke2fs_seconds=0.056 debugfs_seconds=0.081 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.016 cpu_seconds=0.02 peak_rss_kib=8032 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.010 cpu_seconds=0.01 peak_rss_kib=17032 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.010 cpu_seconds=0.00 peak_rss_kib=12008 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12008 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12008 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12008 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.140 cpu_seconds=0.14 peak_rss_kib=12008 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.013 cpu_seconds=0.01 peak_rss_kib=12008 dirty_pages=1024
phase=job_capture seconds=0.008 cpu_seconds=0.01 peak_rss_kib=12020 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
```

### Raw Output (ext4, `files-50000`, runs 1 to 4)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.336 cpu_seconds=0.32 peak_rss_kib=3476 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.445 cpu_seconds=0.45 peak_rss_kib=198984 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4 seconds=13.896 cpu_seconds=12.14 peak_rss_kib=172788 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.229 cpu_seconds=0.04 peak_rss_kib=172792 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.238 cpu_seconds=0.23 peak_rss_kib=172792 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.145 cpu_seconds=0.12 peak_rss_kib=172792 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=172792 
phase=job_copy seconds=0.101 cpu_seconds=0.10 peak_rss_kib=172792 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.103 cpu_seconds=0.11 peak_rss_kib=172792 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.949 cpu_seconds=0.94 peak_rss_kib=172792 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.047 cpu_seconds=0.03 peak_rss_kib=172792 dirty_pages=1024
phase=job_capture seconds=0.027 cpu_seconds=0.03 peak_rss_kib=172792 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.329 cpu_seconds=0.32 peak_rss_kib=3452 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.442 cpu_seconds=0.44 peak_rss_kib=200604 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4 seconds=12.665 cpu_seconds=12.17 peak_rss_kib=173840 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.041 cpu_seconds=0.04 peak_rss_kib=173840 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.240 cpu_seconds=0.24 peak_rss_kib=173840 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.136 cpu_seconds=0.11 peak_rss_kib=173840 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173840 
phase=job_copy seconds=0.105 cpu_seconds=0.11 peak_rss_kib=173840 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.102 cpu_seconds=0.10 peak_rss_kib=173840 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.955 cpu_seconds=0.94 peak_rss_kib=173840 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.048 cpu_seconds=0.03 peak_rss_kib=173840 dirty_pages=1024
phase=job_capture seconds=0.027 cpu_seconds=0.03 peak_rss_kib=173840 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.334 cpu_seconds=0.32 peak_rss_kib=3384 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.448 cpu_seconds=0.44 peak_rss_kib=198196 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4 seconds=12.305 cpu_seconds=12.10 peak_rss_kib=172740 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.037 cpu_seconds=0.03 peak_rss_kib=172744 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.237 cpu_seconds=0.23 peak_rss_kib=172744 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.145 cpu_seconds=0.12 peak_rss_kib=172744 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=172744 
phase=job_copy seconds=0.110 cpu_seconds=0.10 peak_rss_kib=172744 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.104 cpu_seconds=0.10 peak_rss_kib=172744 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.948 cpu_seconds=0.95 peak_rss_kib=172744 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.048 cpu_seconds=0.03 peak_rss_kib=172744 dirty_pages=1024
phase=job_capture seconds=0.027 cpu_seconds=0.03 peak_rss_kib=172744 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.331 cpu_seconds=0.32 peak_rss_kib=3512 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.445 cpu_seconds=0.45 peak_rss_kib=199500 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4 seconds=12.256 cpu_seconds=12.09 peak_rss_kib=172864 stage_seconds=0.909 mke2fs_seconds=3.297 debugfs_seconds=7.593 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.043 cpu_seconds=0.04 peak_rss_kib=172868 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.248 cpu_seconds=0.24 peak_rss_kib=172868 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.148 cpu_seconds=0.12 peak_rss_kib=172868 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=172868 
phase=job_copy seconds=0.104 cpu_seconds=0.10 peak_rss_kib=172868 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.105 cpu_seconds=0.11 peak_rss_kib=172868 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.959 cpu_seconds=0.96 peak_rss_kib=172868 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.048 cpu_seconds=0.03 peak_rss_kib=172868 dirty_pages=1024
phase=job_capture seconds=0.027 cpu_seconds=0.02 peak_rss_kib=172868 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ext4, `payload`, runs 1 to 3)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.955 cpu_seconds=16.44 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=42.114 cpu_seconds=22.45 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4 seconds=83.253 cpu_seconds=38.94 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6333952000 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.643 cpu_seconds=4.67 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=5.185 cpu_seconds=5.10 data_bytes_read=6090330112 hole_bytes_skipped=5251067904 zero_bytes_skipped=241664 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=32.054 cpu_seconds=3.36 allocated_bytes=6090096640
phase=base_cached seconds=0.000 cpu_seconds=0.00 
phase=job_copy seconds=13.917 cpu_seconds=2.40 job=0 reflinked=false allocated_bytes=6090092544
phase=job_copy seconds=8.074 cpu_seconds=2.15 job=1 reflinked=false allocated_bytes=6090092544
phase=same_bytes seconds=47.483 cpu_seconds=24.22 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.047 cpu_seconds=0.03 dirty_pages=1024
phase=job_capture seconds=0.079 cpu_seconds=0.07 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
peak_rss_of_this_process=4108316 kB (the tools are separate processes)
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.634 cpu_seconds=16.45 peak_rss_kib=3152 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=32.650 cpu_seconds=22.88 peak_rss_kib=4108296 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4 seconds=70.289 cpu_seconds=37.94 peak_rss_kib=1983600 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6333976576 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.523 cpu_seconds=4.49 peak_rss_kib=1983600 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.752 cpu_seconds=4.69 peak_rss_kib=1986604 data_bytes_read=6090330112 hole_bytes_skipped=5251067904 zero_bytes_skipped=241664 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=8.151 cpu_seconds=2.38 peak_rss_kib=1986604 allocated_bytes=6090104832
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1986604 
phase=job_copy seconds=2.144 cpu_seconds=2.12 peak_rss_kib=1986544 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.119 cpu_seconds=2.05 peak_rss_kib=1986544 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=65.925 cpu_seconds=24.10 peak_rss_kib=1986540 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.113 cpu_seconds=0.08 peak_rss_kib=1986540 dirty_pages=1024
phase=job_capture seconds=0.078 cpu_seconds=0.07 peak_rss_kib=1986604 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=17.772 cpu_seconds=16.63 peak_rss_kib=3308 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=22.726 cpu_seconds=21.77 peak_rss_kib=4109888 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4 seconds=72.684 cpu_seconds=38.41 peak_rss_kib=1983868 stage_seconds=30.436 mke2fs_seconds=41.780 debugfs_seconds=0.131 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6333952000 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=8.901 cpu_seconds=4.83 peak_rss_kib=1983980 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=15.846 cpu_seconds=4.94 peak_rss_kib=1987824 data_bytes_read=6090850304 hole_bytes_skipped=5250547712 zero_bytes_skipped=761856 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=6.947 cpu_seconds=2.42 peak_rss_kib=1987824 allocated_bytes=6090104832
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987824 
phase=job_copy seconds=2.068 cpu_seconds=2.04 peak_rss_kib=1987824 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.115 cpu_seconds=2.04 peak_rss_kib=1987824 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=77.759 cpu_seconds=24.52 peak_rss_kib=1987824 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.050 cpu_seconds=0.03 peak_rss_kib=1987824 dirty_pages=1024
phase=job_capture seconds=0.082 cpu_seconds=0.08 peak_rss_kib=1988816 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (ext4, `files-2000000`, runs 1 to 3)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.533 cpu_seconds=13.41 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=33.012 cpu_seconds=22.12 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4 seconds=2056.487 cpu_seconds=588.60 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=12099022848 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=3.055 cpu_seconds=1.35 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=45.870 cpu_seconds=10.36 data_bytes_read=11980038144 hole_bytes_skipped=5132722176 zero_bytes_skipped=159744 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=29.821 cpu_seconds=5.06 allocated_bytes=11979890688
phase=base_cached seconds=0.000 cpu_seconds=0.00 
phase=job_copy seconds=15.337 cpu_seconds=4.36 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=5.632 cpu_seconds=3.93 job=1 reflinked=false allocated_bytes=11979882496
phase=same_bytes seconds=109.648 cpu_seconds=36.54 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.097 cpu_seconds=0.02 dirty_pages=1024
phase=job_capture seconds=0.205 cpu_seconds=0.16 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
peak_rss_of_this_process=8064976 kB (the tools are separate processes)
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.647 cpu_seconds=13.47 peak_rss_kib=4744 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=27.207 cpu_seconds=22.90 peak_rss_kib=8054152 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4 seconds=2051.142 cpu_seconds=569.46 peak_rss_kib=6782072 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=12099014656 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=2.341 cpu_seconds=1.33 peak_rss_kib=6782076 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=44.787 cpu_seconds=10.44 peak_rss_kib=6782324 data_bytes_read=12031811584 hole_bytes_skipped=5080948736 zero_bytes_skipped=51933184 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=28.755 cpu_seconds=5.03 peak_rss_kib=6782324 allocated_bytes=11979943936
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782324 
phase=job_copy seconds=3.862 cpu_seconds=3.83 peak_rss_kib=6782324 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.884 cpu_seconds=3.85 peak_rss_kib=6782324 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=148.125 cpu_seconds=38.74 peak_rss_kib=6782284 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.097 cpu_seconds=0.02 peak_rss_kib=6782292 dirty_pages=1024
phase=job_capture seconds=0.151 cpu_seconds=0.15 peak_rss_kib=6782292 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=14.052 cpu_seconds=13.66 peak_rss_kib=4640 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=34.097 cpu_seconds=22.36 peak_rss_kib=8052968 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4 seconds=2092.098 cpu_seconds=575.48 peak_rss_kib=6781936 stage_seconds=50.218 mke2fs_seconds=1666.816 debugfs_seconds=343.167 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=12099022848 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.307 cpu_seconds=1.28 peak_rss_kib=6781968 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=40.958 cpu_seconds=10.39 peak_rss_kib=6782296 data_bytes_read=11980038144 hole_bytes_skipped=5132722176 zero_bytes_skipped=159744 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=65.892 cpu_seconds=6.35 peak_rss_kib=6782296 allocated_bytes=11979927552
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782296 
phase=job_copy seconds=15.628 cpu_seconds=4.50 peak_rss_kib=6782296 job=0 reflinked=false allocated_bytes=11979890688
phase=job_copy seconds=9.079 cpu_seconds=3.93 peak_rss_kib=6782296 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=127.132 cpu_seconds=37.72 peak_rss_kib=6782296 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.169 cpu_seconds=0.04 peak_rss_kib=6782296 dirty_pages=1024
phase=job_capture seconds=0.185 cpu_seconds=0.14 peak_rss_kib=6782296 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

### Raw Output (Memory file system, one run a corpus)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3160 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=9248 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4 seconds=0.102 cpu_seconds=0.09 peak_rss_kib=9296 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.010 cpu_seconds=0.00 peak_rss_kib=9296 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.009 cpu_seconds=0.00 peak_rss_kib=18512 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.01 peak_rss_kib=13304 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=13304 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=13304 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=13304 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.115 cpu_seconds=0.12 peak_rss_kib=13304 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=13304 dirty_pages=1024
phase=job_capture seconds=0.006 cpu_seconds=0.00 peak_rss_kib=13304 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.337 cpu_seconds=0.33 peak_rss_kib=3456 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.454 cpu_seconds=0.45 peak_rss_kib=200560 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4 seconds=11.394 cpu_seconds=11.37 peak_rss_kib=173748 stage_seconds=0.489 mke2fs_seconds=3.120 debugfs_seconds=7.566 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.04 peak_rss_kib=173748 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.227 cpu_seconds=0.23 peak_rss_kib=173748 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.108 cpu_seconds=0.11 peak_rss_kib=173748 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173748 
phase=job_copy seconds=0.104 cpu_seconds=0.10 peak_rss_kib=173748 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.105 cpu_seconds=0.11 peak_rss_kib=173748 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.878 cpu_seconds=0.87 peak_rss_kib=173748 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173748 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173748 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.597 cpu_seconds=16.59 peak_rss_kib=3248 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.558 cpu_seconds=21.55 peak_rss_kib=4110224 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4 seconds=34.291 cpu_seconds=34.29 peak_rss_kib=1983792 stage_seconds=2.653 mke2fs_seconds=31.166 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.449 cpu_seconds=4.42 peak_rss_kib=1983904 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.444 cpu_seconds=4.44 peak_rss_kib=1987748 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.003 cpu_seconds=2.00 peak_rss_kib=1987748 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987748 
phase=job_copy seconds=1.886 cpu_seconds=1.88 peak_rss_kib=1987748 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.880 cpu_seconds=1.88 peak_rss_kib=1987748 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.524 cpu_seconds=20.53 peak_rss_kib=1987748 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.003 cpu_seconds=0.00 peak_rss_kib=1987748 dirty_pages=1024
phase=job_capture seconds=0.054 cpu_seconds=0.06 peak_rss_kib=1988740 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.579 cpu_seconds=13.57 peak_rss_kib=4648 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=21.335 cpu_seconds=21.33 peak_rss_kib=8068716 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4 seconds=481.410 cpu_seconds=481.45 peak_rss_kib=6782428 stage_seconds=19.701 mke2fs_seconds=134.757 debugfs_seconds=318.313 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.295 cpu_seconds=1.30 peak_rss_kib=6782432 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=8.584 cpu_seconds=8.57 peak_rss_kib=6782432 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=3.861 cpu_seconds=3.85 peak_rss_kib=6782432 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782432 
phase=job_copy seconds=3.601 cpu_seconds=3.60 peak_rss_kib=6782432 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.561 cpu_seconds=3.56 peak_rss_kib=6782432 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=31.704 cpu_seconds=31.67 peak_rss_kib=6781652 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6781900 dirty_pages=1024
phase=job_capture seconds=0.078 cpu_seconds=0.07 peak_rss_kib=6782168 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

## Root Disk by This Crate's Own ext4 Writer against the Tools, in One Run (`root_disk_control`, #1971)

Slice 3 of the root-disk comparison (#1971): `build_root_disk` with `RootDiskOptions.writer = Native` lays the ext4 file system out itself, in one pass over the image's data, with no staged tree and no external tool. The benchmark of the control row builds the same image both ways in one invocation, the native writer first, and checks each disk the same way (`e2fsck -fn`, and the first, middle and last file read back with `debugfs` and compared with the manifest). The rest of the row runs on the tool-built disk as before and is not repeated here.

The two disks hold the same tree and are not the same bytes: the native writer has no `resize_inode`, places metadata and data in its own order and fills directory hash-tree leaves. `root_disk_key` carries the choice of writer.

### Command

```sh
cargo bench -q -p rvisor-image --bench root_disk_control -- <corpus> --work <dir> --jobs 2
```

### Environment

- **Commit:** `00dd6f99` (`storage/native-ext4`), each of the 17 runs; the two under "After the review" are at `73db232b`.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Tools:** e2fsprogs 1.47.0 (`mke2fs`, `debugfs`, `e2fsck`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws x86_64`)
- **Storage of the work directory, kept apart as #2097 asks:** a memory file system (`tmpfs`, `--work` under `/dev/shm`) for the "memory fs" runs, where the work directory is in memory; ext4 on a network block volume for the "volume" runs. Each phase line prints the bytes read from and written to a block device during the phase by the benchmark's process and by the children it waited for (`/proc/self/io`; Linux adds a reaped child's counters to its parent's), so the tools' own reads are in the tools' rows. In the 17 runs those rows show up to 131 kB read from a device on the memory file system (168 kB in the run added after the review), which cannot be the work directory's. The image's data is read from the local store the same invocation's ingest had just written.
- **Order and load:** one script, back to back: three rounds of `files-1000`, `files-50000` and `payload` on the memory file system, two runs of `files-2000000` there, then the volume runs. The host was shared; the 1-minute load average at the start of each run was between 3.3 and 9.8. From the first memory file system run of `files-2000000` on, the author's own builds, tests and one more benchmark ran on the host at low priority.

### Summary (seconds unless a unit is given, every run)

**`files-1000`**

| | memory fs run 1 | memory fs run 2 | memory fs run 3 | volume run 1 | volume run 2 |
|---|---|---|---|---|---|
| native writer, wall | 0.004 | 0.004 | 0.004 | 0.004 | 0.004 |
| native writer, CPU | 0.00 | 0.00 | 0.00 | 0.00 | 0.00 |
| native writer, bytes the process read from a device | 0 | 0 | 0 | 0 | 0 |
| tools, wall | 0.100 | 0.100 | 0.100 | 0.163 | 0.163 |
| tools, CPU of this process and the tools | 0.08 | 0.09 | 0.09 | 0.11 | 0.09 |
| of which staging | 0.010 | 0.010 | 0.010 | 0.017 | 0.017 |
| of which `mke2fs -d` | 0.031 | 0.031 | 0.031 | 0.056 | 0.056 |
| of which `debugfs` | 0.056 | 0.056 | 0.056 | 0.081 | 0.081 |
| tools, bytes the process read from a device | 118,784 | 0 | 0 | 12,288 | 0 |
| `e2fsck` and three files, native writer's disk | 0.013 | 0.008 | 0.008 | 0.019 | 0.020 |
| `e2fsck` and three files, tool-built disk | 0.007 | 0.008 | 0.008 | 0.015 | 0.015 |

Disk 67,108,864 bytes, 1,055 inodes. Allocated bytes of the native writer's disk: 6,324,224 on the memory file system, 6,324,224 on the volume; of the tool-built disk: 6,356,992 on the memory file system, 11,390,976 on the volume. Tool-built disk `627b4be3…` in every run.

**`files-50000`**

| | memory fs run 1 | memory fs run 2 | memory fs run 3 | volume run 1 | volume run 2 |
|---|---|---|---|---|---|
| native writer, wall | 0.156 | 0.158 | 0.154 | 0.146 | 0.141 |
| native writer, CPU | 0.15 | 0.16 | 0.15 | 0.15 | 0.14 |
| native writer, bytes the process read from a device | 0 | 0 | 0 | 0 | 0 |
| tools, wall | 11.353 | 11.380 | 11.293 | 12.456 | 12.294 |
| tools, CPU of this process and the tools | 11.34 | 11.37 | 11.25 | 12.19 | 12.12 |
| of which staging | 0.495 | 0.489 | 0.488 | 0.906 | 0.897 |
| of which `mke2fs -d` | 3.096 | 3.122 | 3.121 | 3.371 | 3.295 |
| of which `debugfs` | 7.540 | 7.543 | 7.467 | 7.640 | 7.640 |
| tools, bytes the process read from a device | 0 | 0 | 0 | 90,112 | 0 |
| `e2fsck` and three files, native writer's disk | 0.038 | 0.039 | 0.039 | 0.070 | 0.072 |
| `e2fsck` and three files, tool-built disk | 0.039 | 0.040 | 0.038 | 0.041 | 0.048 |

Disk 469,762,048 bytes, 50,674 inodes. Allocated bytes of the native writer's disk: 298,602,496 on the memory file system, 298,602,496 on the volume; of the tool-built disk: 298,831,872 on the memory file system, 316,985,344 on the volume. Tool-built disk `0383047a…` in every run.

**`payload`**

| | memory fs run 1 | memory fs run 2 | memory fs run 3 | volume run 1 |
|---|---|---|---|---|
| native writer, wall | 2.779 | 2.628 | 2.672 | 3.275 |
| native writer, CPU | 2.77 | 2.62 | 2.67 | 2.45 |
| native writer, bytes the process read from a device | 0 | 0 | 0 | 262,144,000 |
| tools, wall | 34.381 | 34.367 | 34.328 | 71.998 |
| tools, CPU of this process and the tools | 34.37 | 34.33 | 34.29 | 38.51 |
| of which staging | 2.753 | 2.668 | 2.676 | 29.981 |
| of which `mke2fs -d` | 31.187 | 31.240 | 31.186 | 41.474 |
| of which `debugfs` | 0.107 | 0.107 | 0.106 | 0.131 |
| tools, bytes the process read from a device | 0 | 16,384 | 0 | 10,097,090,560 |
| `e2fsck` and three files, native writer's disk | 2.511 | 2.492 | 2.511 | 7.116 |
| `e2fsck` and three files, tool-built disk | 2.502 | 2.472 | 2.442 | 8.631 |

Disk 11,341,398,016 bytes, 2,070 inodes. Allocated bytes of the native writer's disk: 6,086,373,376 on the memory file system, 6,086,377,472 on the volume; of the tool-built disk: 6,090,088,448 on the memory file system, 6,333,972,480 on the volume. Tool-built disk `a47e0cd2…` in every run.

**`files-2000000`**

| | memory fs run 1 | memory fs run 2 | volume run 1 |
|---|---|---|---|
| native writer, wall | 6.146 | 5.961 | 6.709 |
| native writer, CPU | 6.13 | 5.96 | 5.69 |
| native writer, bytes the process read from a device | 0 | 0 | 219,557,888 |
| tools, wall | 479.940 | 485.612 | 2071.936 |
| tools, CPU of this process and the tools | 480.27 | 485.56 | 573.94 |
| of which staging | 20.058 | 19.553 | 51.795 |
| of which `mke2fs -d` | 134.939 | 134.900 | 1642.281 |
| of which `debugfs` | 316.060 | 322.595 | 343.677 |
| tools, bytes the process read from a device | 131,072 | 0 | 18,495,971,328 |
| `e2fsck` and three files, native writer's disk | 1.265 | 1.260 | 10.269 |
| `e2fsck` and three files, tool-built disk | 1.297 | 1.300 | 1.316 |

Disk 17,112,760,320 bytes, 2,025,337 inodes. Allocated bytes of the native writer's disk: 11,976,069,120 on the memory file system, 11,976,073,216 on the volume; of the tool-built disk: 11,979,878,400 on the memory file system, 12,099,031,040 on the volume. Tool-built disk `7982564f…` in every run.

In each of the 17 runs both disks passed `e2fsck -fn` and the three files read back matched the manifest. The tool-built disk has the digest it had in the control row's record above, in each of them.

The process's peak memory during the native writer's phase is not in the table: the process still holds what ingest left it (#2078), 6.95 GB (6.78 million KiB) for `files-2000000`, and the writer's own tables (the inode table in memory, 256 bytes an inode, and the plan) fit under that, so the phase's peak says nothing about the writer. The raw lines have it.

### Reading

- **At 2,000,000 files the native writer is 78 to 81 times faster than the tools** on the memory file system (5.96 and 6.15 s against 479.9 and 485.6 s), **and 72 to 73 times at 50,000** (0.154 to 0.158 s against 11.29 to 11.38 s). The tools' time is per inode (the `debugfs` pass, and `mke2fs -d` over a staged tree); the writer takes 2.9 to 3.1 µs an inode with its data at both sizes.
- **For `payload`, where the bytes dominate, it is 12 to 13 times faster:** 2.63 to 2.78 s against 34.33 to 34.38 s for 7.96 GB of file content, of which 6.09 GB is allocated on the disk because zero blocks are left out: 2.9 to 3.0 GB/s of content against 0.23 GB/s. The writer reads each file's data from the store once and writes it once.
- **Runs agree.** On the memory file system the native writer's highest wall time is above its lowest by 2.6% for `files-50000`, 3.1% for `files-2000000` and 5.8% for `payload`; the tools' by at most 1.2%. The gap is one to two orders of magnitude, so the host's load does not decide the comparison.
- **On the network volume the native writer took 6.7 s for `files-2000000` where the tools took 2,072 s,** and 3.3 s against 72.0 s for `payload`. Each is one run on a shared host. Of the tools' 2,072 s, 1,642 s is the whole `mke2fs -d` step, and 18.5 GB was read from the device during the tools' phase by the process and the tools together: going by the control row's record, staged files coming back from the volume; the counter itself does not say what was read. For `payload` 30.0 s of the tools' 72.0 s is staging. The native writer stages nothing. Its own input did not all come from the page cache either: 220 MB was read from the device in its phase for `files-2000000` and 262 MB for `payload` (by the same inference, store blobs the same invocation's ingest had written seconds before), and nothing in its phase on the memory file system. The residency of the store's blobs was not sampled before the phase; the device counter is what there is.
- **On the memory file system the two disks allocate the same to within 0.52%:** the native writer's is smaller by 0.03% for `files-2000000`, 0.06% for `payload`, 0.08% for `files-50000` and 0.52% for `files-1000`. On the volume's ext4 the native disk allocates within 4,096 bytes of what it does on the memory file system and the tool-built one more, by 1% for `files-2000000` up to 80% for `files-1000` (11.4 MB against 6.3 MB); why the tools' writes take more there was not looked into.
- **Checking the native disk costs what checking the tool-built one does** on the memory file system (`e2fsck -fn` and three files: 1.26 s against 1.30 s for `files-2000000`).
- **What this decides:** nothing is switched here. `RootDiskOptions::new` still selects the tools, and both writers stay behind one option with one test suite run against each. The writer removes the build-time cost the control row named first. Making it the default is a product decision for after the guest rows of #1971 run on its disks; a boot of its disk as a guest's only root is reported on #1971 and is not part of this record.
- **Not measured:** anything in a guest; arm64; a local disk; an image with many extended attributes or ACLs; the writer's own peak memory in a process that did not ingest first; the volume runs of `payload` and `files-2000000` were made once.

### After the review: one run of two corpora at `73db232b`

A review of the writer changed it after the runs above: a disk of 2 GiB or more now gets the journal `mke2fs` 1.47.0 gives it (64 MiB for the `payload` and `files-2000000` disks, where the runs above reserved 128 MiB; apart from its first block the journal is a hole in the disk's file either way), attributes that do not all fit the inode are split differently, and some images are refused. The numbers above are those of `00dd6f99` and were not made again. One run each of `files-50000` and `payload` at `73db232b`, same command, same host, memory file system, 1-minute load 13.0 and 12.9 at the start:

| | `files-50000` | `payload` |
|---|---|---|
| native writer, wall | 0.148 | 2.586 |
| tools, wall | 11.238 | 34.565 |
| native writer's disk, allocated bytes | 298,602,496 | 6,086,373,376 |

Both disks passed `e2fsck -fn` in both runs, the allocated bytes are those of the runs above, and the tool-built disks have the digests above (`0383047a…`, `a47e0cd2…`). `files-2000000` and the volume were not run again.

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.345 cpu_seconds=0.34 peak_rss_kib=3656 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.441 cpu_seconds=0.44 peak_rss_kib=201068 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.148 cpu_seconds=0.15 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.043 cpu_seconds=0.03 peak_rss_kib=173816 device_read_bytes=147456 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.238 cpu_seconds=11.23 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.484 mke2fs_seconds=3.094 debugfs_seconds=7.437 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.038 cpu_seconds=0.04 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.234 cpu_seconds=0.24 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.112 cpu_seconds=0.11 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.106 cpu_seconds=0.10 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.106 cpu_seconds=0.11 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.888 cpu_seconds=0.89 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.01 peak_rss_kib=173816 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.454 cpu_seconds=16.44 peak_rss_kib=3392 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.365 cpu_seconds=21.37 peak_rss_kib=4108320 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.586 cpu_seconds=2.58 peak_rss_kib=1984920 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.527 cpu_seconds=4.48 peak_rss_kib=1985048 device_read_bytes=966656 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.565 cpu_seconds=34.59 peak_rss_kib=1985196 device_read_bytes=167936 device_write_bytes=0 stage_seconds=2.652 mke2fs_seconds=31.461 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.561 cpu_seconds=4.54 peak_rss_kib=1985200 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.741 cpu_seconds=4.73 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.016 cpu_seconds=2.02 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.920 cpu_seconds=1.92 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.908 cpu_seconds=1.91 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.860 cpu_seconds=20.85 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.01 peak_rss_kib=1987936 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.053 cpu_seconds=0.05 peak_rss_kib=1988920 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (`files-1000`, memory fs run 1)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3332 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.009 cpu_seconds=0.01 peak_rss_kib=10840 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11920 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.013 cpu_seconds=0.00 peak_rss_kib=12048 device_read_bytes=192512 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.08 peak_rss_kib=12196 device_read_bytes=118784 device_write_bytes=0 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.007 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.007 cpu_seconds=0.00 peak_rss_kib=17232 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.114 cpu_seconds=0.12 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.00 peak_rss_kib=12204 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
```

### Raw Output (`files-1000`, memory fs run 2)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3428 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10840 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11920 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.008 cpu_seconds=0.00 peak_rss_kib=12048 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.09 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.008 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.008 cpu_seconds=0.00 peak_rss_kib=17232 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.114 cpu_seconds=0.12 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.006 cpu_seconds=0.00 peak_rss_kib=12204 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
```

### Raw Output (`files-1000`, memory fs run 3)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3364 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10840 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11920 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.008 cpu_seconds=0.00 peak_rss_kib=12048 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.09 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.008 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.007 cpu_seconds=0.00 peak_rss_kib=17092 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.114 cpu_seconds=0.12 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.006 cpu_seconds=0.00 peak_rss_kib=12204 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
```

### Raw Output (`files-1000`, volume run 1)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3320 device_read_bytes=0 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10776 device_read_bytes=0 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11860 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.019 cpu_seconds=0.00 peak_rss_kib=11988 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.163 cpu_seconds=0.11 peak_rss_kib=12136 device_read_bytes=12288 device_write_bytes=12730368 stage_seconds=0.017 mke2fs_seconds=0.056 debugfs_seconds=0.081 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.015 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.009 cpu_seconds=0.01 peak_rss_kib=17032 device_read_bytes=131072 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.010 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.139 cpu_seconds=0.15 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.014 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=4096 device_write_bytes=40050688 dirty_pages=1024
phase=job_capture seconds=0.008 cpu_seconds=0.01 peak_rss_kib=12144 device_read_bytes=126976 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
```

### Raw Output (`files-1000`, volume run 2)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3348 device_read_bytes=0 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10880 device_read_bytes=0 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11900 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.020 cpu_seconds=0.00 peak_rss_kib=12028 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.163 cpu_seconds=0.09 peak_rss_kib=12176 device_read_bytes=0 device_write_bytes=12730368 stage_seconds=0.017 mke2fs_seconds=0.056 debugfs_seconds=0.081 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.015 cpu_seconds=0.01 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.008 cpu_seconds=0.01 peak_rss_kib=17276 device_read_bytes=0 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.010 cpu_seconds=0.00 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.141 cpu_seconds=0.14 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.015 cpu_seconds=0.02 peak_rss_kib=12180 device_read_bytes=0 device_write_bytes=40050688 dirty_pages=1024
phase=job_capture seconds=0.007 cpu_seconds=0.00 peak_rss_kib=12184 device_read_bytes=0 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
```

### Raw Output (`files-50000`, memory fs run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.338 cpu_seconds=0.32 peak_rss_kib=3600 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.464 cpu_seconds=0.46 peak_rss_kib=201056 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.156 cpu_seconds=0.15 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.038 cpu_seconds=0.03 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.353 cpu_seconds=11.34 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.495 mke2fs_seconds=3.096 debugfs_seconds=7.540 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.243 cpu_seconds=0.24 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.118 cpu_seconds=0.12 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.110 cpu_seconds=0.11 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.107 cpu_seconds=0.11 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.900 cpu_seconds=0.90 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.022 cpu_seconds=0.03 peak_rss_kib=173804 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (`files-50000`, memory fs run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.340 cpu_seconds=0.33 peak_rss_kib=3584 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.456 cpu_seconds=0.46 peak_rss_kib=200448 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.158 cpu_seconds=0.16 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.380 cpu_seconds=11.37 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.489 mke2fs_seconds=3.122 debugfs_seconds=7.543 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.040 cpu_seconds=0.04 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.289 cpu_seconds=0.28 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.113 cpu_seconds=0.12 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.107 cpu_seconds=0.11 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.108 cpu_seconds=0.11 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.929 cpu_seconds=0.93 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.022 cpu_seconds=0.02 peak_rss_kib=173196 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (`files-50000`, memory fs run 3)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.336 cpu_seconds=0.32 peak_rss_kib=3612 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.450 cpu_seconds=0.46 peak_rss_kib=202048 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.154 cpu_seconds=0.15 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.293 cpu_seconds=11.25 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.488 mke2fs_seconds=3.121 debugfs_seconds=7.467 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.038 cpu_seconds=0.04 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.234 cpu_seconds=0.23 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.110 cpu_seconds=0.11 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.106 cpu_seconds=0.11 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.894 cpu_seconds=0.90 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.017 cpu_seconds=0.02 peak_rss_kib=173688 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (`files-50000`, volume run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.332 cpu_seconds=0.32 peak_rss_kib=3492 device_read_bytes=0 device_write_bytes=188579840 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.445 cpu_seconds=0.45 peak_rss_kib=202168 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.146 cpu_seconds=0.15 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.070 cpu_seconds=0.04 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=12.456 cpu_seconds=12.19 peak_rss_kib=173808 device_read_bytes=90112 device_write_bytes=609505280 stage_seconds=0.906 mke2fs_seconds=3.371 debugfs_seconds=7.640 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.041 cpu_seconds=0.02 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.259 cpu_seconds=0.24 peak_rss_kib=173808 device_read_bytes=782336 device_write_bytes=301232128 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.133 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=8192 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.106 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.098 cpu_seconds=0.09 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.948 cpu_seconds=0.96 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.045 cpu_seconds=0.02 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=73506816 dirty_pages=1024
phase=job_capture seconds=0.029 cpu_seconds=0.02 peak_rss_kib=173808 device_read_bytes=188416 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (`files-50000`, volume run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.354 cpu_seconds=0.34 peak_rss_kib=3596 device_read_bytes=0 device_write_bytes=188579840 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.441 cpu_seconds=0.44 peak_rss_kib=202160 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.141 cpu_seconds=0.14 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.072 cpu_seconds=0.03 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=12.294 cpu_seconds=12.12 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=607010816 stage_seconds=0.897 mke2fs_seconds=3.295 debugfs_seconds=7.640 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.048 cpu_seconds=0.05 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.244 cpu_seconds=0.24 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=301232128 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.140 cpu_seconds=0.12 peak_rss_kib=173800 device_read_bytes=4096 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.104 cpu_seconds=0.10 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.104 cpu_seconds=0.10 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.947 cpu_seconds=0.95 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.054 cpu_seconds=0.02 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=73506816 dirty_pages=1024
phase=job_capture seconds=0.027 cpu_seconds=0.03 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (`payload`, memory fs run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.248 cpu_seconds=16.24 peak_rss_kib=3428 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.992 cpu_seconds=21.98 peak_rss_kib=4111852 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.779 cpu_seconds=2.77 peak_rss_kib=1984932 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.511 cpu_seconds=4.43 peak_rss_kib=1985060 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.381 cpu_seconds=34.37 peak_rss_kib=1985208 device_read_bytes=0 device_write_bytes=0 stage_seconds=2.753 mke2fs_seconds=31.187 debugfs_seconds=0.107 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.502 cpu_seconds=4.53 peak_rss_kib=1985208 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.397 cpu_seconds=4.40 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=1.992 cpu_seconds=1.99 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.895 cpu_seconds=1.89 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.869 cpu_seconds=1.87 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.597 cpu_seconds=20.58 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.053 cpu_seconds=0.06 peak_rss_kib=1988928 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (`payload`, memory fs run 2)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.365 cpu_seconds=16.35 peak_rss_kib=3396 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.305 cpu_seconds=21.29 peak_rss_kib=4110536 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.628 cpu_seconds=2.62 peak_rss_kib=1984932 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.492 cpu_seconds=4.47 peak_rss_kib=1985060 device_read_bytes=49152 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.367 cpu_seconds=34.33 peak_rss_kib=1985208 device_read_bytes=16384 device_write_bytes=0 stage_seconds=2.668 mke2fs_seconds=31.240 debugfs_seconds=0.107 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.472 cpu_seconds=4.46 peak_rss_kib=1985208 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.410 cpu_seconds=4.40 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.002 cpu_seconds=2.00 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.886 cpu_seconds=1.88 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.864 cpu_seconds=1.86 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.531 cpu_seconds=20.50 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1987944 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.052 cpu_seconds=0.06 peak_rss_kib=1988928 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (`payload`, memory fs run 3)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.336 cpu_seconds=16.30 peak_rss_kib=3340 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.433 cpu_seconds=21.41 peak_rss_kib=4112932 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.672 cpu_seconds=2.67 peak_rss_kib=1984880 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.511 cpu_seconds=4.49 peak_rss_kib=1985008 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.328 cpu_seconds=34.29 peak_rss_kib=1985156 device_read_bytes=0 device_write_bytes=0 stage_seconds=2.676 mke2fs_seconds=31.186 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.442 cpu_seconds=4.44 peak_rss_kib=1985156 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.453 cpu_seconds=4.45 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.045 cpu_seconds=2.05 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.913 cpu_seconds=1.91 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.896 cpu_seconds=1.90 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.579 cpu_seconds=20.55 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1987884 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.052 cpu_seconds=0.06 peak_rss_kib=1988876 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (`payload`, volume run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=17.493 cpu_seconds=16.28 peak_rss_kib=3344 device_read_bytes=0 device_write_bytes=7964749824 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.732 cpu_seconds=21.59 peak_rss_kib=4108920 device_read_bytes=401408 device_write_bytes=7964012544 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=3.275 cpu_seconds=2.45 peak_rss_kib=1984720 device_read_bytes=262144000 device_write_bytes=6086373376 size_bytes=11341398016 allocated_bytes=6086377472 inodes=2070 xattrs=2
phase=check_native_disk seconds=7.116 cpu_seconds=4.63 peak_rss_kib=1984848 device_read_bytes=970752 device_write_bytes=4194304 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=71.998 cpu_seconds=38.51 peak_rss_kib=1984492 device_read_bytes=10097090560 device_write_bytes=12175962112 stage_seconds=29.981 mke2fs_seconds=41.474 debugfs_seconds=0.131 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6333972480 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=8.631 cpu_seconds=4.85 peak_rss_kib=1984508 device_read_bytes=1615192064 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=11.619 cpu_seconds=4.84 peak_rss_kib=1987544 device_read_bytes=2460745728 device_write_bytes=6138560512 data_bytes_read=6157565952 hole_bytes_skipped=5183832064 zero_bytes_skipped=67477504 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=6.970 cpu_seconds=2.36 peak_rss_kib=1987544 device_read_bytes=249856 device_write_bytes=6090121216 allocated_bytes=6090104832
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987544 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=2.094 cpu_seconds=2.07 peak_rss_kib=1987544 device_read_bytes=0 device_write_bytes=6090088448 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.084 cpu_seconds=2.05 peak_rss_kib=1987544 device_read_bytes=0 device_write_bytes=6090088448 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=68.831 cpu_seconds=24.18 peak_rss_kib=1987544 device_read_bytes=14479720448 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.134 cpu_seconds=0.02 peak_rss_kib=1987544 device_read_bytes=622592 device_write_bytes=219136000 dirty_pages=1024
phase=job_capture seconds=0.077 cpu_seconds=0.08 peak_rss_kib=1988536 device_read_bytes=8192 device_write_bytes=9801728 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (`files-2000000`, memory fs run 1)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.687 cpu_seconds=13.66 peak_rss_kib=4712 device_read_bytes=0 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=21.871 cpu_seconds=21.86 peak_rss_kib=8064972 device_read_bytes=0 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=6.146 cpu_seconds=6.13 peak_rss_kib=6782280 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.265 cpu_seconds=1.26 peak_rss_kib=6782408 device_read_bytes=73728 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=479.940 cpu_seconds=480.27 peak_rss_kib=6782556 device_read_bytes=131072 device_write_bytes=0 stage_seconds=20.058 mke2fs_seconds=134.939 debugfs_seconds=316.060 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.297 cpu_seconds=1.30 peak_rss_kib=6782560 device_read_bytes=376832 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.006 cpu_seconds=9.00 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=3.937 cpu_seconds=3.93 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.713 cpu_seconds=3.72 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.704 cpu_seconds=3.70 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=31.841 cpu_seconds=31.82 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.075 cpu_seconds=0.07 peak_rss_kib=6782560 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

### Raw Output (`files-2000000`, memory fs run 2)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.621 cpu_seconds=13.61 peak_rss_kib=4784 device_read_bytes=0 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=21.719 cpu_seconds=21.71 peak_rss_kib=8067964 device_read_bytes=0 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=5.961 cpu_seconds=5.96 peak_rss_kib=6782340 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.260 cpu_seconds=1.25 peak_rss_kib=6782468 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=485.612 cpu_seconds=485.56 peak_rss_kib=6782616 device_read_bytes=0 device_write_bytes=0 stage_seconds=19.553 mke2fs_seconds=134.900 debugfs_seconds=322.595 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.300 cpu_seconds=1.30 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=8.553 cpu_seconds=8.54 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=3.830 cpu_seconds=3.83 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.619 cpu_seconds=3.61 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.612 cpu_seconds=3.61 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=31.693 cpu_seconds=31.64 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.073 cpu_seconds=0.08 peak_rss_kib=6782620 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

### Raw Output (`files-2000000`, volume run 1)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.628 cpu_seconds=13.51 peak_rss_kib=4744 device_read_bytes=40960 device_write_bytes=7589969920 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=44.165 cpu_seconds=22.31 peak_rss_kib=8062992 device_read_bytes=7530790912 device_write_bytes=6265528320 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=6.709 cpu_seconds=5.69 peak_rss_kib=6782276 device_read_bytes=219557888 device_write_bytes=11976069120 size_bytes=17112760320 allocated_bytes=11976073216 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=10.269 cpu_seconds=1.63 peak_rss_kib=6782404 device_read_bytes=536576 device_write_bytes=20971520 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=2071.936 cpu_seconds=573.94 peak_rss_kib=6782088 device_read_bytes=18495971328 device_write_bytes=24439316480 stage_seconds=51.795 mke2fs_seconds=1642.281 debugfs_seconds=343.677 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=12099031040 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.316 cpu_seconds=1.28 peak_rss_kib=6782104 device_read_bytes=4382720 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=40.662 cpu_seconds=10.11 peak_rss_kib=6782340 device_read_bytes=10517626880 device_write_bytes=12075053056 data_bytes_read=11980038144 hole_bytes_skipped=5132722176 zero_bytes_skipped=159744 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=68.122 cpu_seconds=6.52 peak_rss_kib=6782340 device_read_bytes=11981574144 device_write_bytes=11980312576 allocated_bytes=11980038144
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782340 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=17.677 cpu_seconds=4.29 peak_rss_kib=6782340 device_read_bytes=3415478272 device_write_bytes=11979878400 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=8.019 cpu_seconds=3.92 peak_rss_kib=6782340 device_read_bytes=1045889024 device_write_bytes=11979878400 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=121.885 cpu_seconds=37.34 peak_rss_kib=6782340 device_read_bytes=30316560384 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.038 cpu_seconds=0.02 peak_rss_kib=6782340 device_read_bytes=0 device_write_bytes=268177408 dirty_pages=1024
phase=job_capture seconds=0.121 cpu_seconds=0.11 peak_rss_kib=6782348 device_read_bytes=172032 device_write_bytes=10514432 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

## Root as a Shared EROFS Lower and an Empty ext4 Upper per Job, beside the Control Row (`root_disk_control`, #1971)

Slice 4 of the root-disk comparison (#1971), host side. The other shape of a root: `build_root_lower` writes the image once as a read-only EROFS image that every job of the image shares, and `build_root_upper` writes each job an empty ext4 with `/upper` and `/work` for overlayfs to put over it. The benchmark of the control row runs this shape's phases after the row, in the same invocation, on the same image in the same store:

1. the image as an EROFS lower (`build_root_lower`: this crate's own writer, uncompressed, all metadata first, each regular file one run of blocks);
2. `fsck.erofs` on the lower;
3. the lower as an extent tree in the store (`write_disk_tree`), which is what a worker would fetch it from;
4. the lower's file on a worker with an empty cache (`BaseDiskCache::ensure`);
5. an empty upper for each of two jobs (`build_root_upper`), the same nominal size as the control's disk.

The table sets each beside the control row's phase it stands in for. Before the lower's phases the benchmark removes the ext4 disk and the jobs' copies, which the lower does not use. Nothing here boots a guest.

### Command

```sh
cargo bench -q -p rvisor-image --bench root_disk_control -- <corpus> --work <dir> --jobs 2
```

### Environment

- **Commit:** `11e2088d` (`storage/erofs-lower`), every run. The benchmark and `src/` are unchanged between that commit and the one that adds this section.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Tools:** e2fsprogs 1.47.0 (`mke2fs`, `debugfs`, `e2fsck`), erofs-utils 1.7.1 (`fsck.erofs`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws x86_64`)
- **Storage of the work directory, kept apart as #2097 asks:** a memory file system (`tmpfs`, `--work` under `/dev/shm`) for the "memory fs" runs; ext4 on a network block volume for the "volume" runs. Each phase line prints the bytes the benchmark's process read from and wrote to a block device during the phase.
- **Order and load:** one script, back to back: three rounds of `files-1000`, `files-50000` and `payload` on the memory file system, two runs of `files-2000000` there, then on the volume two rounds of `files-1000` and `files-50000` and one run of `payload`. The second volume run of `payload` is a separate invocation of the same binary 74 seconds after the first ended. The host was shared; the 1-minute load average at the start of each run was between 4.10 and 20.22, highest during the volume runs, when tests of another branch of this crate also ran on the host at low priority.
- **Not run:** `files-2000000` on the volume. That run keeps about 66 GB in its work directory and the shared host's disk had less than that to spare.

### Summary (seconds unless a unit is given, every run)

The rows in bold are this shape's; under each is the control row's phase it replaces, from the same invocation.

**`files-1000`**

| | memory fs run 1 | memory fs run 2 | memory fs run 3 | volume run 1 | volume run 2 |
|---|---|---|---|---|---|
| **image to EROFS lower**, wall | 0.003 | 0.003 | 0.003 | 0.013 | 0.003 |
| image to EROFS lower, CPU | 0.00 | 0.01 | 0.00 | 0.00 | 0.00 |
| image to EROFS lower, bytes the process read from a device | 0 | 0 | 0 | 0 | 0 |
| image to ext4, native writer, wall | 0.004 | 0.004 | 0.004 | 0.004 | 0.004 |
| image to ext4, tools, wall | 0.101 | 0.100 | 0.100 | 0.660 | 0.164 |
| `fsck.erofs` on the lower | 0.003 | 0.002 | 0.002 | 0.002 | 0.002 |
| **lower to extent tree** | 0.006 | 0.007 | 0.006 | 0.006 | 0.006 |
| ext4 disk to extent tree | 0.006 | 0.008 | 0.006 | 0.019 | 0.008 |
| **lower's file, empty worker cache** | 0.002 | 0.002 | 0.002 | 0.032 | 0.011 |
| ext4 base file, empty worker cache | 0.002 | 0.002 | 0.002 | 0.031 | 0.012 |
| **empty upper, job 0** | 0.000 | 0.000 | 0.000 | 0.000 | 0.000 |
| empty upper, job 1 | 0.000 | 0.000 | 0.000 | 0.000 | 0.000 |
| private copy of the ext4 disk, job 0 | 0.002 | 0.002 | 0.002 | 0.002 | 0.002 |
| private copy of the ext4 disk, job 1 | 0.002 | 0.002 | 0.002 | 0.002 | 0.002 |

The lower is 6,291,456 bytes long, 110,592 of them metadata, for 1,055 inodes; allocated: 5,931,008. Stored as an extent tree it is 5,932,752 bytes of blobs; the ext4 disk (67,108,864 bytes nominal) is 6,330,513. An empty upper of 67,108,864 bytes nominal allocates 53,248; a private copy of the ext4 disk allocates 6,328,320.

**`files-50000`**

| | memory fs run 1 | memory fs run 2 | memory fs run 3 | volume run 1 | volume run 2 |
|---|---|---|---|---|---|
| **image to EROFS lower**, wall | 0.133 | 0.141 | 0.140 | 0.143 | 0.143 |
| image to EROFS lower, CPU | 0.14 | 0.13 | 0.15 | 0.14 | 0.15 |
| image to EROFS lower, bytes the process read from a device | 0 | 0 | 0 | 0 | 0 |
| image to ext4, native writer, wall | 0.149 | 0.159 | 0.155 | 0.158 | 0.148 |
| image to ext4, tools, wall | 11.448 | 11.412 | 11.296 | 14.005 | 14.881 |
| `fsck.erofs` on the lower | 0.047 | 0.047 | 0.047 | 0.049 | 0.048 |
| **lower to extent tree** | 0.208 | 0.211 | 0.210 | 0.221 | 0.233 |
| ext4 disk to extent tree | 0.232 | 0.232 | 0.228 | 0.265 | 0.265 |
| **lower's file, empty worker cache** | 0.096 | 0.095 | 0.099 | 0.132 | 0.133 |
| ext4 base file, empty worker cache | 0.110 | 0.113 | 0.118 | 0.174 | 0.148 |
| **empty upper, job 0** | 0.000 | 0.000 | 0.000 | 0.000 | 0.000 |
| empty upper, job 1 | 0.000 | 0.000 | 0.000 | 0.000 | 0.000 |
| private copy of the ext4 disk, job 0 | 0.102 | 0.105 | 0.115 | 0.102 | 0.105 |
| private copy of the ext4 disk, job 1 | 0.103 | 0.103 | 0.114 | 0.105 | 0.109 |

The lower is 289,406,976 bytes long, 4,747,264 of them metadata, for 50,674 inodes; allocated: 288,657,408. Stored as an extent tree it is 288,736,419 bytes of blobs; the ext4 disk (469,762,048 bytes nominal) is 298,916,413. An empty upper of 469,762,048 bytes nominal allocates 94,208; a private copy of the ext4 disk allocates 298,831,872.

**`payload`**

| | memory fs run 1 | memory fs run 2 | memory fs run 3 | volume run 1 | volume run 2 |
|---|---|---|---|---|---|
| **image to EROFS lower**, wall | 2.539 | 2.554 | 2.582 | 29.973 | 28.778 |
| image to EROFS lower, CPU | 2.54 | 2.55 | 2.58 | 3.84 | 3.99 |
| image to EROFS lower, bytes the process read from a device | 0 | 0 | 0 | 7,964,123,136 | 7,960,018,944 |
| image to ext4, native writer, wall | 2.699 | 2.619 | 2.681 | 3.189 | 30.667 |
| image to ext4, tools, wall | 34.381 | 34.377 | 35.058 | 49.492 | 62.895 |
| `fsck.erofs` on the lower | 0.007 | 0.003 | 0.003 | 0.004 | 0.007 |
| **lower to extent tree** | 4.268 | 4.217 | 4.339 | 6.437 | 4.684 |
| ext4 disk to extent tree | 4.545 | 4.433 | 4.603 | 10.945 | 6.371 |
| **lower's file, empty worker cache** | 1.871 | 1.879 | 1.874 | 12.758 | 9.000 |
| ext4 base file, empty worker cache | 2.010 | 2.011 | 2.035 | 9.104 | 7.184 |
| **empty upper, job 0** | 0.001 | 0.001 | 0.001 | 0.002 | 0.016 |
| empty upper, job 1 | 0.001 | 0.001 | 0.001 | 0.003 | 0.001 |
| private copy of the ext4 disk, job 0 | 1.878 | 1.871 | 1.900 | 3.297 | 2.336 |
| private copy of the ext4 disk, job 1 | 1.874 | 1.861 | 1.885 | 2.300 | 2.173 |

The lower is 7,964,983,296 bytes long, 208,896 of them metadata, for 2,070 inodes; allocated: 6,084,833,280 on the memory file system, 6,084,902,912 and 6,084,915,200 on the volume. Stored as an extent tree it is 6,086,755,438 bytes of blobs; the ext4 disk (11,341,398,016 bytes nominal) is 6,091,800,977. An empty upper of 11,341,398,016 bytes nominal allocates 856,064; a private copy of the ext4 disk allocates 6,090,088,448.

**`files-2000000`**

| | memory fs run 1 | memory fs run 2 |
|---|---|---|
| **image to EROFS lower**, wall | 6.239 | 5.816 |
| image to EROFS lower, CPU | 6.24 | 5.81 |
| image to EROFS lower, bytes the process read from a device | 4,096 | 0 |
| image to ext4, native writer, wall | 5.836 | 5.883 |
| image to ext4, tools, wall | 492.333 | 485.006 |
| `fsck.erofs` on the lower | 1.855 | 1.840 |
| **lower to extent tree** | 8.482 | 8.204 |
| ext4 disk to extent tree | 9.448 | 9.408 |
| **lower's file, empty worker cache** | 3.605 | 3.572 |
| ext4 base file, empty worker cache | 4.040 | 4.312 |
| **empty upper, job 0** | 0.001 | 0.001 |
| empty upper, job 1 | 0.001 | 0.001 |
| private copy of the ext4 disk, job 0 | 3.880 | 3.965 |
| private copy of the ext4 disk, job 1 | 3.809 | 3.841 |

The lower is 11,588,861,952 bytes long, 189,530,112 of them metadata, for 2,025,337 inodes; allocated: 11,586,859,008. Stored as an extent tree it is 11,590,025,902 bytes of blobs; the ext4 disk (17,112,760,320 bytes nominal) is 11,983,194,819. An empty upper of 17,112,760,320 bytes nominal allocates 1,220,608; a private copy of the ext4 disk allocates 11,979,878,400.

### Reading

All 17 runs exited 0; `fsck.erofs` reported every lower clean and `e2fsck` both ext4 disks of every run. The benchmark does not check the uppers it writes; a test of the crate checks one.

- **Writing the lower costs what writing the ext4 disk with this crate's writer costs.** On the memory file system: 0.133 to 0.141 s against 0.149 to 0.159 s for `files-50000`, 2.54 to 2.58 s against 2.62 to 2.70 s for `payload`, 5.82 and 6.24 s against 5.84 and 5.88 s for `files-2000000`. The lower was the quicker in each of the six runs of the first two corpora, by 2.5 to 11%; for `files-2000000` the two runs fall on either side, so nothing is decided between the two writers there. Both are far from the tools' 11.3 to 11.4 s, 34.4 to 35.1 s and 485 to 492 s in the same invocations.
- **The lower is the smaller file.** It has no free space, journal or inode tables sized for growth: 289.4 MB long for `files-50000` against a 469.8 MB ext4 disk of which 298.6 MB (native writer) or 298.8 MB (tools) is allocated; 11.59 GB against 17.11 GB of which 11.98 GB is allocated for `files-2000000`, with 189.5 MB of metadata for 2,025,337 inodes (94 bytes an inode, names included). For `payload` the lower's length (7.96 GB) is the content's and its allocation (6.08 GB) is less, because zero blocks of a file stay holes in the lower's file.
- **Storing it and laying it down on a worker follow the bytes.** Lower to extent tree against ext4 disk to extent tree, memory file system: 0.208 to 0.211 s against 0.228 to 0.232 s, 4.22 to 4.34 s against 4.43 to 4.60 s, 8.20 and 8.48 s against 9.41 and 9.45 s. The file on a worker with an empty cache: 0.095 to 0.099 s against 0.110 to 0.118 s, 1.87 to 1.88 s against 2.01 to 2.04 s, 3.57 and 3.61 s against 4.04 and 4.31 s.
- **Per job, the upper does not grow with the image's content.** An empty upper's time prints as 0.000 or 0.001 s on the memory file system, at the three decimals the benchmark prints (up to 0.003 s on the volume, 0.016 s once) and allocates 53 kB to 1.22 MB, which follows the nominal size (67 MB to 17.1 GB). The control row's private copy of the disk took 0.10 to 0.12 s for 299 MB, 1.86 to 1.90 s for 6.09 GB and 3.81 to 3.97 s for 11.98 GB on the memory file system, per job.
- **`fsck.erofs`** took 1.84 and 1.86 s on the lower of `files-2000000`.
- **On the volume the two small corpora read nothing from the device in the lower's phase.** `files-50000` took what it takes on the memory file system (0.143 s, both runs); `files-1000` took 13 ms in the first volume run and 3 ms in the second.
- **On the volume the `payload` runs differ by whether the store was still in the page cache.** Both writers read every data blob of the image from the store. In run 1 the native ext4 phase, which comes straight after ingest, read nothing from the device and took 3.19 s, and the lower's phase, which comes last, read 7.96 GB from it and took 29.97 s. In run 2 both read 7.96 GB from the device: 30.67 s for the ext4 disk and 28.78 s for the lower, each also writing about 6.09 GB. So whether the store's blobs were still in the host's page cache when a phase began differed between the phases of run 1 and between the two runs, and a phase that read them from the device took about ten times as long. The runs do not separate reading from writing or from waiting on the host's other work. Run 1 does not compare the two writers on this path; run 2 has the one pair in which both read from the device, 7% apart. The same applies to the lower's file on a worker with an empty cache (12.76 and 9.00 s against 9.10 and 7.18 s for the ext4 base file): two runs each, the spread is wider than the gap, nothing is decided.

### What was decided

Nothing is switched: no caller uses `build_root_lower` or `build_root_upper` outside this benchmark and the tests. For the comparison of #1971 these runs settle the host side of this layout: building it costs about what the ext4 disk built by this crate's writer costs, it is the smaller thing to store and fetch, and a job's own part is an empty file system of at most 1.22 MB allocated, whose writing prints as 0.000 or 0.001 s on the memory file system, in place of a copy of the disk. What the layout costs in a guest (the mounts, a first read, a first write through overlayfs) is not measured here.

### Not measured

- `files-2000000` on the volume (see "Not run").
- A lower built by a tool to set beside this writer's: `mkfs.erofs --tar` of erofs-utils 1.7.1 refuses the corpus tar, which GNU tar reads. The next section has that row, with erofs-utils 1.9.4.
- Anything in a guest, capture and restore of an upper that a job has written to, arm64, macOS.

### Raw Output (lower, `files-1000`, memory fs run 1)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3364 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10792 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11980 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.014 cpu_seconds=0.00 peak_rss_kib=12108 device_read_bytes=229376 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.101 cpu_seconds=0.08 peak_rss_kib=12256 device_read_bytes=20480 device_write_bytes=0 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.008 cpu_seconds=0.02 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.006 cpu_seconds=0.01 peak_rss_kib=17044 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.114 cpu_seconds=0.10 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.02 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12268 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=check_lower seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12268 device_read_bytes=16384 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.00 peak_rss_kib=18052 device_read_bytes=0 device_write_bytes=0 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.002 cpu_seconds=0.01 peak_rss_kib=18052 device_read_bytes=0 device_write_bytes=0 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18052 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18052 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (lower, `files-1000`, memory fs run 2)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3376 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10868 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.01 peak_rss_kib=11932 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.021 cpu_seconds=0.00 peak_rss_kib=12060 device_read_bytes=770048 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.08 peak_rss_kib=12208 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.007 cpu_seconds=0.01 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.008 cpu_seconds=0.01 peak_rss_kib=15724 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.114 cpu_seconds=0.12 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12212 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.00 peak_rss_kib=12216 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.01 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.007 cpu_seconds=0.01 peak_rss_kib=18004 device_read_bytes=0 device_write_bytes=0 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=18004 device_read_bytes=0 device_write_bytes=0 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18004 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18004 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (lower, `files-1000`, memory fs run 3)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3296 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10836 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.01 peak_rss_kib=11916 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.008 cpu_seconds=0.00 peak_rss_kib=12044 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.09 peak_rss_kib=12192 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.010 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.007 cpu_seconds=0.00 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.006 cpu_seconds=0.01 peak_rss_kib=17088 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.114 cpu_seconds=0.12 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12196 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12204 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12204 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.00 peak_rss_kib=17988 device_read_bytes=0 device_write_bytes=0 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=17988 device_read_bytes=0 device_write_bytes=0 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17988 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17988 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (lower, `files-1000`, volume run 1)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.009 cpu_seconds=0.00 peak_rss_kib=3244 device_read_bytes=0 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.022 cpu_seconds=0.01 peak_rss_kib=10780 device_read_bytes=12288 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=11856 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.050 cpu_seconds=0.00 peak_rss_kib=11984 device_read_bytes=40960 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.660 cpu_seconds=0.11 peak_rss_kib=12132 device_read_bytes=2654208 device_write_bytes=12730368 stage_seconds=0.198 mke2fs_seconds=0.131 debugfs_seconds=0.156 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.013 cpu_seconds=0.02 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.019 cpu_seconds=0.01 peak_rss_kib=17168 device_read_bytes=0 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.031 cpu_seconds=0.01 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.142 cpu_seconds=0.14 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.046 cpu_seconds=0.00 peak_rss_kib=12136 device_read_bytes=4096 device_write_bytes=40312832 dirty_pages=1024
phase=job_capture seconds=0.011 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.013 cpu_seconds=0.00 peak_rss_kib=12144 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12144 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.01 peak_rss_kib=17928 device_read_bytes=0 device_write_bytes=5984256 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.032 cpu_seconds=0.01 peak_rss_kib=17928 device_read_bytes=0 device_write_bytes=5931008 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17928 device_read_bytes=0 device_write_bytes=53248 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17928 device_read_bytes=0 device_write_bytes=53248 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (lower, `files-1000`, volume run 2)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3260 device_read_bytes=0 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10780 device_read_bytes=0 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.01 peak_rss_kib=11860 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.021 cpu_seconds=0.00 peak_rss_kib=11988 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.164 cpu_seconds=0.09 peak_rss_kib=12136 device_read_bytes=0 device_write_bytes=12730368 stage_seconds=0.017 mke2fs_seconds=0.056 debugfs_seconds=0.081 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.016 cpu_seconds=0.02 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.008 cpu_seconds=0.02 peak_rss_kib=17172 device_read_bytes=0 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.012 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=8192 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.140 cpu_seconds=0.14 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.016 cpu_seconds=0.01 peak_rss_kib=12140 device_read_bytes=0 device_write_bytes=40050688 dirty_pages=1024
phase=job_capture seconds=0.007 cpu_seconds=0.01 peak_rss_kib=12144 device_read_bytes=0 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12148 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12148 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.01 peak_rss_kib=17932 device_read_bytes=0 device_write_bytes=5984256 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.011 cpu_seconds=0.00 peak_rss_kib=17932 device_read_bytes=0 device_write_bytes=5931008 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17932 device_read_bytes=0 device_write_bytes=53248 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17932 device_read_bytes=0 device_write_bytes=53248 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (lower, `files-50000`, memory fs run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.352 cpu_seconds=0.34 peak_rss_kib=3564 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.448 cpu_seconds=0.45 peak_rss_kib=200692 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.149 cpu_seconds=0.15 peak_rss_kib=172688 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.448 cpu_seconds=11.41 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.486 mke2fs_seconds=3.121 debugfs_seconds=7.619 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.06 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.232 cpu_seconds=0.22 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.110 cpu_seconds=0.11 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.102 cpu_seconds=0.10 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.103 cpu_seconds=0.10 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.889 cpu_seconds=0.90 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.017 cpu_seconds=0.01 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.133 cpu_seconds=0.14 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=check_lower seconds=0.047 cpu_seconds=0.04 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.208 cpu_seconds=0.21 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.096 cpu_seconds=0.09 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 allocated_bytes=288657408
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (lower, `files-50000`, memory fs run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.355 cpu_seconds=0.35 peak_rss_kib=3620 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.457 cpu_seconds=0.45 peak_rss_kib=201228 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.159 cpu_seconds=0.16 peak_rss_kib=172868 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=172868 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.412 cpu_seconds=11.37 peak_rss_kib=172976 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.500 mke2fs_seconds=3.121 debugfs_seconds=7.568 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.04 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.232 cpu_seconds=0.23 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.113 cpu_seconds=0.11 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.103 cpu_seconds=0.11 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.892 cpu_seconds=0.89 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.141 cpu_seconds=0.13 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=check_lower seconds=0.047 cpu_seconds=0.04 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.211 cpu_seconds=0.22 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.095 cpu_seconds=0.09 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 allocated_bytes=288657408
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=172980 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (lower, `files-50000`, memory fs run 3)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.346 cpu_seconds=0.34 peak_rss_kib=3564 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.453 cpu_seconds=0.44 peak_rss_kib=199584 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.155 cpu_seconds=0.16 peak_rss_kib=172688 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.296 cpu_seconds=11.27 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.489 mke2fs_seconds=3.121 debugfs_seconds=7.468 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.038 cpu_seconds=0.04 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.228 cpu_seconds=0.22 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.118 cpu_seconds=0.12 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.115 cpu_seconds=0.11 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.114 cpu_seconds=0.12 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.900 cpu_seconds=0.91 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.017 cpu_seconds=0.01 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.140 cpu_seconds=0.15 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=check_lower seconds=0.047 cpu_seconds=0.05 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.210 cpu_seconds=0.21 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.099 cpu_seconds=0.10 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 allocated_bytes=288657408
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173868 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (lower, `files-50000`, volume run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.394 cpu_seconds=0.34 peak_rss_kib=3512 device_read_bytes=0 device_write_bytes=188579840 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.470 cpu_seconds=0.44 peak_rss_kib=202104 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.158 cpu_seconds=0.14 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.075 cpu_seconds=0.04 peak_rss_kib=173744 device_read_bytes=36864 device_write_bytes=2097152 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=14.005 cpu_seconds=12.19 peak_rss_kib=173744 device_read_bytes=4005888 device_write_bytes=607010816 stage_seconds=1.387 mke2fs_seconds=3.921 debugfs_seconds=8.014 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.043 cpu_seconds=0.04 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.265 cpu_seconds=0.27 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=301232128 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.174 cpu_seconds=0.12 peak_rss_kib=173744 device_read_bytes=110592 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.102 cpu_seconds=0.10 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.959 cpu_seconds=0.97 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.070 cpu_seconds=0.03 peak_rss_kib=173744 device_read_bytes=69632 device_write_bytes=73588736 dirty_pages=1024
phase=job_capture seconds=0.030 cpu_seconds=0.02 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.143 cpu_seconds=0.14 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=288657408 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=check_lower seconds=0.049 cpu_seconds=0.05 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.221 cpu_seconds=0.22 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=290955264 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.132 cpu_seconds=0.11 peak_rss_kib=173744 device_read_bytes=12288 device_write_bytes=288657408 allocated_bytes=288661504
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=94208 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173744 device_read_bytes=0 device_write_bytes=94208 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (lower, `files-50000`, volume run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.351 cpu_seconds=0.34 peak_rss_kib=3508 device_read_bytes=0 device_write_bytes=188579840 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.452 cpu_seconds=0.44 peak_rss_kib=199484 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.148 cpu_seconds=0.15 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.102 cpu_seconds=0.04 peak_rss_kib=173812 device_read_bytes=45056 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=14.881 cpu_seconds=12.17 peak_rss_kib=173812 device_read_bytes=49152 device_write_bytes=607010816 stage_seconds=0.963 mke2fs_seconds=4.326 debugfs_seconds=8.621 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.042 cpu_seconds=0.04 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.265 cpu_seconds=0.26 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=301232128 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.148 cpu_seconds=0.12 peak_rss_kib=173812 device_read_bytes=36864 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.109 cpu_seconds=0.11 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.966 cpu_seconds=0.97 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.064 cpu_seconds=0.04 peak_rss_kib=173812 device_read_bytes=73728 device_write_bytes=73506816 dirty_pages=1024
phase=job_capture seconds=0.028 cpu_seconds=0.02 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.143 cpu_seconds=0.15 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=288657408 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=check_lower seconds=0.048 cpu_seconds=0.04 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.233 cpu_seconds=0.23 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=290955264 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.133 cpu_seconds=0.11 peak_rss_kib=173812 device_read_bytes=4096 device_write_bytes=288657408 allocated_bytes=288661504
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=94208 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173812 device_read_bytes=0 device_write_bytes=94208 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (lower, `payload`, memory fs run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.452 cpu_seconds=16.43 peak_rss_kib=3420 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.460 cpu_seconds=21.45 peak_rss_kib=4111796 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.699 cpu_seconds=2.70 peak_rss_kib=1984992 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.495 cpu_seconds=4.44 peak_rss_kib=1985120 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.381 cpu_seconds=34.38 peak_rss_kib=1985268 device_read_bytes=114688 device_write_bytes=0 stage_seconds=2.661 mke2fs_seconds=31.261 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.467 cpu_seconds=4.45 peak_rss_kib=1985272 device_read_bytes=4096 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.545 cpu_seconds=4.54 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.010 cpu_seconds=2.00 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.878 cpu_seconds=1.88 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.874 cpu_seconds=1.87 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.555 cpu_seconds=20.53 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1988012 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.052 cpu_seconds=0.06 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=2.539 cpu_seconds=2.54 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 size_bytes=7964983296 allocated_bytes=6084833280 meta_bytes=208896 inodes=2070 xattrs=2
phase=check_lower seconds=0.007 cpu_seconds=0.00 peak_rss_kib=1988992 device_read_bytes=147456 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=4.268 cpu_seconds=4.27 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=1.871 cpu_seconds=1.87 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6084833280
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (lower, `payload`, memory fs run 2)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.532 cpu_seconds=16.51 peak_rss_kib=3416 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.431 cpu_seconds=21.41 peak_rss_kib=4110516 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.619 cpu_seconds=2.62 peak_rss_kib=1984992 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.480 cpu_seconds=4.48 peak_rss_kib=1985120 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.377 cpu_seconds=34.36 peak_rss_kib=1985268 device_read_bytes=0 device_write_bytes=0 stage_seconds=2.663 mke2fs_seconds=31.236 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.430 cpu_seconds=4.38 peak_rss_kib=1985272 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.433 cpu_seconds=4.44 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.011 cpu_seconds=2.01 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.871 cpu_seconds=1.86 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.861 cpu_seconds=1.86 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.577 cpu_seconds=20.55 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.01 peak_rss_kib=1988008 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.053 cpu_seconds=0.04 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=2.554 cpu_seconds=2.55 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 size_bytes=7964983296 allocated_bytes=6084833280 meta_bytes=208896 inodes=2070 xattrs=2
phase=check_lower seconds=0.003 cpu_seconds=0.01 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=4.217 cpu_seconds=4.22 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=1.879 cpu_seconds=1.87 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6084833280
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.001 cpu_seconds=0.01 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (lower, `payload`, memory fs run 3)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.479 cpu_seconds=16.45 peak_rss_kib=3464 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.474 cpu_seconds=21.44 peak_rss_kib=4109064 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.681 cpu_seconds=2.69 peak_rss_kib=1984992 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.514 cpu_seconds=4.48 peak_rss_kib=1985120 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=35.058 cpu_seconds=35.04 peak_rss_kib=1985268 device_read_bytes=0 device_write_bytes=0 stage_seconds=2.644 mke2fs_seconds=31.934 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.442 cpu_seconds=4.42 peak_rss_kib=1985272 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.603 cpu_seconds=4.60 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.035 cpu_seconds=2.03 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.900 cpu_seconds=1.90 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.885 cpu_seconds=1.88 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.575 cpu_seconds=20.55 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1988000 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.053 cpu_seconds=0.04 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=2.582 cpu_seconds=2.58 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 size_bytes=7964983296 allocated_bytes=6084833280 meta_bytes=208896 inodes=2070 xattrs=2
phase=check_lower seconds=0.003 cpu_seconds=0.00 peak_rss_kib=1988992 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=4.339 cpu_seconds=4.33 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=1.874 cpu_seconds=1.87 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6084833280
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990976 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (lower, `payload`, volume run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=17.185 cpu_seconds=16.73 peak_rss_kib=3300 device_read_bytes=0 device_write_bytes=7964749824 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=31.130 cpu_seconds=22.40 peak_rss_kib=4108308 device_read_bytes=2978795520 device_write_bytes=7964012544 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=3.189 cpu_seconds=2.62 peak_rss_kib=1984632 device_read_bytes=0 device_write_bytes=6086373376 size_bytes=11341398016 allocated_bytes=6086381568 inodes=2070 xattrs=2
phase=check_native_disk seconds=6.882 cpu_seconds=4.65 peak_rss_kib=1984760 device_read_bytes=163840 device_write_bytes=13631488 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=49.492 cpu_seconds=37.47 peak_rss_kib=1984808 device_read_bytes=2211840 device_write_bytes=12175974400 stage_seconds=3.335 mke2fs_seconds=44.778 debugfs_seconds=0.157 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6333980672 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.597 cpu_seconds=4.61 peak_rss_kib=1984812 device_read_bytes=32768 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=10.945 cpu_seconds=4.97 peak_rss_kib=1987708 device_read_bytes=1783361536 device_write_bytes=6138560512 data_bytes_read=6090719232 hole_bytes_skipped=5250678784 zero_bytes_skipped=630784 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=9.104 cpu_seconds=2.63 peak_rss_kib=1987708 device_read_bytes=860160 device_write_bytes=6090670080 allocated_bytes=6090129408
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987708 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.297 cpu_seconds=2.25 peak_rss_kib=1987708 device_read_bytes=0 device_write_bytes=6090088448 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.300 cpu_seconds=2.16 peak_rss_kib=1987708 device_read_bytes=0 device_write_bytes=6090088448 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=55.731 cpu_seconds=23.99 peak_rss_kib=1987708 device_read_bytes=9548234752 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.105 cpu_seconds=0.03 peak_rss_kib=1987708 device_read_bytes=196608 device_write_bytes=137732096 dirty_pages=1024
phase=job_capture seconds=0.178 cpu_seconds=0.08 peak_rss_kib=1988700 device_read_bytes=16384 device_write_bytes=9801728 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=29.973 cpu_seconds=3.84 peak_rss_kib=1988676 device_read_bytes=7964123136 device_write_bytes=6084833280 size_bytes=7964983296 allocated_bytes=6084915200 meta_bytes=208896 inodes=2070 xattrs=2
phase=check_lower seconds=0.004 cpu_seconds=0.00 peak_rss_kib=1988676 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=6.437 cpu_seconds=4.52 peak_rss_kib=1990656 device_read_bytes=0 device_write_bytes=6140706816 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=12.758 cpu_seconds=2.74 peak_rss_kib=1990656 device_read_bytes=827392 device_write_bytes=6086258688 allocated_bytes=6084988928
phase=job_upper seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1990656 device_read_bytes=0 device_write_bytes=856064 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.003 cpu_seconds=0.00 peak_rss_kib=1990656 device_read_bytes=0 device_write_bytes=856064 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (lower, `payload`, volume run 2)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.850 cpu_seconds=16.49 peak_rss_kib=3264 device_read_bytes=0 device_write_bytes=7964749824 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=25.836 cpu_seconds=21.96 peak_rss_kib=4109584 device_read_bytes=1185914880 device_write_bytes=7964012544 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=30.667 cpu_seconds=3.77 peak_rss_kib=1984704 device_read_bytes=7957905408 device_write_bytes=6086373376 size_bytes=11341398016 allocated_bytes=6086410240 inodes=2070 xattrs=2
phase=check_native_disk seconds=6.709 cpu_seconds=4.80 peak_rss_kib=1984832 device_read_bytes=1088684032 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=62.895 cpu_seconds=37.97 peak_rss_kib=1984992 device_read_bytes=5661270016 device_write_bytes=12175945728 stage_seconds=22.749 mke2fs_seconds=39.196 debugfs_seconds=0.156 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6333988864 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.592 cpu_seconds=4.57 peak_rss_kib=1984996 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=6.371 cpu_seconds=4.86 peak_rss_kib=1987740 device_read_bytes=24576 device_write_bytes=6138560512 data_bytes_read=6090330112 hole_bytes_skipped=5251067904 zero_bytes_skipped=241664 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=7.184 cpu_seconds=2.52 peak_rss_kib=1987740 device_read_bytes=450560 device_write_bytes=6090424320 allocated_bytes=6090145792
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987740 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=2.336 cpu_seconds=2.15 peak_rss_kib=1987740 device_read_bytes=0 device_write_bytes=6090088448 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.173 cpu_seconds=2.11 peak_rss_kib=1987740 device_read_bytes=0 device_write_bytes=6090088448 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=23.251 cpu_seconds=23.25 peak_rss_kib=1987740 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=4.437 cpu_seconds=0.51 peak_rss_kib=1987740 device_read_bytes=729088 device_write_bytes=128589824 dirty_pages=1024
phase=job_capture seconds=0.087 cpu_seconds=0.07 peak_rss_kib=1988732 device_read_bytes=32768 device_write_bytes=9801728 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=28.778 cpu_seconds=3.99 peak_rss_kib=1988672 device_read_bytes=7960018944 device_write_bytes=6084833280 size_bytes=7964983296 allocated_bytes=6084902912 meta_bytes=208896 inodes=2070 xattrs=2
phase=check_lower seconds=0.007 cpu_seconds=0.00 peak_rss_kib=1988672 device_read_bytes=49152 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=4.684 cpu_seconds=4.54 peak_rss_kib=1990436 device_read_bytes=28672 device_write_bytes=6140706816 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=9.000 cpu_seconds=2.66 peak_rss_kib=1990456 device_read_bytes=2523136 device_write_bytes=6085365760 allocated_bytes=6084968448
phase=job_upper seconds=0.016 cpu_seconds=0.00 peak_rss_kib=1990532 device_read_bytes=86016 device_write_bytes=856064 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990532 device_read_bytes=0 device_write_bytes=856064 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (lower, `files-2000000`, memory fs run 1)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=14.240 cpu_seconds=14.22 peak_rss_kib=4864 device_read_bytes=0 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=21.440 cpu_seconds=21.41 peak_rss_kib=8069792 device_read_bytes=0 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=5.836 cpu_seconds=5.83 peak_rss_kib=6782400 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.250 cpu_seconds=1.24 peak_rss_kib=6782528 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=492.333 cpu_seconds=492.63 peak_rss_kib=6782172 device_read_bytes=708608 device_write_bytes=0 stage_seconds=19.693 mke2fs_seconds=135.594 debugfs_seconds=327.185 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.340 cpu_seconds=1.32 peak_rss_kib=6782264 device_read_bytes=606208 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.448 cpu_seconds=9.44 peak_rss_kib=6782496 device_read_bytes=172032 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=4.040 cpu_seconds=4.03 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.880 cpu_seconds=3.88 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.809 cpu_seconds=3.81 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=32.454 cpu_seconds=32.45 peak_rss_kib=6782448 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782448 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.079 cpu_seconds=0.07 peak_rss_kib=6782448 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
phase=image_to_erofs seconds=6.239 cpu_seconds=6.24 peak_rss_kib=6782452 device_read_bytes=4096 device_write_bytes=0 size_bytes=11588861952 allocated_bytes=11586859008 meta_bytes=189530112 inodes=2025337 xattrs=1954
phase=check_lower seconds=1.855 cpu_seconds=1.85 peak_rss_kib=6782452 device_read_bytes=147456 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=8.482 cpu_seconds=8.48 peak_rss_kib=6782452 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11586859008 hole_bytes_skipped=2002944 zero_bytes_skipped=0 data_bytes_written=11586859008 index_bytes_written=3166894 data_blobs=1382 index_nodes=22454 store_bytes_added=11590025902
phase=lower_on_empty_cache seconds=3.605 cpu_seconds=3.60 peak_rss_kib=6782452 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11586859008
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782452 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=17112760320 allocated_bytes=1220608
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782452 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=17112760320 allocated_bytes=1220608
```

### Raw Output (lower, `files-2000000`, memory fs run 2)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.947 cpu_seconds=13.94 peak_rss_kib=4660 device_read_bytes=0 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=21.351 cpu_seconds=21.34 peak_rss_kib=8067768 device_read_bytes=0 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=5.883 cpu_seconds=5.89 peak_rss_kib=6782240 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.253 cpu_seconds=1.24 peak_rss_kib=6782368 device_read_bytes=253952 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=485.006 cpu_seconds=485.18 peak_rss_kib=6782492 device_read_bytes=466944 device_write_bytes=0 stage_seconds=20.292 mke2fs_seconds=136.916 debugfs_seconds=318.648 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.302 cpu_seconds=1.30 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.408 cpu_seconds=9.40 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=4.312 cpu_seconds=4.31 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.965 cpu_seconds=3.96 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.841 cpu_seconds=3.84 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=32.310 cpu_seconds=32.28 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.077 cpu_seconds=0.08 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
phase=image_to_erofs seconds=5.816 cpu_seconds=5.81 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 size_bytes=11588861952 allocated_bytes=11586859008 meta_bytes=189530112 inodes=2025337 xattrs=1954
phase=check_lower seconds=1.840 cpu_seconds=1.83 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=8.204 cpu_seconds=8.20 peak_rss_kib=6782476 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11586859008 hole_bytes_skipped=2002944 zero_bytes_skipped=0 data_bytes_written=11586859008 index_bytes_written=3166894 data_blobs=1382 index_nodes=22454 store_bytes_added=11590025902
phase=lower_on_empty_cache seconds=3.572 cpu_seconds=3.56 peak_rss_kib=6782476 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11586859008
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782476 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=17112760320 allocated_bytes=1220608
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782476 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=17112760320 allocated_bytes=1220608
```

## Upstream `mkfs.erofs` beside Ingest and This Crate's EROFS Writer, and Whose the Memory Is (`root_disk_control --mkfs-erofs`, #1971)

Two things #1971 asked of the lower's build: the time from an image's tar to an EROFS lower by the upstream tool beside this crate's path, and this path's peak memory split between ingest and the writer. With `--mkfs-erofs <path>` the benchmark of the control row adds, in the same invocation and from the same tar:

1. `tar_to_lower_mkfs`, straight after ingest: `<path> --quiet --preserve-mtime -Enoinline_data --tar <lower> <tar>`, run under `/usr/bin/time -f %M` for the tool's peak resident memory, then `fsck.erofs` on what it wrote (`check_lower_mkfs`);
2. `image_to_erofs_alone`, with or without the option, straight after `image_to_erofs`: `build_root_lower` once more against the same store in a fresh process of the benchmark, for the writer's own peak. The line of the same process cannot show it: the benchmark resets the peak before each phase, which sets it to what is resident at that moment, and the process does not print that starting value.

This crate's path from a tar to a lower is `ingest` and then `image_to_erofs`; the tables add the two lines, which are not next to each other in a run (see "What each line times"). The two paths do not leave the same things behind. Ingest leaves the image in the content-addressed store (the tree's index, and the files' bytes hashed and stored as blobs), which is what a lower, an ext4 disk and a warden's file system are built from and what a worker fetches. The tool leaves the lower.

### Command

```sh
cargo bench -q -p rvisor-image --bench root_disk_control -- <corpus> --work <dir> --jobs 2 --mkfs-erofs <path to mkfs.erofs>
```

### Environment

- **Commits:** `65d1259c` (`storage/erofs-compare`) for the ten runs on the memory file system. They were made on that commit's tree before it was committed; the benchmark's file is the same by SHA-256. `4314595d` for the six volume runs; its benchmark differs from `65d1259c`'s in the header comment only. After those, outside the timed phases: the fresh process writes into a directory of its own, which the benchmark removes whether or not the process succeeded, and `/usr/bin/time` is tried once on `true` before the tool's phase, so that a `time` that does not take `-f %M -o` gives `unavailable` instead of failing the run. `src/` differs from `65d1259c` in one doc comment and in one counter of the shared validation, which saturates where it could overflow, and is the same at `4314595d` and after.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Tools:** `mkfs.erofs` of erofs-utils 1.9.4, built from the upstream tag `v1.9.4` (`f36cadb5`) with `./configure --prefix=<dir> --without-fuse`, which on this host enabled multi-threading, LZ4, zlib and zstd; `fsck.erofs` of erofs-utils 1.7.1 (the distribution's) for both checks; e2fsprogs 1.47.0; GNU time.
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws x86_64`)
- **Storage of the work directory (#2097):** a memory file system (`tmpfs`, `--work` under `/dev/shm`) for the ten runs of the summary: it holds the tar, the store and both lowers, no phase of any of those runs read more than 954,368 bytes from a block device, and none was accounted a write to one. Six more runs of the two small corpora have the work directory on ext4 on a network block volume and are kept apart under "On the volume".
- **Order and load:** one script, one run after another: three of `files-1000`, three of `files-50000`, two of `payload`, two of `files-2000000`. The host was shared; the 1-minute load average at the start of each run was between 10.08 and 19.36. The volume runs came nine minutes after the last of those, three of `files-1000` then three of `files-50000`, at a load of 16.08 to 17.82.

### Summary (seconds unless a unit is given, every run)

**`files-1000`**

| | run 1 | run 2 | run 3 |
|---|---|---|---|
| ingest, wall | 0.010 | 0.010 | 0.009 |
| image to EROFS lower, wall | 0.003 | 0.003 | 0.003 |
| **tar to lower, this crate: the two above** | 0.013 | 0.013 | 0.012 |
| **tar to lower, `mkfs.erofs`, wall** | 0.015 | 0.015 | 0.015 |
| ingest, CPU | 0.01 | 0.01 | 0.01 |
| image to EROFS lower, CPU | 0.00 | 0.01 | 0.00 |
| `mkfs.erofs`, CPU | 0.01 | 0.01 | 0.01 |
| image to EROFS lower in a fresh process, wall | 0.005 | 0.005 | 0.004 |
| **peak memory, ingest (KiB)** | 10,868 | 10,876 | 10,816 |
| peak memory printed by the lower's phase in the same process (KiB) | 12,272 | 12,228 | 12,260 |
| **peak memory, the writer in a fresh process (KiB)** | 7,828 | 7,792 | 7,760 |
| **peak memory, `mkfs.erofs` (KiB)** | 10,912 | 10,904 | 10,812 |
| `fsck.erofs` on this crate's lower | 0.002 | 0.002 | 0.002 |
| `fsck.erofs` on the tool's lower | 0.002 | 0.002 | 0.002 |

This crate's lower is 6,291,456 bytes long with 5,931,008 allocated; the tool's is 5,914,624 with 5,914,624 allocated. 1,055 inodes.

**`files-50000`**

| | run 1 | run 2 | run 3 |
|---|---|---|---|
| ingest, wall | 0.442 | 0.443 | 0.447 |
| image to EROFS lower, wall | 0.142 | 0.142 | 0.148 |
| **tar to lower, this crate: the two above** | 0.584 | 0.585 | 0.595 |
| **tar to lower, `mkfs.erofs`, wall** | 0.503 | 0.511 | 0.511 |
| ingest, CPU | 0.45 | 0.45 | 0.44 |
| image to EROFS lower, CPU | 0.14 | 0.14 | 0.15 |
| `mkfs.erofs`, CPU | 0.58 | 0.59 | 0.59 |
| image to EROFS lower in a fresh process, wall | 0.151 | 0.154 | 0.170 |
| **peak memory, ingest (KiB)** | 202,220 | 201,836 | 200,656 |
| peak memory printed by the lower's phase in the same process (KiB) | 173,860 | 173,476 | 173,888 |
| **peak memory, the writer in a fresh process (KiB)** | 26,300 | 26,348 | 26,404 |
| **peak memory, `mkfs.erofs` (KiB)** | 35,452 | 35,416 | 35,468 |
| `fsck.erofs` on this crate's lower | 0.047 | 0.046 | 0.047 |
| `fsck.erofs` on the tool's lower | 0.047 | 0.047 | 0.047 |

This crate's lower is 289,406,976 bytes long with 288,657,408 allocated; the tool's is 288,210,944 with 288,210,944 allocated. 50,674 inodes.

**`payload`**

| | run 1 | run 2 |
|---|---|---|
| ingest, wall | 21.541 | 22.177 |
| image to EROFS lower, wall | 3.066 | 2.824 |
| **tar to lower, this crate: the two above** | 24.607 | 25.001 |
| **tar to lower, `mkfs.erofs`, wall** | 5.816 | 6.129 |
| ingest, CPU | 21.53 | 22.18 |
| image to EROFS lower, CPU | 3.07 | 2.82 |
| `mkfs.erofs`, CPU | 5.83 | 6.13 |
| image to EROFS lower in a fresh process, wall | 2.934 | 2.765 |
| **peak memory, ingest (KiB)** | 4,109,820 | 4,108,912 |
| peak memory printed by the lower's phase in the same process (KiB) | 1,988,584 | 1,988,776 |
| **peak memory, the writer in a fresh process (KiB)** | 6,244 | 7,852 |
| **peak memory, `mkfs.erofs` (KiB)** | 10,880 | 10,880 |
| `fsck.erofs` on this crate's lower | 0.005 | 0.005 |
| `fsck.erofs` on the tool's lower | 0.004 | 0.007 |

This crate's lower is 7,964,983,296 bytes long with 6,084,833,280 allocated; the tool's is 7,963,852,800 with 7,963,852,800 allocated. 2,070 inodes.

**`files-2000000`**

| | run 1 | run 2 |
|---|---|---|
| ingest, wall | 22.214 | 24.543 |
| image to EROFS lower, wall | 6.219 | 6.054 |
| **tar to lower, this crate: the two above** | 28.433 | 30.597 |
| **tar to lower, `mkfs.erofs`, wall** | 22.448 | 21.626 |
| ingest, CPU | 22.17 | 24.53 |
| image to EROFS lower, CPU | 6.22 | 6.05 |
| `mkfs.erofs`, CPU | 26.09 | 25.03 |
| image to EROFS lower in a fresh process, wall | 5.868 | 6.721 |
| **peak memory, ingest (KiB)** | 8,068,824 | 8,062,656 |
| peak memory printed by the lower's phase in the same process (KiB) | 6,782,572 | 6,782,468 |
| **peak memory, the writer in a fresh process (KiB)** | 737,860 | 739,292 |
| **peak memory, `mkfs.erofs` (KiB)** | 1,086,068 | 1,070,748 |
| `fsck.erofs` on this crate's lower | 1.835 | 1.858 |
| `fsck.erofs` on the tool's lower | 1.839 | 1.829 |

This crate's lower is 11,588,861,952 bytes long with 11,586,859,008 allocated; the tool's is 11,568,992,256 with 11,568,992,256 allocated. 2,025,337 inodes.

### What each line times

- `ingest`: opening the tar, `ingest_rootfs_tar` into a new store, and a walk of the finished store that adds up its files' sizes (964 files for `files-2000000`).
- `image_to_erofs`: `build_root_lower` on that store. It does not follow `ingest` directly: between them the benchmark runs the tool (with the option), builds and checks two ext4 disks, stores one as an extent tree and makes the jobs' copies. The sum in the tables is of these two phases as they ran; no run here timed a tar to a lower by this crate without the other phases in between.
- `tar_to_lower_mkfs`: starting `/usr/bin/time` and through it the tool, waiting for both, reading the file `time` wrote and one `stat` of the lower. The tool's version query and `fsck.erofs` are outside it.
- `image_to_erofs_alone`: `build_root_lower` in the fresh process, after that process has opened the store (which does not load the image). Its peak is that process's, so it includes what a process of this benchmark has resident before it does anything.
- CPU seconds are of the process and of the children it waited for, so the tool's are in `tar_to_lower_mkfs`.

### Reading

All ten runs exited 0, and `fsck.erofs` reported both lowers clean in each.

- **From a tar, the tool is the quicker for the three larger corpora, and ingest is where this crate's time goes.** `files-50000`: 0.584 to 0.595 s against 0.503 to 0.511 s, 1.14 to 1.16 times the tool's in the same run. `files-2000000`: 28.43 and 30.60 s against 22.45 and 21.63 s, 1.27 and 1.41 times. `payload`: 24.61 and 25.00 s against 5.82 and 6.13 s, 4.2 and 4.1 times. `files-1000`: 0.012 to 0.013 s against 0.015 s. Of this crate's time ingest is 0.44 s, 22.2 and 24.5 s, and 21.5 and 22.2 s: for `payload` one thread reads 7.96 GB, hashes it and writes it to the store as 2,731 blobs. The tool does not hash; with its default `--sort=path` it writes the files' bytes into the output file far past the image's end and then copies them into place (`lib/tar.c` and `lib/diskbuf.c` at that tag, and the volume runs below, where the write bytes accounted to the tool's phase are twice the lower's). For each of the three corpora the gap is wider than the spread between the runs of either side (this crate's: 0.011 s, 2.2 s, 0.4 s; the tool's: 0.008 s, 0.8 s, 0.3 s).
- **From an image already in the store, the writer takes less than the tool takes from the tar**: 0.142 to 0.148 s against 0.503 to 0.511 s, 3.07 and 2.82 s against 5.82 and 6.13 s, 6.22 and 6.05 s against 22.45 and 21.63 s. The two do not start from the same input or do the same work, so this says where this crate's time is and not that the writer's cannot be improved. The tool's CPU time is more than its wall time for the two file corpora (0.58 to 0.59 s in 0.50 to 0.51 s; 26.1 and 25.0 s in 22.4 and 21.6 s), so part of it ran concurrently; ingest and the writer are one thread each.
- **The memory is ingest's.** Ingest peaked at 196 to 197 MiB, 4,013 MiB and 7,874 and 7,880 MiB (`files-50000`, `payload`, `files-2000000`). The writer in a process of its own peaked at 25.7 to 25.8 MiB, 6.1 and 7.7 MiB, and 721 and 722 MiB, which is 373 and 374 bytes an inode for `files-2000000`. The tool peaked at 34.6 MiB, 10.6 MiB, and 1,061 and 1,046 MiB (549 and 541 bytes an inode). The writer's own peak is below the tool's in all ten runs; what this crate's path holds beyond the tool's is ingest's, which keeps every small file's bytes until the layer ends (#2078).
- **What the same process prints for the lower's phase** (6,624 MiB for `files-2000000`, 1,942 MiB for `payload`, 170 MiB for `files-50000`) is not the writer's use: the fresh process peaks at 722, 7.7 and 25.8 MiB or less. The process does not record what was resident when a phase began or which phase allocated it, so these runs do not split that figure further. In these three corpora on the memory file system the phases after ingest print about the same one (for `payload` run 1: 1,983,564 KiB in the tool's phase straight after ingest, 1,988,584 KiB in the lower's).
- **The writer's time in a fresh process is close to its time after ingest**: 0.151 to 0.170 s, 2.93 and 2.77 s, 5.87 and 6.72 s against 0.142 to 0.148 s, 3.07 and 2.82 s, 6.22 and 6.05 s. For `files-50000` the fresh process took 0.009 to 0.022 s more; for the two large corpora the spread is wider than the gap.
- **Sizes.** This crate's lower is the longer file by 0.41% (`files-50000`), 0.17% (`files-2000000`) and 0.01% (`payload`); its length is padded to 2 MiB, which for `files-1000` is most of a 6.4% difference. For `payload` the tool's file is allocated in full (7.96 GB) and this crate's leaves the files' zero blocks as holes (6.08 GB allocated).

### One comparison of what the two lowers extract to (by hand, not by the benchmark)

A claim from commands that are not committed: for one `files-50000` run with `--keep`, both lowers were extracted with `fsck.erofs --extract` of erofs-utils 1.9.4 as an unprivileged user, without owners. `diff -r --no-dereference` of the two trees found no difference. A listing of path, type, mode, size and link target, 50,772 entries each, differed in one field: the root directory's mode, 0755 from this crate's lower and 0777 from the tool's. Extended attributes, times, owners and hard-link identity were not compared.

### On the volume (the two small corpora, three runs each)

The same command at `4314595d` with `--work` on ext4 on the host's network block volume. All six runs exited 0 and `fsck.erofs` reported both lowers clean in each.

**`files-1000`, volume**

| | run 1 | run 2 | run 3 |
|---|---|---|---|
| ingest, wall | 0.017 | 0.010 | 0.012 |
| image to EROFS lower, wall | 0.007 | 0.009 | 0.004 |
| image to EROFS lower, bytes read from the device | 0 | 0 | 0 |
| **tar to lower, this crate: ingest and the lower** | 0.024 | 0.019 | 0.016 |
| **tar to lower, `mkfs.erofs`, wall** | 0.036 | 0.029 | 0.028 |
| `mkfs.erofs`, write bytes accounted | 11,739,136 | 11,739,136 | 11,739,136 |
| image to EROFS lower, write bytes accounted | 5,931,008 | 5,931,008 | 5,931,008 |
| image to EROFS lower in a fresh process, wall | 0.010 | 0.009 | 0.006 |
| peak memory, the writer in a fresh process (KiB) | 7,732 | 7,740 | 7,764 |
| peak memory, `mkfs.erofs` (KiB) | 10,852 | 10,884 | 10,940 |

**`files-50000`, volume**

| | run 1 | run 2 | run 3 |
|---|---|---|---|
| ingest, wall | 0.453 | 0.456 | 0.447 |
| image to EROFS lower, wall | 0.720 | 0.787 | 0.132 |
| image to EROFS lower, bytes read from the device | 137,650,176 | 153,362,432 | 0 |
| **tar to lower, this crate: ingest and the lower** | 1.173 | 1.243 | 0.579 |
| **tar to lower, `mkfs.erofs`, wall** | 0.838 | 0.619 | 0.612 |
| `mkfs.erofs`, write bytes accounted | 572,125,184 | 572,125,184 | 572,125,184 |
| image to EROFS lower, write bytes accounted | 288,657,408 | 288,657,408 | 288,657,408 |
| image to EROFS lower in a fresh process, wall | 0.153 | 0.160 | 0.144 |
| peak memory, the writer in a fresh process (KiB) | 26,404 | 26,324 | 26,352 |
| peak memory, `mkfs.erofs` (KiB) | 33,888 | 35,416 | 35,436 |

- **For `files-50000` nothing is decided between the two paths here.** This crate took 1.173, 1.243 and 0.579 s and the tool 0.838, 0.619 and 0.612 s: this crate was the slower in two runs, by 0.335 and 0.624 s, and the quicker in the third, by 0.033 s. In the first two runs the lower's phase read 137.7 and 153.4 MB of the store back from the device and took 0.720 and 0.787 s; in the third it read nothing and took 0.132 s. The fresh process, straight after, read nothing in any run and took 0.144 to 0.160 s.
- **The write bytes accounted to the tool's phase are twice its lower's**: 572,125,184 for a lower of 288,210,944, and 11,739,136 for one of 5,914,624 (1.985 times each). This crate's writer was accounted 288,657,408 and 5,931,008, which is the lower's allocation in five runs and 4,096 bytes under it in one. The figure is `write_bytes` of `/proc/self/io`, which Linux charges when a page is dirtied and does not take back when a truncation cancels the write (the benchmark does not read `cancelled_write_bytes`); what reached the volume was not measured.
- For `files-1000` this crate took 0.024, 0.019 and 0.016 s and the tool 0.036, 0.029 and 0.028 s: this crate the quicker in each run, by 0.012, 0.010 and 0.012 s, with 0.008 s between the runs of either side.

### What was decided

Nothing is switched. The tool stays a comparator; no code of the crate runs it outside this benchmark. Of this crate's two phases, ingest is the one to work on first, on a memory file system: it is 75 to 89% of the time from a tar in the three larger corpora, and its peak is 7.6 to 7.7 times the writer's own for `files-50000`, 11 times for `files-2000000` and over 500 times for `payload`. Its memory comes first (#2078), and these runs are the before-numbers for that change: 7,874 and 7,880 MiB for `files-2000000`, 4,013 MiB for `payload`. Nothing here says the writer's time cannot be improved, and nothing is decided for these corpora on a volume.

### Not measured

- `payload` and `files-2000000` on a volume or a local disk (disk space on the shared host): of the two small corpora, `files-50000` on a volume decides nothing.
- A tar to a lower by this crate with nothing between the two phases.
- The branches for a host where `/usr/bin/time -f %M -o` does not run (`tool_peak_rss_kib=unavailable`) and without `fsck.erofs` in this option's phases; a fresh process that fails.
- The tool with other options (`--sort=none`, which its source says writes file data once; its default, which inlines file tails; compression), and a guest mounting the tool's lower.
- arm64, macOS.

### Raw Output (`--mkfs-erofs`, `files-1000`, memory fs run 1)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3440 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10868 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=tar_to_lower_mkfs seconds=0.015 cpu_seconds=0.01 peak_rss_kib=8128 device_read_bytes=0 device_write_bytes=0 size_bytes=5914624 allocated_bytes=5914624 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10912
phase=check_lower_mkfs seconds=0.002 cpu_seconds=0.00 peak_rss_kib=8128 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.01 peak_rss_kib=12104 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.009 cpu_seconds=0.02 peak_rss_kib=12104 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.07 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.009 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.008 cpu_seconds=0.02 peak_rss_kib=12256 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.007 cpu_seconds=0.01 peak_rss_kib=17260 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.113 cpu_seconds=0.12 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12264 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.00 peak_rss_kib=12268 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12272 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=image_to_erofs_alone seconds=0.005 cpu_seconds=0.00 peak_rss_kib=7828 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12272 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.02 peak_rss_kib=18056 device_read_bytes=0 device_write_bytes=0 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=18056 device_read_bytes=0 device_write_bytes=0 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18056 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18056 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (`--mkfs-erofs`, `files-1000`, memory fs run 2)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3332 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10876 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=tar_to_lower_mkfs seconds=0.015 cpu_seconds=0.01 peak_rss_kib=8040 device_read_bytes=0 device_write_bytes=0 size_bytes=5914624 allocated_bytes=5914624 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10904
phase=check_lower_mkfs seconds=0.002 cpu_seconds=0.00 peak_rss_kib=8040 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.00 peak_rss_kib=12068 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.007 cpu_seconds=0.01 peak_rss_kib=12068 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.100 cpu_seconds=0.08 peak_rss_kib=12216 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.009 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.007 cpu_seconds=0.01 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.007 cpu_seconds=0.01 peak_rss_kib=17128 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.113 cpu_seconds=0.10 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12220 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.01 peak_rss_kib=12224 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.01 peak_rss_kib=12228 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=image_to_erofs_alone seconds=0.005 cpu_seconds=0.00 peak_rss_kib=7792 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12228 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.01 peak_rss_kib=18012 device_read_bytes=0 device_write_bytes=0 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=18012 device_read_bytes=0 device_write_bytes=0 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18012 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18012 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (`--mkfs-erofs`, `files-1000`, memory fs run 3)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.008 cpu_seconds=0.00 peak_rss_kib=3404 device_read_bytes=0 device_write_bytes=0 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.009 cpu_seconds=0.01 peak_rss_kib=10816 device_read_bytes=0 device_write_bytes=0 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=tar_to_lower_mkfs seconds=0.015 cpu_seconds=0.01 peak_rss_kib=8060 device_read_bytes=0 device_write_bytes=0 size_bytes=5914624 allocated_bytes=5914624 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10812
phase=check_lower_mkfs seconds=0.002 cpu_seconds=0.00 peak_rss_kib=8060 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.004 cpu_seconds=0.01 peak_rss_kib=12100 device_read_bytes=0 device_write_bytes=0 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.007 cpu_seconds=0.00 peak_rss_kib=12100 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.099 cpu_seconds=0.09 peak_rss_kib=12248 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.009 mke2fs_seconds=0.031 debugfs_seconds=0.056 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=6356992 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.007 cpu_seconds=0.01 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.008 cpu_seconds=0.00 peak_rss_kib=17068 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6356992 hole_bytes_skipped=60751872 zero_bytes_skipped=28672 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6328320
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.113 cpu_seconds=0.11 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12252 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.005 cpu_seconds=0.02 peak_rss_kib=12256 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=image_to_erofs_alone seconds=0.004 cpu_seconds=0.00 peak_rss_kib=7760 device_read_bytes=0 device_write_bytes=0 size_bytes=6291456
phase=check_lower seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12260 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.006 cpu_seconds=0.00 peak_rss_kib=18044 device_read_bytes=0 device_write_bytes=0 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.002 cpu_seconds=0.01 peak_rss_kib=18044 device_read_bytes=0 device_write_bytes=0 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18044 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18044 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (`--mkfs-erofs`, `files-50000`, memory fs run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.343 cpu_seconds=0.33 peak_rss_kib=3596 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.442 cpu_seconds=0.45 peak_rss_kib=202220 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=tar_to_lower_mkfs seconds=0.503 cpu_seconds=0.58 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 size_bytes=288210944 allocated_bytes=288210944 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=35452
phase=check_lower_mkfs seconds=0.047 cpu_seconds=0.05 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.151 cpu_seconds=0.15 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.037 cpu_seconds=0.04 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.373 cpu_seconds=11.35 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.487 mke2fs_seconds=3.122 debugfs_seconds=7.540 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.038 cpu_seconds=0.04 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.267 cpu_seconds=0.27 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.111 cpu_seconds=0.11 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.110 cpu_seconds=0.11 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.105 cpu_seconds=0.11 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.895 cpu_seconds=0.89 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.142 cpu_seconds=0.14 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=image_to_erofs_alone seconds=0.151 cpu_seconds=0.14 peak_rss_kib=26300 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976
phase=check_lower seconds=0.047 cpu_seconds=0.05 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.209 cpu_seconds=0.20 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.103 cpu_seconds=0.10 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 allocated_bytes=288657408
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173860 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (`--mkfs-erofs`, `files-50000`, memory fs run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.341 cpu_seconds=0.33 peak_rss_kib=3592 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.443 cpu_seconds=0.45 peak_rss_kib=201836 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=tar_to_lower_mkfs seconds=0.511 cpu_seconds=0.59 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 size_bytes=288210944 allocated_bytes=288210944 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=35416
phase=check_lower_mkfs seconds=0.047 cpu_seconds=0.05 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.150 cpu_seconds=0.15 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.037 cpu_seconds=0.04 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.345 cpu_seconds=11.31 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.489 mke2fs_seconds=3.120 debugfs_seconds=7.515 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.04 peak_rss_kib=173476 device_read_bytes=28672 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.235 cpu_seconds=0.24 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.111 cpu_seconds=0.11 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.115 cpu_seconds=0.11 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.111 cpu_seconds=0.12 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.908 cpu_seconds=0.90 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.142 cpu_seconds=0.14 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=image_to_erofs_alone seconds=0.154 cpu_seconds=0.15 peak_rss_kib=26348 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976
phase=check_lower seconds=0.046 cpu_seconds=0.04 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.215 cpu_seconds=0.22 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.102 cpu_seconds=0.10 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 allocated_bytes=288657408
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173476 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (`--mkfs-erofs`, `files-50000`, memory fs run 3)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.341 cpu_seconds=0.34 peak_rss_kib=3572 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.447 cpu_seconds=0.44 peak_rss_kib=200656 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=tar_to_lower_mkfs seconds=0.511 cpu_seconds=0.59 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 size_bytes=288210944 allocated_bytes=288210944 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=35468
phase=check_lower_mkfs seconds=0.047 cpu_seconds=0.05 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.155 cpu_seconds=0.15 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.037 cpu_seconds=0.03 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.340 cpu_seconds=11.32 peak_rss_kib=173888 device_read_bytes=323584 device_write_bytes=0 stage_seconds=0.487 mke2fs_seconds=3.119 debugfs_seconds=7.513 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.038 cpu_seconds=0.05 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.234 cpu_seconds=0.24 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.109 cpu_seconds=0.11 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.105 cpu_seconds=0.11 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.892 cpu_seconds=0.89 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.148 cpu_seconds=0.15 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=image_to_erofs_alone seconds=0.170 cpu_seconds=0.16 peak_rss_kib=26404 device_read_bytes=0 device_write_bytes=0 size_bytes=289406976
phase=check_lower seconds=0.047 cpu_seconds=0.05 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.249 cpu_seconds=0.24 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.120 cpu_seconds=0.12 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 allocated_bytes=288657408
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173888 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (`--mkfs-erofs`, `payload`, memory fs run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.526 cpu_seconds=16.52 peak_rss_kib=3384 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.541 cpu_seconds=21.53 peak_rss_kib=4109820 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=tar_to_lower_mkfs seconds=5.816 cpu_seconds=5.83 peak_rss_kib=1983564 device_read_bytes=16384 device_write_bytes=0 size_bytes=7963852800 allocated_bytes=7963852800 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10880
phase=check_lower_mkfs seconds=0.004 cpu_seconds=0.00 peak_rss_kib=1983564 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=2.667 cpu_seconds=2.67 peak_rss_kib=1984988 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.590 cpu_seconds=4.57 peak_rss_kib=1984988 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.478 cpu_seconds=34.47 peak_rss_kib=1985136 device_read_bytes=233472 device_write_bytes=0 stage_seconds=2.700 mke2fs_seconds=31.260 debugfs_seconds=0.107 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.680 cpu_seconds=4.78 peak_rss_kib=1985140 device_read_bytes=131072 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=5.199 cpu_seconds=5.20 peak_rss_kib=1987868 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.100 cpu_seconds=2.10 peak_rss_kib=1987868 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987868 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=2.052 cpu_seconds=2.05 peak_rss_kib=1987616 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.006 cpu_seconds=2.00 peak_rss_kib=1987412 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.989 cpu_seconds=20.97 peak_rss_kib=1987412 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1987420 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.057 cpu_seconds=0.06 peak_rss_kib=1988412 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=3.066 cpu_seconds=3.07 peak_rss_kib=1988584 device_read_bytes=204800 device_write_bytes=0 size_bytes=7964983296 allocated_bytes=6084833280 meta_bytes=208896 inodes=2070 xattrs=2
phase=image_to_erofs_alone seconds=2.934 cpu_seconds=2.92 peak_rss_kib=6244 device_read_bytes=8192 device_write_bytes=0 size_bytes=7964983296
phase=check_lower seconds=0.005 cpu_seconds=0.01 peak_rss_kib=1988632 device_read_bytes=36864 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=4.565 cpu_seconds=4.56 peak_rss_kib=1990612 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=2.005 cpu_seconds=2.00 peak_rss_kib=1990612 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6084833280
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990644 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990644 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (`--mkfs-erofs`, `payload`, memory fs run 2)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.533 cpu_seconds=16.52 peak_rss_kib=3356 device_read_bytes=102400 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=22.177 cpu_seconds=22.18 peak_rss_kib=4108912 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=tar_to_lower_mkfs seconds=6.129 cpu_seconds=6.13 peak_rss_kib=1983472 device_read_bytes=114688 device_write_bytes=0 size_bytes=7963852800 allocated_bytes=7963852800 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10880
phase=check_lower_mkfs seconds=0.007 cpu_seconds=0.00 peak_rss_kib=1983472 device_read_bytes=147456 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=2.989 cpu_seconds=2.99 peak_rss_kib=1984900 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.562 cpu_seconds=4.53 peak_rss_kib=1984900 device_read_bytes=786432 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.488 cpu_seconds=34.51 peak_rss_kib=1985048 device_read_bytes=135168 device_write_bytes=0 stage_seconds=2.863 mke2fs_seconds=31.151 debugfs_seconds=0.106 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=3.685 cpu_seconds=4.94 peak_rss_kib=1985052 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.666 cpu_seconds=4.66 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.016 cpu_seconds=2.02 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.949 cpu_seconds=1.95 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.937 cpu_seconds=1.94 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.546 cpu_seconds=20.54 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.01 peak_rss_kib=1987780 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.058 cpu_seconds=0.05 peak_rss_kib=1988772 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
phase=image_to_erofs seconds=2.824 cpu_seconds=2.82 peak_rss_kib=1988776 device_read_bytes=0 device_write_bytes=0 size_bytes=7964983296 allocated_bytes=6084833280 meta_bytes=208896 inodes=2070 xattrs=2
phase=image_to_erofs_alone seconds=2.765 cpu_seconds=2.76 peak_rss_kib=7852 device_read_bytes=0 device_write_bytes=0 size_bytes=7964983296
phase=check_lower seconds=0.005 cpu_seconds=0.00 peak_rss_kib=1988776 device_read_bytes=32768 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=4.513 cpu_seconds=4.51 peak_rss_kib=1990756 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6084833280 hole_bytes_skipped=1880150016 zero_bytes_skipped=0 data_bytes_written=6084833280 index_bytes_written=1922158 data_blobs=726 index_nodes=13641 store_bytes_added=6086755438
phase=lower_on_empty_cache seconds=1.957 cpu_seconds=1.96 peak_rss_kib=1990756 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6084833280
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990756 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=11341398016 allocated_bytes=856064
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=1990756 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=11341398016 allocated_bytes=856064
```

### Raw Output (`--mkfs-erofs`, `files-2000000`, memory fs run 1)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=14.192 cpu_seconds=14.17 peak_rss_kib=4736 device_read_bytes=0 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=22.214 cpu_seconds=22.17 peak_rss_kib=8068824 device_read_bytes=0 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=tar_to_lower_mkfs seconds=22.448 cpu_seconds=26.09 peak_rss_kib=6781848 device_read_bytes=45056 device_write_bytes=0 size_bytes=11568992256 allocated_bytes=11568992256 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=1086068
phase=check_lower_mkfs seconds=1.839 cpu_seconds=1.84 peak_rss_kib=6781848 device_read_bytes=32768 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=6.275 cpu_seconds=6.26 peak_rss_kib=6782468 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.275 cpu_seconds=1.29 peak_rss_kib=6782468 device_read_bytes=16384 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=487.977 cpu_seconds=488.30 peak_rss_kib=6782528 device_read_bytes=20480 device_write_bytes=0 stage_seconds=20.574 mke2fs_seconds=136.513 debugfs_seconds=321.392 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.314 cpu_seconds=1.30 peak_rss_kib=6782544 device_read_bytes=352256 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.196 cpu_seconds=9.20 peak_rss_kib=6782600 device_read_bytes=49152 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=4.067 cpu_seconds=4.07 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.822 cpu_seconds=3.81 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.818 cpu_seconds=3.82 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=32.638 cpu_seconds=32.64 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.081 cpu_seconds=0.08 peak_rss_kib=6782604 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
phase=image_to_erofs seconds=6.219 cpu_seconds=6.22 peak_rss_kib=6782572 device_read_bytes=0 device_write_bytes=0 size_bytes=11588861952 allocated_bytes=11586859008 meta_bytes=189530112 inodes=2025337 xattrs=1954
phase=image_to_erofs_alone seconds=5.868 cpu_seconds=5.86 peak_rss_kib=737860 device_read_bytes=0 device_write_bytes=0 size_bytes=11588861952
phase=check_lower seconds=1.835 cpu_seconds=1.83 peak_rss_kib=6782572 device_read_bytes=114688 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=8.294 cpu_seconds=8.28 peak_rss_kib=6782584 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11586859008 hole_bytes_skipped=2002944 zero_bytes_skipped=0 data_bytes_written=11586859008 index_bytes_written=3166894 data_blobs=1382 index_nodes=22454 store_bytes_added=11590025902
phase=lower_on_empty_cache seconds=3.592 cpu_seconds=3.60 peak_rss_kib=6782584 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11586859008
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782584 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=17112760320 allocated_bytes=1220608
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782584 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=17112760320 allocated_bytes=1220608
```

### Raw Output (`--mkfs-erofs`, `files-2000000`, memory fs run 2)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=15.174 cpu_seconds=15.17 peak_rss_kib=4724 device_read_bytes=8192 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=24.543 cpu_seconds=24.53 peak_rss_kib=8062656 device_read_bytes=0 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=tar_to_lower_mkfs seconds=21.626 cpu_seconds=25.03 peak_rss_kib=6781840 device_read_bytes=69632 device_write_bytes=0 size_bytes=11568992256 allocated_bytes=11568992256 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=1070748
phase=check_lower_mkfs seconds=1.829 cpu_seconds=1.83 peak_rss_kib=6781848 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=6.334 cpu_seconds=6.33 peak_rss_kib=6782456 device_read_bytes=8192 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.273 cpu_seconds=1.27 peak_rss_kib=6782448 device_read_bytes=954368 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=484.603 cpu_seconds=484.94 peak_rss_kib=6782416 device_read_bytes=266240 device_write_bytes=0 stage_seconds=20.051 mke2fs_seconds=136.195 debugfs_seconds=318.596 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.354 cpu_seconds=1.35 peak_rss_kib=6782420 device_read_bytes=303104 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.661 cpu_seconds=9.65 peak_rss_kib=6782496 device_read_bytes=49152 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=4.045 cpu_seconds=4.05 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782496 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=4.094 cpu_seconds=4.09 peak_rss_kib=6782500 device_read_bytes=4096 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.707 cpu_seconds=3.71 peak_rss_kib=6782500 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=33.169 cpu_seconds=33.15 peak_rss_kib=6782448 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782460 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.081 cpu_seconds=0.08 peak_rss_kib=6782460 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
phase=image_to_erofs seconds=6.054 cpu_seconds=6.05 peak_rss_kib=6782468 device_read_bytes=8192 device_write_bytes=0 size_bytes=11588861952 allocated_bytes=11586859008 meta_bytes=189530112 inodes=2025337 xattrs=1954
phase=image_to_erofs_alone seconds=6.721 cpu_seconds=6.71 peak_rss_kib=739292 device_read_bytes=0 device_write_bytes=0 size_bytes=11588861952
phase=check_lower seconds=1.858 cpu_seconds=1.84 peak_rss_kib=6782468 device_read_bytes=147456 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=9.108 cpu_seconds=9.11 peak_rss_kib=6782468 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11586859008 hole_bytes_skipped=2002944 zero_bytes_skipped=0 data_bytes_written=11586859008 index_bytes_written=3166894 data_blobs=1382 index_nodes=22454 store_bytes_added=11590025902
phase=lower_on_empty_cache seconds=3.968 cpu_seconds=3.97 peak_rss_kib=6782468 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11586859008
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782468 device_read_bytes=0 device_write_bytes=0 job=0 size_bytes=17112760320 allocated_bytes=1220608
phase=job_upper seconds=0.001 cpu_seconds=0.00 peak_rss_kib=6782468 device_read_bytes=0 device_write_bytes=0 job=1 size_bytes=17112760320 allocated_bytes=1220608
```

### Raw Output (`--mkfs-erofs`, `files-1000`, volume run 1)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.022 cpu_seconds=0.00 peak_rss_kib=3236 device_read_bytes=57344 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.017 cpu_seconds=0.01 peak_rss_kib=10780 device_read_bytes=266240 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=tar_to_lower_mkfs seconds=0.036 cpu_seconds=0.01 peak_rss_kib=7952 device_read_bytes=53248 device_write_bytes=11739136 size_bytes=5914624 allocated_bytes=5914624 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10852
phase=check_lower_mkfs seconds=0.002 cpu_seconds=0.01 peak_rss_kib=7952 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.009 cpu_seconds=0.01 peak_rss_kib=11992 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.026 cpu_seconds=0.01 peak_rss_kib=11992 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.289 cpu_seconds=0.10 peak_rss_kib=12168 device_read_bytes=24576 device_write_bytes=12775424 stage_seconds=0.031 mke2fs_seconds=0.106 debugfs_seconds=0.106 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.009 cpu_seconds=0.01 peak_rss_kib=12172 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.012 cpu_seconds=0.01 peak_rss_kib=17168 device_read_bytes=0 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.016 cpu_seconds=0.00 peak_rss_kib=12176 device_read_bytes=0 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12176 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12176 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.004 cpu_seconds=0.00 peak_rss_kib=12176 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.145 cpu_seconds=0.15 peak_rss_kib=12176 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.022 cpu_seconds=0.01 peak_rss_kib=12176 device_read_bytes=4096 device_write_bytes=41603072 dirty_pages=1024
phase=job_capture seconds=0.015 cpu_seconds=0.01 peak_rss_kib=12184 device_read_bytes=4096 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.007 cpu_seconds=0.01 peak_rss_kib=12188 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=image_to_erofs_alone seconds=0.010 cpu_seconds=0.00 peak_rss_kib=7732 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456
phase=check_lower seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12188 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.012 cpu_seconds=0.01 peak_rss_kib=17972 device_read_bytes=0 device_write_bytes=5984256 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.015 cpu_seconds=0.00 peak_rss_kib=17972 device_read_bytes=4096 device_write_bytes=5931008 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17972 device_read_bytes=0 device_write_bytes=53248 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17972 device_read_bytes=0 device_write_bytes=53248 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (`--mkfs-erofs`, `files-1000`, volume run 2)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.013 cpu_seconds=0.00 peak_rss_kib=3312 device_read_bytes=0 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.010 cpu_seconds=0.01 peak_rss_kib=10784 device_read_bytes=0 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=tar_to_lower_mkfs seconds=0.029 cpu_seconds=0.01 peak_rss_kib=8004 device_read_bytes=0 device_write_bytes=11739136 size_bytes=5914624 allocated_bytes=5914624 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10884
phase=check_lower_mkfs seconds=0.005 cpu_seconds=0.00 peak_rss_kib=8004 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.008 cpu_seconds=0.00 peak_rss_kib=12048 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.025 cpu_seconds=0.02 peak_rss_kib=12048 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.270 cpu_seconds=0.11 peak_rss_kib=12196 device_read_bytes=8192 device_write_bytes=12730368 stage_seconds=0.024 mke2fs_seconds=0.081 debugfs_seconds=0.131 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.012 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.012 cpu_seconds=0.01 peak_rss_kib=17036 device_read_bytes=0 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.014 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=4096 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.01 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.140 cpu_seconds=0.14 peak_rss_kib=12200 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.025 cpu_seconds=0.00 peak_rss_kib=12200 device_read_bytes=4096 device_write_bytes=40050688 dirty_pages=1024
phase=job_capture seconds=0.010 cpu_seconds=0.01 peak_rss_kib=12204 device_read_bytes=0 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.009 cpu_seconds=0.00 peak_rss_kib=12208 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=image_to_erofs_alone seconds=0.009 cpu_seconds=0.00 peak_rss_kib=7740 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456
phase=check_lower seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12208 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.009 cpu_seconds=0.01 peak_rss_kib=17992 device_read_bytes=0 device_write_bytes=5984256 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.017 cpu_seconds=0.00 peak_rss_kib=17992 device_read_bytes=4096 device_write_bytes=5931008 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17992 device_read_bytes=0 device_write_bytes=53248 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=17992 device_read_bytes=0 device_write_bytes=53248 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (`--mkfs-erofs`, `files-1000`, volume run 3)

```text
corpus=files-1000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.014 cpu_seconds=0.00 peak_rss_kib=3344 device_read_bytes=0 device_write_bytes=3915776 files=1000 directories=46 symlinks=8 hard_link_names=2 file_bytes=3110500 tar_bytes=3912704 tar_sha256=b7178fbed03a8a11bdab0628a86944c8a883931d99ec835516343493e7432b19
phase=ingest seconds=0.012 cpu_seconds=0.01 peak_rss_kib=10820 device_read_bytes=0 device_write_bytes=3231744 inodes=1055 files=1000 logical_bytes=3110500 unique_blob_bytes=3110500 data_blobs=1 store_bytes=3227473 store_files=4
phase=tar_to_lower_mkfs seconds=0.028 cpu_seconds=0.01 peak_rss_kib=8040 device_read_bytes=0 device_write_bytes=11739136 size_bytes=5914624 allocated_bytes=5914624 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=10940
phase=check_lower_mkfs seconds=0.004 cpu_seconds=0.00 peak_rss_kib=8040 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.012 cpu_seconds=0.00 peak_rss_kib=12084 device_read_bytes=0 device_write_bytes=6324224 size_bytes=67108864 allocated_bytes=6324224 inodes=1055 xattrs=1
phase=check_native_disk seconds=0.019 cpu_seconds=0.01 peak_rss_kib=12084 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=0.322 cpu_seconds=0.11 peak_rss_kib=12232 device_read_bytes=0 device_write_bytes=12730368 stage_seconds=0.054 mke2fs_seconds=0.107 debugfs_seconds=0.131 min_size_bytes=13455360 size_bytes=67108864 allocated_bytes=11390976 inodes=1055 staged_bytes=3110500 xattrs=1
phase=check_disk seconds=0.009 cpu_seconds=0.01 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.011 cpu_seconds=0.01 peak_rss_kib=17212 device_read_bytes=0 device_write_bytes=6393856 data_bytes_read=11218944 hole_bytes_skipped=55889920 zero_bytes_skipped=4890624 data_bytes_written=6328320 index_bytes_written=2193 data_blobs=1 index_nodes=16 store_bytes_added=6330513
phase=base_on_empty_cache seconds=0.015 cpu_seconds=0.00 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=6328320 allocated_bytes=6332416
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=6328320 job=0 reflinked=false allocated_bytes=6328320
phase=job_copy seconds=0.002 cpu_seconds=0.00 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=6328320 job=1 reflinked=false allocated_bytes=6328320
phase=same_bytes seconds=0.144 cpu_seconds=0.15 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=0 disk_sha256=627b4be3aa10fe93ba265b7f656d6dd0012b151ff4a36de1894bfa1f1f2e3fa5
phase=job_writes seconds=0.020 cpu_seconds=0.01 peak_rss_kib=12236 device_read_bytes=0 device_write_bytes=40050688 dirty_pages=1024
phase=job_capture seconds=0.012 cpu_seconds=0.00 peak_rss_kib=12240 device_read_bytes=0 device_write_bytes=4730880 data_bytes_written=4194304 index_bytes_written=47008 subtrees_reused=0 store_bytes_added=4241312
phase=image_to_erofs seconds=0.004 cpu_seconds=0.00 peak_rss_kib=12244 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456 allocated_bytes=5931008 meta_bytes=110592 inodes=1055 xattrs=1
phase=image_to_erofs_alone seconds=0.006 cpu_seconds=0.00 peak_rss_kib=7764 device_read_bytes=0 device_write_bytes=5931008 size_bytes=6291456
phase=check_lower seconds=0.003 cpu_seconds=0.00 peak_rss_kib=12244 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.008 cpu_seconds=0.01 peak_rss_kib=18028 device_read_bytes=0 device_write_bytes=5984256 data_bytes_read=5931008 hole_bytes_skipped=360448 zero_bytes_skipped=0 data_bytes_written=5931008 index_bytes_written=1744 data_blobs=1 index_nodes=13 store_bytes_added=5932752
phase=lower_on_empty_cache seconds=0.015 cpu_seconds=0.00 peak_rss_kib=18028 device_read_bytes=8192 device_write_bytes=5931008 allocated_bytes=5931008
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18028 device_read_bytes=0 device_write_bytes=53248 job=0 size_bytes=67108864 allocated_bytes=53248
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=18028 device_read_bytes=0 device_write_bytes=53248 job=1 size_bytes=67108864 allocated_bytes=53248
```

### Raw Output (`--mkfs-erofs`, `files-50000`, volume run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.410 cpu_seconds=0.33 peak_rss_kib=3600 device_read_bytes=0 device_write_bytes=188583936 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.453 cpu_seconds=0.45 peak_rss_kib=202148 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=tar_to_lower_mkfs seconds=0.838 cpu_seconds=0.69 peak_rss_kib=173788 device_read_bytes=25165824 device_write_bytes=572125184 size_bytes=288210944 allocated_bytes=288210944 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=33888
phase=check_lower_mkfs seconds=0.051 cpu_seconds=0.04 peak_rss_kib=173788 device_read_bytes=69632 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.161 cpu_seconds=0.14 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.078 cpu_seconds=0.05 peak_rss_kib=173788 device_read_bytes=290816 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=18.291 cpu_seconds=12.54 peak_rss_kib=173788 device_read_bytes=757760 device_write_bytes=608342016 stage_seconds=1.941 mke2fs_seconds=5.707 debugfs_seconds=10.073 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.045 cpu_seconds=0.04 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.256 cpu_seconds=0.26 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=301232128 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.147 cpu_seconds=0.12 peak_rss_kib=173788 device_read_bytes=24576 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.630 cpu_seconds=0.16 peak_rss_kib=173788 device_read_bytes=266866688 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298835968
phase=job_copy seconds=0.117 cpu_seconds=0.11 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=1.749 cpu_seconds=1.00 peak_rss_kib=173788 device_read_bytes=280571904 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.046 cpu_seconds=0.03 peak_rss_kib=173788 device_read_bytes=45056 device_write_bytes=110022656 dirty_pages=1024
phase=job_capture seconds=0.028 cpu_seconds=0.03 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.720 cpu_seconds=0.17 peak_rss_kib=173788 device_read_bytes=137650176 device_write_bytes=288657408 size_bytes=289406976 allocated_bytes=288661504 meta_bytes=4747264 inodes=50674 xattrs=49
phase=image_to_erofs_alone seconds=0.153 cpu_seconds=0.14 peak_rss_kib=26404 device_read_bytes=0 device_write_bytes=288657408 size_bytes=289406976
phase=check_lower seconds=0.051 cpu_seconds=0.05 peak_rss_kib=173788 device_read_bytes=110592 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.234 cpu_seconds=0.23 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=290955264 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.140 cpu_seconds=0.12 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=288657408 allocated_bytes=288661504
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=94208 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173788 device_read_bytes=0 device_write_bytes=94208 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (`--mkfs-erofs`, `files-50000`, volume run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.348 cpu_seconds=0.33 peak_rss_kib=3680 device_read_bytes=0 device_write_bytes=188579840 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.456 cpu_seconds=0.46 peak_rss_kib=202168 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=tar_to_lower_mkfs seconds=0.619 cpu_seconds=0.68 peak_rss_kib=173808 device_read_bytes=6815744 device_write_bytes=572125184 size_bytes=288210944 allocated_bytes=288210944 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=35416
phase=check_lower_mkfs seconds=0.050 cpu_seconds=0.04 peak_rss_kib=173808 device_read_bytes=24576 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.148 cpu_seconds=0.15 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.080 cpu_seconds=0.05 peak_rss_kib=173808 device_read_bytes=339968 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=13.154 cpu_seconds=12.19 peak_rss_kib=173808 device_read_bytes=1163264 device_write_bytes=609374208 stage_seconds=0.966 mke2fs_seconds=3.649 debugfs_seconds=7.969 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.059 cpu_seconds=0.04 peak_rss_kib=173808 device_read_bytes=786432 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.532 cpu_seconds=0.27 peak_rss_kib=173808 device_read_bytes=102891520 device_write_bytes=301232128 data_bytes_read=315863040 hole_bytes_skipped=153899008 zero_bytes_skipped=17031168 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.153 cpu_seconds=0.12 peak_rss_kib=173808 device_read_bytes=16384 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.110 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.107 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.949 cpu_seconds=0.94 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.049 cpu_seconds=0.03 peak_rss_kib=173808 device_read_bytes=8192 device_write_bytes=73506816 dirty_pages=1024
phase=job_capture seconds=0.033 cpu_seconds=0.03 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.787 cpu_seconds=0.19 peak_rss_kib=173808 device_read_bytes=153362432 device_write_bytes=288657408 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=image_to_erofs_alone seconds=0.160 cpu_seconds=0.15 peak_rss_kib=26324 device_read_bytes=0 device_write_bytes=288657408 size_bytes=289406976
phase=check_lower seconds=0.048 cpu_seconds=0.05 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.235 cpu_seconds=0.23 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=290955264 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.129 cpu_seconds=0.10 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=288657408 allocated_bytes=288661504
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=94208 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=94208 job=1 size_bytes=469762048 allocated_bytes=94208
```

### Raw Output (`--mkfs-erofs`, `files-50000`, volume run 3)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.345 cpu_seconds=0.33 peak_rss_kib=3560 device_read_bytes=0 device_write_bytes=188579840 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.447 cpu_seconds=0.46 peak_rss_kib=201060 device_read_bytes=0 device_write_bytes=155459584 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=tar_to_lower_mkfs seconds=0.612 cpu_seconds=0.68 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=572125184 size_bytes=288210944 allocated_bytes=288210944 tool_version=mkfs.erofs_(erofs-utils)_1.9.4 tool_peak_rss_kib=35436
phase=check_lower_mkfs seconds=0.048 cpu_seconds=0.04 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 fsck_erofs=clean
phase=image_to_ext4_native seconds=0.148 cpu_seconds=0.15 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298602496 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.070 cpu_seconds=0.04 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=14.952 cpu_seconds=12.28 peak_rss_kib=173808 device_read_bytes=344064 device_write_bytes=607010816 stage_seconds=1.029 mke2fs_seconds=4.352 debugfs_seconds=8.921 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=316985344 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.044 cpu_seconds=0.03 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.244 cpu_seconds=0.24 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=301232128 data_bytes_read=299089920 hole_bytes_skipped=170672128 zero_bytes_skipped=258048 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.147 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=8192 device_write_bytes=298831872 allocated_bytes=298835968
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.103 cpu_seconds=0.10 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298831872 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.103 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=298831872 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.936 cpu_seconds=0.93 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.045 cpu_seconds=0.02 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=73506816 dirty_pages=1024
phase=job_capture seconds=0.028 cpu_seconds=0.03 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=7290880 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
phase=image_to_erofs seconds=0.132 cpu_seconds=0.13 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=288657408 size_bytes=289406976 allocated_bytes=288657408 meta_bytes=4747264 inodes=50674 xattrs=49
phase=image_to_erofs_alone seconds=0.144 cpu_seconds=0.14 peak_rss_kib=26352 device_read_bytes=0 device_write_bytes=288657408 size_bytes=289406976
phase=check_lower seconds=0.050 cpu_seconds=0.04 peak_rss_kib=173808 device_read_bytes=53248 device_write_bytes=0 fsck_erofs=clean
phase=lower_to_tree seconds=0.214 cpu_seconds=0.21 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=290955264 data_bytes_read=288657408 hole_bytes_skipped=749568 zero_bytes_skipped=0 data_bytes_written=288657408 index_bytes_written=79011 data_blobs=35 index_nodes=561 store_bytes_added=288736419
phase=lower_on_empty_cache seconds=0.137 cpu_seconds=0.11 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=288657408 allocated_bytes=288661504
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=94208 job=0 size_bytes=469762048 allocated_bytes=94208
phase=job_upper seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173808 device_read_bytes=0 device_write_bytes=94208 job=1 size_bytes=469762048 allocated_bytes=94208
```

## Image Ingest Keeps a Bounded Amount of File Content in Memory (`root_disk_control`, #2078)

Before this change the reader of imported layers (a rootfs tar, a `docker save` archive, an OCI layout) and of a host directory's regular files kept the bytes of every file of 64 MiB or less in memory until the last layer was read, and then packed the small ones and split the others: 8 GB resident for the two-million-file corpus (#2078). Now, in that reader:

- a file above the packing limit (64 KiB by default) is put into the store in `blob_cap` pieces as it is read;
- a packable file is kept in memory while the kept bytes are within `IngestOptions::small_file_memory_budget` (256 MiB by default), and past that is appended to one unlinked file under `IngestOptions::spool_dir` (the system's temporary directory by default; one that resolves inside a host directory being ingested is refused when the spool would be created there);
- at the end the surviving packable files are packed in the tree's order as before, read back from the spool where they are there, and a file's SHA-256 finds its duplicates where the bytes themselves did.

A build-context tar has a reader of its own and its packable files share the budget and the spool. A registry pull is not changed: it has its own reader, which still buffers a whole file of up to 64 MiB before splitting it, and packs layer by layer. The image is meant to be the same. This section is the benchmark of the control row before and after, for the `ingest` line: its time, its peak memory, and what the runs print of the store and of the disks built from it.

### Commands

```sh
cargo bench -q -p rvisor-image --bench root_disk_control -- <corpus> --work <dir> --jobs 2                 # before
cargo bench -q -p rvisor-image --bench root_disk_control -- <corpus> --work <dir> --jobs 2 --spool <dir>  # after
```

### Environment

- **Commits:** before `1f145dee` (`main`); after `685a02df` (`storage/ingest-memory`), which is `1f145dee` and this change. Two checkouts with a build directory each, on one host, one script: for each run of a corpus the "before" invocation and then the "after" one. They cannot share a binary.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Tools:** e2fsprogs 1.47.0 (`mke2fs`, `debugfs`, `e2fsck`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws x86_64`)
- **Storage (#2097):** the work directory (the tar, the store, the disks) on a memory file system (`tmpfs`, `--work` under `/dev/shm`); the spool on ext4 on a network block volume. No phase of any run read more than 1,236,992 bytes from a block device. The ingest phase was accounted no write to one except in the two "after" runs of `files-2000000`: 5,769,928,704 bytes each, the spool. That figure is `write_bytes` of `/proc/self/io`, charged when a page is dirtied; the spool is unlinked when it is created, and what of it reached the volume was not measured.
- **Order and load:** three pairs of `files-50000`, two of `payload`, two of `files-2000000`, fourteen invocations in 48 minutes. The host was shared; the 1-minute load average at the start of each invocation was between 6.84 and 19.30.

### Summary (seconds unless a unit is given, every run, in the order they ran)

**`files-50000`**

| | before 1 | after 1 | before 2 | after 2 | before 3 | after 3 |
|---|---|---|---|---|---|---|
| **ingest, wall** | 0.518 | 0.402 | 0.470 | 0.397 | 0.448 | 0.417 |
| ingest, CPU | 0.51 | 0.40 | 0.47 | 0.39 | 0.44 | 0.41 |
| **ingest, peak memory (KiB)** | 202,160 | 200,568 | 202,204 | 202,156 | 202,108 | 203,264 |
| ingest, write bytes accounted | 0 | 0 | 0 | 0 | 0 | 0 |
| peak memory printed by the next phase (KiB) | 173,800 | 172,636 | 173,844 | 173,880 | 173,748 | 173,880 |
| image to ext4, native writer, wall | 0.157 | 0.148 | 0.168 | 0.142 | 0.151 | 0.153 |

In all 6 runs: 50,674 inodes, 18 data blobs, 149,760,319 unique blob bytes, 155,419,715 bytes in the store, and the tool-built disk's SHA-256 `0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692`. The changed benchmark prints the image id: `81e5f62f0f285e684e351c65e01e8669bb4ffc1200e8dab804a3848cf3c51aae0d`.

**`payload`**

| | before 1 | after 1 | before 2 | after 2 |
|---|---|---|---|---|
| **ingest, wall** | 22.176 | 5.919 | 21.215 | 6.051 |
| ingest, CPU | 22.18 | 5.93 | 21.21 | 6.06 |
| **ingest, peak memory (KiB)** | 4,110,536 | 26,124 | 4,109,000 | 25,956 |
| ingest, write bytes accounted | 0 | 0 | 0 | 0 |
| peak memory printed by the next phase (KiB) | 1,983,456 | 26,124 | 1,983,376 | 25,988 |
| image to ext4, native writer, wall | 2.776 | 2.689 | 2.642 | 2.748 |

In all 4 runs: 2,070 inodes, 2,731 data blobs, 7,963,672,576 unique blob bytes, 7,964,010,489 bytes in the store, and the tool-built disk's SHA-256 `a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87`. The changed benchmark prints the image id: `811f86cba413d92f6337699637504da1bd962916e8e77621745abc0c3a541924f5`.

**`files-2000000`**

| | before 1 | after 1 | before 2 | after 2 |
|---|---|---|---|---|
| **ingest, wall** | 22.882 | 17.232 | 22.526 | 17.736 |
| ingest, CPU | 22.85 | 17.05 | 22.52 | 17.21 |
| **ingest, peak memory (KiB)** | 8,067,300 | 2,370,084 | 8,067,756 | 2,370,388 |
| ingest, write bytes accounted | 0 | 5,769,928,704 | 0 | 5,769,928,704 |
| peak memory printed by the next phase (KiB) | 6,782,276 | 1,575,816 | 6,782,176 | 1,577,468 |
| image to ext4, native writer, wall | 6.503 | 6.255 | 6.533 | 6.320 |

In all 4 runs: 2,025,337 inodes, 721 data blobs, 6,038,194,938 unique blob bytes, 6,264,419,305 bytes in the store, and the tool-built disk's SHA-256 `7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e`. The changed benchmark prints the image id: `812890bba1c5aa3a97ed839f417f54dbd4b2daabe528b28f8d33558d951274ddb4`.

### Reading

All fourteen invocations exited 0, `e2fsck` reported both ext4 disks of each clean, and the spool's directory was empty after each.

- **What the runs print of the image does not change.** For each corpus every run, before and after, prints the same count of inodes and of data blobs, the same unique blob bytes and store bytes, and the same SHA-256 of the ext4 disk the tools build from the image. `main`'s benchmark does not print the image id, so these runs do not compare it across the two commits. Two comparisons across the commits were made with code that is not committed and are claims: the implementer read these corpora's ids from `main` with a temporary patch, and the reviewer compared ids of small scratch images (packing and piece boundaries, hard links, duplicates, a replacement, a whiteout). A committed test compares image ids and the bytes of every blob the image references across budgets, on a two-layer image, at one commit. The equal store bytes say the stores are the same size; the benchmark does not list which blobs the image references. That nothing stored is left out of these images is by reading and not by these runs: the generator gives each regular file a path of its own and writes no replacement and no whiteout, and each ingest succeeded. A piece can become unreferenced when a later entry of the same layer or a later layer replaces or hides its file, or when an ingest fails.
- **`payload`: 4,014 and 4,013 MiB at peak before, 25.5 and 25.3 MiB after.** Its 2,000 files are one of 2 GiB, four of 512 MiB, 32 of 64 MiB, 256 of 4 MiB and 1,707 of 256 KiB: all above the packing limit, so none is kept, where before the 1,995 of 64 MiB or less were (3.4 GiB). Ingest took 22.176 and 21.215 s before and 5.919 and 6.051 s after, 0.27 and 0.29 of the paired run. The runs do not say which part of the old path the time was in.
- **`files-2000000`: 7,878 and 7,879 MiB at peak before, 2,315 MiB in both runs after**, 29% of before. Ingest took 22.88 and 22.53 s before and 17.23 and 17.74 s after, 0.75 and 0.79 of the paired run, with 5.77 GB of the corpus's 6.04 GB of file content written to the spool and read back. What is left is 1,198 bytes an inode for 2,025,337 inodes, and 1,066 with the 256 MiB budget taken off. The benchmark has no breakdown of that remainder. Examples of what is in it, not an account of it: buffers of file content (the read buffer and the packer handle up to one `blob_cap`, 8 MiB, of content each; the read-back buffer grows to the largest spooled file; the spool's writer holds 256 KiB until the spool is read back), the tree's nodes and names, a 32-byte key for each distinct non-empty packable content that survives, the extents and the encoded index.
- **`files-50000` fits the budget and its peak is unchanged**: 197.4 to 197.5 MiB before, 195.9 to 198.5 MiB after. Ingest took 0.518, 0.470 and 0.448 s before and 0.402, 0.397 and 0.417 s after: quicker in each pair, by 0.116, 0.073 and 0.031 s, where the three "before" runs are 0.070 s apart. So the direction is the same in three pairs and the size is not established.
- **What stays resident after ingest falls with it**: the next phase of the same process printed 6,623 MiB before and 1,539 and 1,540 MiB after for `files-2000000`, and 1,937 MiB before and 25 to 26 MiB after for `payload`. The native ext4 writer in that phase took 6.503 and 6.533 s before and 6.255 and 6.320 s after for `files-2000000`; for the other two corpora its times before and after overlap.

### What was decided

The change is taken: the packable content ingest keeps is bounded by the budget, and a larger file is not kept at all. Ingest's memory still grows with the number of inodes and names, and with a file's length by one slice record for each `blob_cap` of it. The two defaults are choices and not results. 256 MiB was the only budget run, and the spool was only on a network volume: both are open to a measurement that shows another value is better.

### Not measured

- Another budget; the spool on a memory file system (where it is memory again, outside the process) or on a local disk; a host under memory pressure.
- An image in which a later entry or a later layer replaces or removes large files. Such a file's pieces are now in the store before that entry is read, as they already were for files above 64 MiB, and can be left referenced by nothing when it is gone (a piece that another file or an earlier image also uses stays referenced); so can the pieces an import had stored before it failed.
- What the remaining 1,066 bytes an inode are, and what SHA-256 costs on the small-file path. The implementer's instrumented run, which is not committed, had it at 17% of the two-million-file ingest and 24% of the 50,000-file one.
- Ingest of a host directory (the same reader) and of a build-context tar (its own reader, the same budget and spool): covered by tests, not by this benchmark. arm64; macOS.

### Raw Output (ingest memory, `files-50000`, before run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.336 cpu_seconds=0.33 peak_rss_kib=3492 device_read_bytes=28672 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.518 cpu_seconds=0.51 peak_rss_kib=202160 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.157 cpu_seconds=0.15 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.055 cpu_seconds=0.02 peak_rss_kib=173800 device_read_bytes=1236992 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.329 cpu_seconds=11.33 peak_rss_kib=173800 device_read_bytes=135168 device_write_bytes=0 stage_seconds=0.494 mke2fs_seconds=3.121 debugfs_seconds=7.491 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.038 cpu_seconds=0.03 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.266 cpu_seconds=0.26 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.111 cpu_seconds=0.11 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.102 cpu_seconds=0.11 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.885 cpu_seconds=0.88 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173800 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ingest memory, `files-50000`, after run 1)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.339 cpu_seconds=0.33 peak_rss_kib=3580 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.402 cpu_seconds=0.40 peak_rss_kib=200568 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37 image_id=81e5f62f0f285e684e351c65e01e8669bb4ffc1200e8dab804a3848cf3c51aae0d
phase=image_to_ext4_native seconds=0.148 cpu_seconds=0.15 peak_rss_kib=172636 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.02 peak_rss_kib=173880 device_read_bytes=69632 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.349 cpu_seconds=11.36 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.490 mke2fs_seconds=3.120 debugfs_seconds=7.514 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.044 cpu_seconds=0.04 peak_rss_kib=173880 device_read_bytes=12288 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.227 cpu_seconds=0.23 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.108 cpu_seconds=0.11 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.100 cpu_seconds=0.10 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.101 cpu_seconds=0.10 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.881 cpu_seconds=0.88 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ingest memory, `files-50000`, before run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.347 cpu_seconds=0.34 peak_rss_kib=3512 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.470 cpu_seconds=0.47 peak_rss_kib=202204 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.168 cpu_seconds=0.17 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.038 cpu_seconds=0.04 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.506 cpu_seconds=11.51 peak_rss_kib=173844 device_read_bytes=16384 device_write_bytes=0 stage_seconds=0.523 mke2fs_seconds=3.147 debugfs_seconds=7.591 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.04 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.298 cpu_seconds=0.29 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.118 cpu_seconds=0.12 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.111 cpu_seconds=0.11 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.111 cpu_seconds=0.11 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.918 cpu_seconds=0.92 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.022 cpu_seconds=0.01 peak_rss_kib=173844 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ingest memory, `files-50000`, after run 2)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.337 cpu_seconds=0.33 peak_rss_kib=3644 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.397 cpu_seconds=0.39 peak_rss_kib=202156 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37 image_id=81e5f62f0f285e684e351c65e01e8669bb4ffc1200e8dab804a3848cf3c51aae0d
phase=image_to_ext4_native seconds=0.142 cpu_seconds=0.14 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.346 cpu_seconds=11.33 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.483 mke2fs_seconds=3.121 debugfs_seconds=7.518 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.235 cpu_seconds=0.23 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.118 cpu_seconds=0.12 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.114 cpu_seconds=0.11 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.113 cpu_seconds=0.11 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.894 cpu_seconds=0.90 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.017 cpu_seconds=0.02 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ingest memory, `files-50000`, before run 3)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.332 cpu_seconds=0.33 peak_rss_kib=3624 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.448 cpu_seconds=0.44 peak_rss_kib=202108 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37
phase=image_to_ext4_native seconds=0.151 cpu_seconds=0.14 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.038 cpu_seconds=0.03 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.352 cpu_seconds=11.34 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.494 mke2fs_seconds=3.170 debugfs_seconds=7.413 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.043 cpu_seconds=0.05 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.241 cpu_seconds=0.24 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.117 cpu_seconds=0.11 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.111 cpu_seconds=0.11 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.112 cpu_seconds=0.12 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.890 cpu_seconds=0.88 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.018 cpu_seconds=0.02 peak_rss_kib=173748 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ingest memory, `files-50000`, after run 3)

```text
corpus=files-50000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=0.345 cpu_seconds=0.34 peak_rss_kib=3644 device_read_bytes=0 device_write_bytes=0 files=50000 directories=358 symlinks=315 hard_link_names=98 file_bytes=149762908 tar_bytes=188578304 tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest seconds=0.417 cpu_seconds=0.41 peak_rss_kib=203264 device_read_bytes=0 device_write_bytes=0 inodes=50674 files=50000 logical_bytes=149762908 unique_blob_bytes=149760319 data_blobs=18 store_bytes=155419715 store_files=37 image_id=81e5f62f0f285e684e351c65e01e8669bb4ffc1200e8dab804a3848cf3c51aae0d
phase=image_to_ext4_native seconds=0.153 cpu_seconds=0.16 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 size_bytes=469762048 allocated_bytes=298602496 inodes=50674 xattrs=49
phase=check_native_disk seconds=0.039 cpu_seconds=0.03 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=11.379 cpu_seconds=11.37 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 stage_seconds=0.491 mke2fs_seconds=3.121 debugfs_seconds=7.543 min_size_bytes=356417536 size_bytes=469762048 allocated_bytes=298831872 inodes=50674 staged_bytes=149762908 xattrs=49
phase=check_disk seconds=0.039 cpu_seconds=0.04 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=0.228 cpu_seconds=0.23 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 data_bytes_read=298831872 hole_bytes_skipped=170930176 zero_bytes_skipped=0 data_bytes_written=298831872 index_bytes_written=84541 data_blobs=36 index_nodes=586 store_bytes_added=298916413
phase=base_on_empty_cache seconds=0.110 cpu_seconds=0.11 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 allocated_bytes=298831872
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=0.105 cpu_seconds=0.10 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=298831872
phase=job_copy seconds=0.102 cpu_seconds=0.11 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=298831872
phase=same_bytes seconds=0.884 cpu_seconds=0.88 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 disk_sha256=0383047aaf6a2c25249a60af4ebe11cddc9aee4d9a21cfa6a91481dff8a99692
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.017 cpu_seconds=0.02 peak_rss_kib=173880 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=167027 subtrees_reused=97 store_bytes_added=4361331
```

### Raw Output (ingest memory, `payload`, before run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.297 cpu_seconds=16.28 peak_rss_kib=3412 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=22.176 cpu_seconds=22.18 peak_rss_kib=4110536 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.776 cpu_seconds=2.78 peak_rss_kib=1983456 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.492 cpu_seconds=4.46 peak_rss_kib=1983584 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.493 cpu_seconds=34.53 peak_rss_kib=1983732 device_read_bytes=0 device_write_bytes=0 stage_seconds=2.855 mke2fs_seconds=31.188 debugfs_seconds=0.107 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.518 cpu_seconds=4.47 peak_rss_kib=1983736 device_read_bytes=0 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.606 cpu_seconds=4.60 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.031 cpu_seconds=2.03 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.940 cpu_seconds=1.94 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.233 cpu_seconds=2.23 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.724 cpu_seconds=20.72 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1986752 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.057 cpu_seconds=0.05 peak_rss_kib=1986804 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (ingest memory, `payload`, after run 1)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.637 cpu_seconds=16.62 peak_rss_kib=3428 device_read_bytes=0 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=5.919 cpu_seconds=5.93 peak_rss_kib=26124 device_read_bytes=0 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988 image_id=811f86cba413d92f6337699637504da1bd962916e8e77621745abc0c3a541924f5
phase=image_to_ext4_native seconds=2.689 cpu_seconds=2.68 peak_rss_kib=26124 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.500 cpu_seconds=4.47 peak_rss_kib=26252 device_read_bytes=172032 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=35.145 cpu_seconds=35.16 peak_rss_kib=25928 device_read_bytes=798720 device_write_bytes=0 stage_seconds=2.673 mke2fs_seconds=31.993 debugfs_seconds=0.107 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.469 cpu_seconds=4.44 peak_rss_kib=25972 device_read_bytes=389120 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.587 cpu_seconds=4.58 peak_rss_kib=26172 device_read_bytes=163840 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.040 cpu_seconds=2.04 peak_rss_kib=26172 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=26172 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.904 cpu_seconds=1.91 peak_rss_kib=26172 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.872 cpu_seconds=1.87 peak_rss_kib=26172 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.601 cpu_seconds=20.59 peak_rss_kib=25864 device_read_bytes=397312 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=25900 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.055 cpu_seconds=0.05 peak_rss_kib=25984 device_read_bytes=36864 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (ingest memory, `payload`, before run 2)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.308 cpu_seconds=16.29 peak_rss_kib=3272 device_read_bytes=28672 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=21.215 cpu_seconds=21.21 peak_rss_kib=4109000 device_read_bytes=4096 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988
phase=image_to_ext4_native seconds=2.642 cpu_seconds=2.63 peak_rss_kib=1983376 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.518 cpu_seconds=4.50 peak_rss_kib=1983504 device_read_bytes=364544 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=34.491 cpu_seconds=34.48 peak_rss_kib=1983408 device_read_bytes=1073152 device_write_bytes=0 stage_seconds=2.658 mke2fs_seconds=31.351 debugfs_seconds=0.109 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.461 cpu_seconds=4.41 peak_rss_kib=1983452 device_read_bytes=409600 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=4.779 cpu_seconds=4.77 peak_rss_kib=1986600 device_read_bytes=16384 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.045 cpu_seconds=2.04 peak_rss_kib=1986600 device_read_bytes=0 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1986600 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=1.872 cpu_seconds=1.87 peak_rss_kib=1986600 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=1.873 cpu_seconds=1.87 peak_rss_kib=1986600 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=20.656 cpu_seconds=20.65 peak_rss_kib=1986600 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1986600 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.054 cpu_seconds=0.05 peak_rss_kib=1986652 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (ingest memory, `payload`, after run 2)

```text
corpus=payload seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=16.589 cpu_seconds=16.57 peak_rss_kib=3260 device_read_bytes=45056 device_write_bytes=0 files=2000 directories=53 symlinks=16 hard_link_names=4 file_bytes=7963672576 tar_bytes=7964748288 tar_sha256=ca3a08073c684b01ac60a7f1fb73d341623f79bc0317326b3028536513a5e789
phase=ingest seconds=6.051 cpu_seconds=6.06 peak_rss_kib=25956 device_read_bytes=135168 device_write_bytes=0 inodes=2070 files=2000 logical_bytes=7963672576 unique_blob_bytes=7963672576 data_blobs=2731 store_bytes=7964010489 store_files=2988 image_id=811f86cba413d92f6337699637504da1bd962916e8e77621745abc0c3a541924f5
phase=image_to_ext4_native seconds=2.748 cpu_seconds=2.74 peak_rss_kib=25988 device_read_bytes=0 device_write_bytes=0 size_bytes=11341398016 allocated_bytes=6086373376 inodes=2070 xattrs=2
phase=check_native_disk seconds=2.838 cpu_seconds=5.02 peak_rss_kib=26116 device_read_bytes=8192 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=35.390 cpu_seconds=35.38 peak_rss_kib=25956 device_read_bytes=241664 device_write_bytes=0 stage_seconds=2.767 mke2fs_seconds=32.127 debugfs_seconds=0.107 min_size_bytes=9072574464 size_bytes=11341398016 allocated_bytes=6090088448 inodes=2070 staged_bytes=7963672576 xattrs=2
phase=check_disk seconds=2.631 cpu_seconds=4.62 peak_rss_kib=25960 device_read_bytes=360448 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=5.156 cpu_seconds=5.14 peak_rss_kib=26084 device_read_bytes=49152 device_write_bytes=0 data_bytes_read=6090088448 hole_bytes_skipped=5251309568 zero_bytes_skipped=0 data_bytes_written=6090088448 index_bytes_written=1712529 data_blobs=726 index_nodes=11834 store_bytes_added=6091800977
phase=base_on_empty_cache seconds=2.285 cpu_seconds=2.28 peak_rss_kib=26088 device_read_bytes=4096 device_write_bytes=0 allocated_bytes=6090088448
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=26088 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=2.086 cpu_seconds=2.08 peak_rss_kib=26088 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=6090088448
phase=job_copy seconds=2.088 cpu_seconds=2.09 peak_rss_kib=26104 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=6090088448
phase=same_bytes seconds=21.265 cpu_seconds=21.26 peak_rss_kib=26112 device_read_bytes=0 device_write_bytes=0 disk_sha256=a47e0cd24d905ed549c38fbec239154a3291a541492956d8d11434cc3bedbb87
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=26112 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.057 cpu_seconds=0.05 peak_rss_kib=26112 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=678423 subtrees_reused=11090 store_bytes_added=4872727
```

### Raw Output (ingest memory, `files-2000000`, before run 1)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.568 cpu_seconds=13.55 peak_rss_kib=4756 device_read_bytes=28672 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=22.882 cpu_seconds=22.85 peak_rss_kib=8067300 device_read_bytes=4096 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=6.503 cpu_seconds=6.49 peak_rss_kib=6782276 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.266 cpu_seconds=1.25 peak_rss_kib=6782404 device_read_bytes=143360 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=488.010 cpu_seconds=488.12 peak_rss_kib=6782496 device_read_bytes=40960 device_write_bytes=0 stage_seconds=21.249 mke2fs_seconds=136.370 debugfs_seconds=321.605 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.320 cpu_seconds=1.30 peak_rss_kib=6782508 device_read_bytes=372736 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.339 cpu_seconds=9.33 peak_rss_kib=6782508 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=3.997 cpu_seconds=3.99 peak_rss_kib=6782508 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782508 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.793 cpu_seconds=3.79 peak_rss_kib=6782508 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.768 cpu_seconds=3.77 peak_rss_kib=6782492 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=33.039 cpu_seconds=33.01 peak_rss_kib=6782492 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.01 peak_rss_kib=6782492 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.076 cpu_seconds=0.07 peak_rss_kib=6782492 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

### Raw Output (ingest memory, `files-2000000`, after run 1)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.702 cpu_seconds=13.69 peak_rss_kib=4660 device_read_bytes=53248 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=17.232 cpu_seconds=17.05 peak_rss_kib=2370084 device_read_bytes=131072 device_write_bytes=5769928704 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964 image_id=812890bba1c5aa3a97ed839f417f54dbd4b2daabe528b28f8d33558d951274ddb4
phase=image_to_ext4_native seconds=6.255 cpu_seconds=6.25 peak_rss_kib=1575816 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.253 cpu_seconds=1.24 peak_rss_kib=1072756 device_read_bytes=110592 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=482.490 cpu_seconds=482.66 peak_rss_kib=1072908 device_read_bytes=24576 device_write_bytes=0 stage_seconds=19.726 mke2fs_seconds=136.758 debugfs_seconds=317.147 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.310 cpu_seconds=1.31 peak_rss_kib=1072912 device_read_bytes=16384 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.545 cpu_seconds=9.55 peak_rss_kib=1072912 device_read_bytes=0 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=3.950 cpu_seconds=3.94 peak_rss_kib=1072912 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1072912 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.725 cpu_seconds=3.72 peak_rss_kib=1072912 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.713 cpu_seconds=3.71 peak_rss_kib=1072856 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=32.751 cpu_seconds=32.75 peak_rss_kib=1072736 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1072736 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.076 cpu_seconds=0.07 peak_rss_kib=1072736 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

### Raw Output (ingest memory, `files-2000000`, before run 2)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.609 cpu_seconds=13.59 peak_rss_kib=4640 device_read_bytes=28672 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=22.526 cpu_seconds=22.52 peak_rss_kib=8067756 device_read_bytes=131072 device_write_bytes=0 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964
phase=image_to_ext4_native seconds=6.533 cpu_seconds=6.53 peak_rss_kib=6782176 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.260 cpu_seconds=1.24 peak_rss_kib=6782316 device_read_bytes=28672 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=482.353 cpu_seconds=482.80 peak_rss_kib=6782156 device_read_bytes=598016 device_write_bytes=0 stage_seconds=20.445 mke2fs_seconds=135.396 debugfs_seconds=317.651 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.305 cpu_seconds=1.30 peak_rss_kib=6782160 device_read_bytes=516096 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=8.925 cpu_seconds=8.92 peak_rss_kib=6782332 device_read_bytes=139264 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=3.947 cpu_seconds=3.94 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.658 cpu_seconds=3.66 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.648 cpu_seconds=3.65 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=31.918 cpu_seconds=31.91 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.084 cpu_seconds=0.09 peak_rss_kib=6782332 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

### Raw Output (ingest memory, `files-2000000`, after run 2)

```text
corpus=files-2000000 seed=1971 jobs=2 mke2fs=/usr/sbin/mke2fs debugfs=/usr/sbin/debugfs
phase=corpus_tar seconds=13.797 cpu_seconds=13.78 peak_rss_kib=4608 device_read_bytes=45056 device_write_bytes=0 files=2000000 directories=12787 symlinks=12549 hard_link_names=3907 file_bytes=6038363176 tar_bytes=7589968896 tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest seconds=17.736 cpu_seconds=17.21 peak_rss_kib=2370388 device_read_bytes=135168 device_write_bytes=5769928704 inodes=2025337 files=2000000 logical_bytes=6038363176 unique_blob_bytes=6038194938 data_blobs=721 store_bytes=6264419305 store_files=964 image_id=812890bba1c5aa3a97ed839f417f54dbd4b2daabe528b28f8d33558d951274ddb4
phase=image_to_ext4_native seconds=6.320 cpu_seconds=6.32 peak_rss_kib=1577468 device_read_bytes=0 device_write_bytes=0 size_bytes=17112760320 allocated_bytes=11976069120 inodes=2025337 xattrs=1954
phase=check_native_disk seconds=1.268 cpu_seconds=1.25 peak_rss_kib=1072700 device_read_bytes=806912 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=image_to_ext4 seconds=482.554 cpu_seconds=482.82 peak_rss_kib=1072172 device_read_bytes=978944 device_write_bytes=0 stage_seconds=19.868 mke2fs_seconds=135.102 debugfs_seconds=317.950 min_size_bytes=13673607168 size_bytes=17112760320 allocated_bytes=11979878400 inodes=2025337 staged_bytes=6038363176 xattrs=1954
phase=check_disk seconds=1.336 cpu_seconds=1.32 peak_rss_kib=1072340 device_read_bytes=823296 device_write_bytes=0 e2fsck=clean first_middle_last=match
phase=disk_to_tree seconds=9.266 cpu_seconds=9.24 peak_rss_kib=1072640 device_read_bytes=167936 device_write_bytes=0 data_bytes_read=11979878400 hole_bytes_skipped=5132881920 zero_bytes_skipped=0 data_bytes_written=11979878400 index_bytes_written=3316419 data_blobs=1429 index_nodes=23236 store_bytes_added=11983194819
phase=base_on_empty_cache seconds=4.025 cpu_seconds=4.02 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 allocated_bytes=11979878400
phase=base_cached seconds=0.000 cpu_seconds=0.00 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 
phase=job_copy seconds=3.822 cpu_seconds=3.82 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 job=0 reflinked=false allocated_bytes=11979878400
phase=job_copy seconds=3.831 cpu_seconds=3.83 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 job=1 reflinked=false allocated_bytes=11979878400
phase=same_bytes seconds=32.446 cpu_seconds=32.41 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 disk_sha256=7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e
phase=job_writes seconds=0.002 cpu_seconds=0.00 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 dirty_pages=1024
phase=job_capture seconds=0.081 cpu_seconds=0.08 peak_rss_kib=1072640 device_read_bytes=0 device_write_bytes=0 data_bytes_written=4194304 index_bytes_written=1160003 subtrees_reused=22147 store_bytes_added=5354307
```

## Build-context commit layouts and the cost of reading the resulting RVIM (#1804)

The digest transport uploads missing files under their per-file content ids. This comparison varies the receiver’s commit layout. The HTTP and tar paths continue to use the existing layout. The two-machine transport baseline is in [the context upload record](../rvisor-bench/BENCHMARKS.md#build-context-upload-one-tar-stream-against-per-file-digests-client-and-receiver-on-two-machines-context_uploadrunpy).

### What can reference an upload

An RVIM extent names a Data entry in the index envelope’s references. Its file offset is a `u64`. Its blob offset and nonzero length are byte counts whose sum must fit in `u32`. RVIM requires no page or leaf alignment. An uploaded nonempty file up to the 256 MiB frame limit fits in one extent starting at zero. An empty file needs no extent. Both the uploader and the packer use `hash_data`, the Data-class `Sha256Leaf` id with 64 KiB verification leaves. The 8 MiB cap is an ingest writer option. [RVIM validation](src/format.rs) · [digest upload](src/context_upload.rs) · [blob hashing](../rvisor-blob/src/hash.rs)

`ImageReader::read_file` issues a serial range request for each overlapping extent, for the exact file bytes. A shared pack still costs a request for each file read this way. The worker pager has a different read path. It rounds cache fills to units from byte zero of the blob (8 MiB by default, a multiple of the verification leaf size), clips the tail and tracks presence by unit. A 256 MiB blob spans 32 default units. For a raw blob without a leaf manifest, cold verified metadata discovery can fetch the entire blob to derive its manifest. The default per-job pin accounting charges the full blob. The pager’s `PutMemfd` upload limit applies to that endpoint. The read rows below exercise `ImageReader`. [Image reader](src/reader.rs) · [pager cache](../rvisor-worker-pager/src/cache.rs) · [daemon defaults](../rvisor-worker-pager/src/daemon.rs)

### Layouts and memory during digest commit

Every layout uses the same `missing` and `put_files`. A HEAD of each distinct uploaded Data id answers `missing`. The receiver verifies file lengths and existence before publishing an image. All retain manifest, path, inode and extent metadata proportional to the tree. These bounds describe file **content** held in addition to that metadata. The separate tar ingest continues to use its small-content budget and anonymous overflow file.

| Layout | What a cold upload stores, what commit does, and resident file content |
|---|---|
| P | Stores uploaded files, cap-sized path-order packs and the image index. Commit reads each distinct packable file and reads files above the cap by range to produce fixed-size chunks. Files above the pack threshold through the cap already use the uploaded id. Recommit repeats this work. At most an active pack plus one small file or one cap-sized input chunk is live. |
| A | Stores uploaded files and the index. Commit turns every nonempty file into a slice of its upload. It rebuilds the index and looks up referenced blob sizes for ingest statistics. It reads no file content and holds none. |
| B-dir | Stores uploads, small-file packs per immediate parent directory, ordinary large-file chunks and the index. On a miss it reads small files in path order within one directory at a time, then uses P’s large-file handling. It deduplicates within each group and holds one pack plus one small input, or one large-file chunk while splitting. |
| B-prefix | As B-dir, grouping by the first byte of the file content digest (256 possible groups). An edit may affect both the old and new groups. Cap-sized packing within a group can produce multiple packs. Its content memory bound is the same as B-dir’s. |
| H-dir | Stores uploads, B-dir packs and the index. Above the pack threshold the image references each upload directly. On a miss it reads small files only, one group at a time, and holds one pack plus one small input. |

Both B layouts and H keep up to 64 distinct manifest mappings in receiver memory, each from a successful commit. They leave in the order they were inserted; a hit does not move its entry, so a manifest committed often is dropped as early as one committed once. The key covers sorted paths, kinds, modes, whole-second mtimes, lengths, digests and link targets. Each mapping holds a digest, an image id and ingest statistics. A hit checks the uploaded blobs, fetches the verified index and checks the existence of derived data blobs. A missing index or pack is rebuilt. The hit reads index bytes and zero file bytes. Restarting the receiver discards the memo.

### Method

`cargo bench -p rvisor-image --bench context_layout` runs the full trees at all three delays. The recorded invocation used the following arguments.

```sh
nice -n 19 timeout 90m cargo bench -p rvisor-image --bench context_layout -- --scale 0.002 --full-zero
```

The tree of commit `8cf9ca1a`, which is `main` at `2b6bbf91` plus this benchmark and the layouts: the run was made before that commit existed, and its five files were compared with the measured copy by SHA-256 afterwards. Rust 1.100.0 (`0ef1bc386 2026-11-09`), optimized bench profile. Shared 192-vCPU x86-64 cloud VM, Intel Xeon 6975P-C with two threads per core, 371.7 GiB RAM, Ubuntu 24.04.5 LTS and Linux 7.0.0-1017-aws. All sources, edited files and `LocalDirStore` blobs reside in a fresh temporary directory on the host’s memory file system under `/dev/shm`, removed on drop. The shell used `CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0` and a 65,536 soft file descriptor limit.

Full scale uses the seed-1 file size distributions and directory layout from the two-machine harness, with generated repeating text and deterministic pseudorandom binary bytes. It has 20,000 text files (1–8 KiB) on small, and 2,000 text files plus 40 binary files (4–64 MiB) on mixed. Scale 0.002 has 40 text files on small and four text files plus one full-sized binary on mixed. It retains multiple directory groups. The full-size supplement measures zero added latency. At the other delays the smaller population keeps actual per-request sleeps practical. File sizes match the seed-1 distributions exactly. The text and binary generators produce different bytes from the transport harness. Both mixed samples retain an above-cap binary. Manifest modes are 0644 for files and 0755 for directories. The two manifest mtimes are 1 and 2 seconds.

Each candidate starts with a fresh store and memo for each repetition, tree and latency. Candidate order rotates over three repetitions. The scenarios run in sequence on that store. The unchanged manifest reverses submission order. The small edit flips one byte of one text file. The mtimes scenario changes every explicitly submitted timestamp and preserves that edit. The middle edit then flips one byte in the middle of one binary file. All uploads scan and hash the source files, call `missing`, stream the requested frames through `put_files` and commit. Whole-upload process CPU and wall time include the scan and all three library calls. Separate clocks measure commit alone. Each scenario verifies the bytes of every image file against its source outside the timed interval. Fresh uploads reverse frame and manifest order on alternating repetitions and must reproduce every image id.

The store wrapper sleeps once per primitive call at 1 or 20 ms, and calls through immediately at zero. The 0/1/20 ms rows model local, same-zone and object-store request overhead on the same tmpfs backend. Calls are serial, including range reads. HEAD counts include the uploader’s duplicate checks and the finalizer’s statistics. Bytes count payloads crossing the store interface, including index bytes. The upload checks its new-byte accounting against PUT payloads. The four read operations each load and verify the index afresh after cold commit, then read each complete file into memory one at a time, read one complete small or large file, or traverse all directory entries. The underlying tmpfs page cache and the local store’s descriptor cache are shared by the four operations. Source I/O, correctness checks outside the timer and filesystem allocation overhead add no store requests.

These rows cover a single process and its own concurrency. They do not measure a real object store, network transfer, pager cache hits, disk latency, arm64, full tree timings at the two injected delays or a complete Dockerfile build.

The invocation measured 960 rows and produced 320 summaries. The benchmark took 465.628 s including corpus generation and verification. The one-minute load average was 15.35 at the start and 10.84 at the end. Cargo reported 1.61 s for the optimized build before timing began.

### Upload and unchanged commit at zero added latency

Byte columns are new store payload bytes for the whole upload. Unchanged commit read B includes both file and index bytes. Timings throughout the tables are medians with [minimum–maximum] over three runs. A single value means all three agree in the underlying integer units. The complete tables below also give commit and whole-upload CPU, wall, operation counts and bytes at every delay.

| Tree | Layout | Cold B | Small edit B | Mtimes B | Middle edit B | Unchanged commit CPU ms | Unchanged commit wall ms | Unchanged commit read B |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| small-full | P | 166,003,045 | 10,703,700 | 2,312,579 | — | 139.87 [138.59–143.43] | 139.87 [138.59–143.45] | 81,845,233 |
| small-full | A | 84,817,482 | 2,975,309 | 2,972,249 | — | 63.33 [61.68–64.79] | 63.33 [61.68–64.79] | 0 |
| small-full | B-dir | 166,015,255 | 2,557,888 | 2,324,789 | — | 39.17 [38.97–39.72] | 39.17 [38.97–39.72] | 2,324,789 |
| small-full | B-prefix | 166,011,163 | 2,922,349 | 2,320,697 | — | 38.15 [35.90–39.85] | 38.16 [35.90–39.85] | 2,320,697 |
| small-full | H-dir | 166,015,255 | 2,557,888 | 2,324,789 | — | 39.88 [37.41–40.23] | 39.88 [37.42–40.23] | 2,324,789 |
| mixed-full | P | 2,304,229,023 | 8,498,807 | 244,180 | 19,537,565 | 547.23 [525.97–550.40] | 547.25 [525.97–550.40] | 1,145,420,170 |
| mixed-full | A | 1,158,868,208 | 307,356 | 303,535 | 11,208,312 | 7.28 [7.13–7.29] | 7.28 [7.13–7.30] | 0 |
| mixed-full | B-dir | 2,304,230,277 | 461,651 | 245,434 | 19,538,819 | 4.27 [4.24–4.29] | 4.27 [4.25–4.29] | 245,434 |
| mixed-full | B-prefix | 2,304,237,438 | 298,164 | 252,595 | 19,545,980 | 4.56 [4.47–4.61] | 4.56 [4.47–4.61] | 252,595 |
| mixed-full | H-dir | 1,167,054,301 | 455,039 | 238,822 | 11,143,599 | 3.92 [3.81–4.00] | 3.93 [3.82–4.01] | 238,822 |
| small | P | 339,808 | 175,491 | 5,054 | — | 0.34 [0.27–0.37] | 0.34 [0.27–0.37] | 167,377 |
| small | A | 173,718 | 9,401 | 6,341 | — | 0.12 [0.12–0.13] | 0.12 [0.12–0.13] | 0 |
| small | B-dir | 339,841 | 83,247 | 5,087 | — | 0.06 [0.06–0.07] | 0.06 [0.06–0.07] | 5,087 |
| small | B-prefix | 198,319 | 9,302 | 6,242 | — | 0.06 [0.06–0.07] | 0.06 [0.06–0.07] | 6,242 |
| small | H-dir | 339,841 | 83,247 | 5,087 | — | 0.06 [0.06–0.07] | 0.06 [0.06–0.07] | 5,087 |
| mixed | P | 21,837,198 | 18,310 | 1,334 | 19,294,719 | 4.46 [4.38–4.79] | 4.46 [4.38–4.79] | 10,917,932 |
| mixed | A | 10,919,308 | 5,197 | 1,376 | 10,906,153 | 0.04 [0.04–0.04] | 0.04 [0.04–0.04] | 0 |
| mixed | B-dir | 21,824,142 | 5,254 | 1,433 | 19,294,818 | 0.03 [0.03–0.03] | 0.03 [0.03–0.03] | 1,433 |
| mixed | B-prefix | 21,824,142 | 5,254 | 1,433 | 19,294,818 | 0.03 [0.03–0.03] | 0.03 [0.03–0.03] | 1,433 |
| mixed | H-dir | 10,919,308 | 5,197 | 1,376 | 10,906,153 | 0.02 [0.02–0.03] | 0.02 [0.02–0.02] | 1,376 |

### ImageReader costs

Each read includes its own index GET. Listing walks all directories. A dash means the small tree has no large file.

| Tree | Layout | Delay ms | Whole ms | One small ms | One large ms | List ms | Requests (whole / small / large / list) | Whole fetched B |
|---|---|---:|---:|---:|---:|---:|---|---:|
| small-full | P | 0 | 36.73 [36.00–37.11] | 1.78 [1.75–1.79] | — | 1.79 [1.78–1.82] | 20,001 / 2 / — / 1 | 84,157,812 |
| small-full | A | 0 | 78.38 [75.67–80.24] | 2.25 [2.22–2.30] | — | 2.24 [2.22–2.30] | 20,001 / 2 / — / 1 | 84,817,482 |
| small-full | B-dir | 0 | 78.10 [77.17–78.17] | 1.88 [1.86–1.91] | — | 1.85 [1.80–1.86] | 20,001 / 2 / — / 1 | 84,170,022 |
| small-full | B-prefix | 0 | 69.35 [67.86–69.94] | 1.79 [1.76–1.82] | — | 1.81 [1.81–1.81] | 20,001 / 2 / — / 1 | 84,165,930 |
| small-full | H-dir | 0 | 77.37 [76.14–79.25] | 1.81 [1.80–1.85] | — | 1.82 [1.77–1.84] | 20,001 / 2 / — / 1 | 84,170,022 |
| mixed-full | P | 0 | 413.13 [403.01–519.30] | 0.31 [0.30–0.32] | 3.24 [3.23–3.60] | 0.29 [0.28–0.30] | 2,157 / 2 / 3 / 1 | 1,158,808,853 |
| mixed-full | A | 0 | 732.10 [697.34–737.87] | 0.39 [0.38–0.40] | 3.52 [3.43–3.60] | 0.35 [0.35–0.36] | 2,041 / 2 / 2 / 1 | 1,158,868,208 |
| mixed-full | B-dir | 0 | 402.83 [393.71–403.61] | 0.30 [0.30–0.32] | 3.38 [3.27–3.47] | 0.28 [0.28–0.29] | 2,157 / 2 / 3 / 1 | 1,158,810,107 |
| mixed-full | B-prefix | 0 | 407.81 [400.16–412.29] | 0.31 [0.30–0.32] | 3.38 [3.25–3.47] | 0.30 [0.29–0.31] | 2,157 / 2 / 3 / 1 | 1,158,817,268 |
| mixed-full | H-dir | 0 | 706.81 [694.94–716.54] | 0.32 [0.31–0.34] | 3.51 [3.50–3.53] | 0.31 [0.30–0.32] | 2,041 / 2 / 2 / 1 | 1,158,803,495 |
| small | P | 0 | 0.05 [0.05–0.08] | 0.01 [0.01–0.01] | — | 0.01 | 41 / 2 / — / 1 | 172,431 |
| small | P | 1 | 43.81 [43.78–43.98] | 2.16 [2.16–2.17] | — | 1.08 [1.08–1.08] | 41 / 2 / — / 1 | 172,431 |
| small | P | 20 | 824.68 [824.18–825.23] | 40.26 [40.20–40.42] | — | 20.13 [20.12–20.15] | 41 / 2 / — / 1 | 172,431 |
| small | A | 0 | 0.11 [0.11–0.12] | 0.01 [0.01–0.01] | — | 0.01 [0.01–0.02] | 41 / 2 / — / 1 | 173,718 |
| small | A | 1 | 43.86 [43.76–44.07] | 2.16 [2.16–2.19] | — | 1.08 [1.08–1.10] | 41 / 2 / — / 1 | 173,718 |
| small | A | 20 | 825.52 [824.35–825.73] | 40.24 [40.22–40.27] | — | 20.13 [20.13–20.14] | 41 / 2 / — / 1 | 173,718 |
| small | B-dir | 0 | 0.06 [0.05–0.06] | 0.01 [0.01–0.01] | — | 0.01 | 41 / 2 / — / 1 | 172,464 |
| small | B-dir | 1 | 43.70 [43.63–43.77] | 2.16 [2.14–2.17] | — | 1.08 [1.07–1.08] | 41 / 2 / — / 1 | 172,464 |
| small | B-dir | 20 | 824.36 [824.03–824.72] | 40.23 [40.20–40.37] | — | 20.12 [20.12–20.13] | 41 / 2 / — / 1 | 172,464 |
| small | B-prefix | 0 | 0.10 [0.10–0.11] | 0.01 | — | 0.01 | 41 / 2 / — / 1 | 173,619 |
| small | B-prefix | 1 | 44.23 [43.79–44.34] | 2.15 [2.14–2.15] | — | 1.08 [1.07–1.08] | 41 / 2 / — / 1 | 173,619 |
| small | B-prefix | 20 | 825.20 [824.99–825.27] | 40.22 [40.18–40.26] | — | 20.13 [20.10–20.14] | 41 / 2 / — / 1 | 173,619 |
| small | H-dir | 0 | 0.05 [0.05–0.05] | 0.01 [0.01–0.01] | — | 0.01 | 41 / 2 / — / 1 | 172,464 |
| small | H-dir | 1 | 44.00 [43.73–44.97] | 2.16 [2.12–2.17] | — | 1.08 [1.08–1.10] | 41 / 2 / — / 1 | 172,464 |
| small | H-dir | 20 | 824.58 [824.43–824.58] | 40.30 [40.22–40.32] | — | 20.16 [20.14–20.17] | 41 / 2 / — / 1 | 172,464 |
| mixed | P | 0 | 2.86 [2.52–5.53] | 0.02 [0.02–0.03] | 2.63 [2.45–2.94] | 0.02 [0.02–0.02] | 7 / 2 / 3 / 1 | 10,919,266 |
| mixed | P | 1 | 10.13 [10.03–10.38] | 2.17 [2.16–2.17] | 5.82 [5.77–6.03] | 1.09 [1.09–1.10] | 7 / 2 / 3 / 1 | 10,919,266 |
| mixed | P | 20 | 144.77 [144.76–145.21] | 40.24 [40.18–40.26] | 63.68 [63.24–64.88] | 20.14 [20.12–20.29] | 7 / 2 / 3 / 1 | 10,919,266 |
| mixed | A | 0 | 2.97 [2.64–2.98] | 0.04 [0.03–0.04] | 2.70 [2.51–2.74] | 0.02 [0.02–0.02] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | A | 1 | 9.41 [8.90–9.79] | 2.16 [2.15–2.16] | 5.00 [4.56–5.07] | 1.09 [1.09–1.09] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | A | 20 | 125.19 [125.04–125.19] | 40.27 [40.21–40.52] | 43.37 [43.32–43.41] | 20.10 [20.10–20.12] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | B-dir | 0 | 2.84 [2.69–2.95] | 0.02 [0.02–0.03] | 2.71 [2.54–2.85] | 0.02 | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-dir | 1 | 10.31 [10.17–10.42] | 2.16 [2.14–2.16] | 6.01 [5.74–6.04] | 1.09 [1.09–1.09] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-dir | 20 | 145.07 [144.80–145.56] | 40.27 [40.20–40.32] | 63.48 [63.40–63.53] | 20.14 [20.13–20.23] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-prefix | 0 | 2.63 [2.58–2.64] | 0.03 [0.02–0.05] | 2.48 [2.48–2.50] | 0.02 [0.02–0.02] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-prefix | 1 | 10.59 [10.04–10.61] | 2.16 [2.15–2.16] | 6.03 [5.74–6.23] | 1.09 [1.09–1.09] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-prefix | 20 | 145.51 [145.19–145.71] | 40.30 [40.21–40.34] | 63.61 [63.56–63.66] | 20.12 [20.10–20.16] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | H-dir | 0 | 2.47 [2.46–2.88] | 0.03 [0.02–0.04] | 2.47 [2.45–2.63] | 0.02 [0.02–0.02] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | H-dir | 1 | 9.52 [9.28–9.59] | 2.16 [2.16–2.16] | 4.95 [4.74–5.03] | 1.09 [1.09–1.09] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | H-dir | 20 | 125.53 [125.23–126.62] | 40.19 [40.17–40.23] | 43.71 [43.36–44.18] | 20.13 [20.11–20.13] | 6 / 2 / 2 / 1 | 10,919,308 |

### What the rows show

A one-file edit in full small wrote 10.21 MiB with P, 2.84 MiB with A, 2.44 MiB with directory packing (B-dir and H-dir), and 2.79 MiB with B-prefix. A wrote the uploaded change and a larger index containing one reference per distinct nonempty file. Both grouping schemes reduced the new pack bytes for this edit. B-dir and H-dir wrote one pack and the index. With B-prefix the edited file left one digest group and joined another, so that commit wrote two packs and the index. The edit is a memo miss: both B layouts and H read all 81,845,233 B of small files again to rebuild their groups, as P did, and A read none.

Cold storage on full mixed was 2.15 GiB with P and both B layouts, 1.08 GiB with A, and 1.09 GiB with H-dir. The middle edit wrote 18.63–18.64 MiB with P and B, 10.69 MiB with A, and 10.63 MiB with H-dir. A and H referenced the new upload directly.

At 20 ms on scaled small, every whole read made 41 requests (one index GET and 40 ranges). On scaled mixed, P and both B layouts used seven requests. A and H used six because the selected binary fit in one direct extent. Listing fetched one index for every layout. Its byte size depended on the number of distinct references.

Every unchanged upload wrote zero bytes. P read 1,145,420,170 of the 1,158,564,673 file bytes on full mixed. The other 13,144,503 B are two binaries between the pack threshold and the 8 MiB cap: P and both B layouts reference those uploads as they are, on the cold commit as well, so the data blobs they store cold are that much short of twice the file bytes. Each layout's index comes on top: P's cold total is 12,900,323 B short of twice the file bytes, its index being 244,180 B. A read zero store payload bytes. Both B layouts and H fetched only their index on the memo hit. Their serial HEADs to validate inputs and derived blobs still contributed to elapsed time at positive latency.

An mtime-only change updates inode records in the RVIM payload. Its new hash addresses a new complete index. All layouts issued exactly one PUT for that scenario and reused all data blobs. The “Mtimes B” column gives the exact index size for each layout. On full small it ranged from 2,312,579 B (P) to 2,972,249 B (A). On full mixed it ranged from 238,822 B (H-dir) to 303,535 B (A). The context needs the source times under the approved COPY/ADD semantics. A cache miss copies the incoming timestamps and a hit reuses the timestamps of the cached layer. The lookup key ignores source mtimes in both cases. [Build key implementation](src/build.rs) · [#1661](https://github.com/motivic-ai/rvisor/issues/1661) · [#1755](https://github.com/motivic-ai/rvisor/pull/1755)

No layout is chosen from this record. The choice is open on [#1804](https://github.com/motivic-ai/rvisor/issues/1804). It still needs the cost of the reads a guest makes through the worker pager for each layout, and which uploads a collection keeps when the image does not reference them.

<details>
<summary>Complete summary table, all 320 combinations</summary>

Times are in microseconds. Each cell is median[min..max], or one number if all three counts or times agree. The rep column is the sample count. The seven fields after commit_cpu_us cover the whole operation, followed by the seven for commit alone. GET and range bytes are separate. HEAD has no counted payload. The read rows have zero in the commit fields.

```csv
record,layout,tree,op,latency_ms,rep,wall_us,cpu_us,commit_wall_us,commit_cpu_us,head,get,range,put,get_B,range_B,put_B,commit_head,commit_get,commit_range,commit_put,commit_get_B,commit_range_B,commit_put_B
median,A,mixed,cold,0,3,10462[10275..13035],10461[10275..13035],71[59..73],70[59..72],21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
median,A,mixed,cold,1,3,40132[38956..40375],11449[10430..11822],12880[12823..12899],137[133..210],21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
median,A,mixed,cold,20,3,554948[554842..558526],13378[12471..15971],241646[241000..242090],558[302..601],21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
median,A,mixed,list,0,3,20[19..20],20[19..20],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,A,mixed,list,1,3,1087[1087..1088],27[26..28],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,A,mixed,list,20,3,20102[20100..20124],40[38..59],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,A,mixed,middle_edit,0,3,10617[10510..12510],10616[10509..12509],57[55..60],56[55..59],17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
median,A,mixed,middle_edit,1,3,32070[31658..32601],12022[11553..12421],12829[12789..12973],132[129..188],17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
median,A,mixed,middle_edit,20,3,394809[394206..395373],13420[13105..13920],241348[240895..241575],583[210..595],17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
median,A,mixed,mtimes,0,3,3970[3869..4012],3969[3868..4010],69[68..83],68[68..83],16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
median,A,mixed,mtimes,1,3,22121[22114..22235],4193[4077..4198],12874[12848..12893],142[129..237],16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
median,A,mixed,mtimes,20,3,346478[346191..346813],5114[5061..5228],241429[241032..241636],555[299..572],16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
median,A,mixed,one_large,0,3,2702[2512..2743],2700[2510..2722],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,A,mixed,one_large,1,3,4997[4559..5065],2872[2440..2944],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,A,mixed,one_large,20,3,43370[43318..43413],3214[3195..3302],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,A,mixed,one_small,0,3,42[25..43],42[25..42],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,A,mixed,one_small,1,3,2157[2149..2158],34[34..36],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,A,mixed,one_small,20,3,40271[40211..40519],93[50..115],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,A,mixed,small_edit,0,3,4065[3892..4106],4064[3891..4104],49[47..50],49[46..49],17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
median,A,mixed,small_edit,1,3,24335[24286..24526],4221[4126..4293],12836[12814..13066],115[110..231],17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
median,A,mixed,small_edit,20,3,387074[386248..387190],5635[5026..5710],241420[241000..241468],535[319..563],17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
median,A,mixed,unchanged,0,3,3957[3833..4114],3955[3832..4113],38[36..42],38[36..42],16,0,0,0,0,0,0,11,0,0,0,0,0,0
median,A,mixed,unchanged,1,3,21085[20901..21085],4102[3938..4157],11790[11721..11866],94[92..180],16,0,0,0,0,0,0,11,0,0,0,0,0,0
median,A,mixed,unchanged,20,3,326569[326429..326600],5218[5175..5274],221315[221267..221456],496[305..499],16,0,0,0,0,0,0,11,0,0,0,0,0,0
median,A,mixed,whole,0,3,2966[2643..2981],2964[2613..2979],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,A,mixed,whole,1,3,9412[8901..9790],3038[2550..3470],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,A,mixed,whole,20,3,125190[125037..125192],4780[4644..4832],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,A,mixed-full,cold,0,3,1818899[1808733..1837385],1816693[1806750..1835790],8164[7800..8646],8162[7712..8643],8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
median,A,mixed-full,list,0,3,354[352..361],354[351..361],0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
median,A,mixed-full,middle_edit,0,3,593593[592387..597401],593499[592382..597035],7763[7512..7853],7762[7510..7851],6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
median,A,mixed-full,mtimes,0,3,585047[584853..590280],584841[584701..590220],7246[7222..7327],7240[7220..7325],6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
median,A,mixed-full,one_large,0,3,3520[3429..3595],3518[3427..3593],0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
median,A,mixed-full,one_small,0,3,389[375..396],389[375..397],0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
median,A,mixed-full,small_edit,0,3,584743[583056..587830],584676[583013..587558],7240[7175..7240],7238[7173..7239],6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
median,A,mixed-full,unchanged,0,3,584399[580345..586529],584394[580217..586423],7278[7130..7296],7275[7128..7294],6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
median,A,mixed-full,whole,0,3,732095[697340..737874],731946[697334..737531],0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
median,A,small,cold,0,3,1119[1039..1159],1118[1039..1159],145[141..161],145[142..160],161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
median,A,small,cold,1,3,217274[216526..217883],2871[2738..3417],87668[87371..88686],784[635..1188],161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
median,A,small,cold,20,3,4065339[4062462..4066025],9872[8787..10193],1649866[1648456..1650076],3177[2758..3218],161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
median,A,small,list,0,3,9[9..23],9[9..23],0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
median,A,small,list,1,3,1079[1078..1097],19[16..37],0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
median,A,small,list,20,3,20129[20126..20144],64[60..68],0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
median,A,small,mtimes,0,3,341[333..350],341[333..350],135[128..138],135[129..138],121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
median,A,small,mtimes,1,3,130554[130165..131625],1563[1106..2027],87611[87459..88681],890[704..1393],121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
median,A,small,mtimes,20,3,2451923[2451415..2455050],4455[3464..4956],1647609[1647485..1650454],2593[2232..3507],121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
median,A,small,one_small,0,3,10[10..11],11[10..11],0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
median,A,small,one_small,1,3,2163[2159..2190],43[43..58],0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
median,A,small,one_small,20,3,40240[40216..40275],108[90..109],0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
median,A,small,small_edit,0,3,368[351..373],368[351..373],129[124..130],130[124..130],122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
median,A,small,small_edit,1,3,132944[132546..132971],1741[1339..2061],87697[87648..87942],970[834..1366],122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
median,A,small,small_edit,20,3,2493831[2493520..2494840],4539[4424..5096],1648831[1648279..1649348],2849[2522..3158],122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
median,A,small,unchanged,0,3,327[325..332],327[326..332],121[119..127],121[119..127],121,0,0,0,0,0,0,81,0,0,0,0,0,0
median,A,small,unchanged,1,3,129571[129306..129685],1304[1155..1759],86734[86464..86867],823[697..1195],121,0,0,0,0,0,0,81,0,0,0,0,0,0
median,A,small,unchanged,20,3,2433779[2433555..2434789],4761[4723..4996],1629167[1629028..1629586],3110[3077..3158],121,0,0,0,0,0,0,81,0,0,0,0,0,0
median,A,small,whole,0,3,113[109..120],113[109..121],0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
median,A,small,whole,1,3,43858[43757..44073],494[378..664],0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
median,A,small,whole,20,3,825516[824345..825727],2089[1688..2346],0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
median,A,small-full,cold,0,3,575600[566551..590637],575560[566539..590348],72953[68964..77694],72949[68961..77602],80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
median,A,small-full,list,0,3,2243[2219..2296],2242[2217..2295],0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
median,A,small-full,mtimes,0,3,198879[194577..220156],198878[194576..220155],63431[62029..73072],63429[62025..73068],60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
median,A,small-full,one_small,0,3,2247[2216..2302],2246[2215..2301],0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
median,A,small-full,small_edit,0,3,197327[196878..208527],197278[196876..208427],62091[61737..66223],62089[61734..66220],60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
median,A,small-full,unchanged,0,3,200175[199131..206197],200174[199129..206195],63328[61684..64789],63325[61681..64787],60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
median,A,small-full,whole,0,3,78383[75672..80238],78381[75670..80236],0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
median,B-dir,mixed,cold,0,3,16903[15925..20791],16903[15924..20771],6882[6141..7938],6881[6139..7936],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-dir,mixed,cold,1,3,61805[61555..62536],17363[16927..17975],35349[35298..36270],6737[6671..7554],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-dir,mixed,cold,20,3,865121[862649..865906],22497[19458..22499],551029[550544..551286],8925[8827..9132],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-dir,mixed,list,0,3,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-dir,mixed,list,1,3,1089[1086..1095],30[27..36],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-dir,mixed,list,20,3,20142[20128..20229],60[59..60],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-dir,mixed,middle_edit,0,3,18582[18053..19967],18581[18053..19965],7178[6832..7518],7177[6830..7517],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-dir,mixed,middle_edit,1,3,54463[54311..55259],19446[19379..20341],35052[34935..35117],7530[7413..7553],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-dir,mixed,middle_edit,20,3,684492[684491..684907],21850[21702..22243],530630[530386..530743],8478[8396..8724],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-dir,mixed,mtimes,0,3,8275[8248..8893],8274[8246..8892],4382[4343..4969],4381[4341..4968],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,mtimes,1,3,40633[40558..41126],8844[8665..9270],31389[31351..31490],4866[4832..5025],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,mtimes,20,3,613799[612653..613871],11270[10886..11462],508314[507468..508718],6332[6000..6674],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,one_large,0,3,2705[2540..2846],2703[2525..2844],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_large,1,3,6012[5740..6035],2826[2557..2867],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_large,20,3,63484[63403..63527],3276[3179..3302],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_small,0,3,22[20..30],22[20..30],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_small,1,3,2156[2144..2158],35[32..36],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_small,20,3,40275[40200..40316],100[77..102],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed,small_edit,0,3,8468[8254..9054],8466[8253..9052],4466[4407..4995],4464[4406..4994],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,small_edit,1,3,42798[42669..43743],8890[8793..9429],31318[31267..32274],4830[4798..5298],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,small_edit,20,3,653839[653095..653967],11171[11077..11417],508849[507894..508858],6750[6427..6764],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,unchanged,0,3,3971[3814..4434],3970[3814..4433],27[27..31],27[26..30],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-dir,mixed,unchanged,1,3,17868[17826..18015],4079[4056..4290],8575[8563..8594],75[74..149],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-dir,mixed,unchanged,20,3,266513[265977..266561],5275[5019..5330],161056[160975..161183],329[318..353],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-dir,mixed,whole,0,3,2843[2692..2947],2834[2691..2946],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-dir,mixed,whole,1,3,10311[10170..10419],2964[2767..2993],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-dir,mixed,whole,20,3,145074[144800..145561],4340[4206..5003],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,cold,0,3,2579823[2574596..2642962],2576963[2573005..2641311],816250[813210..827777],815992[813058..827440],6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
median,B-dir,mixed-full,list,0,3,283[281..294],282[281..294],0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,middle_edit,0,3,1132597[1130496..1134181],1132190[1130308..1134074],547660[547004..547905],547498[546908..547884],4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
median,B-dir,mixed-full,mtimes,0,3,1121653[1119875..1137160],1121320[1119861..1137125],547384[545864..548813],547293[545851..548782],4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
median,B-dir,mixed-full,one_large,0,3,3380[3270..3472],3379[3268..3471],0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,one_small,0,3,297[297..321],297[296..321],0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,small_edit,0,3,1122353[1122212..1122645],1122137[1122011..1122580],545644[544529..547500],545620[544517..547408],4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
median,B-dir,mixed-full,unchanged,0,3,576442[574655..584035],576413[574642..583860],4269[4245..4289],4267[4244..4287],4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
median,B-dir,mixed-full,whole,0,3,402834[393711..403614],402830[393707..403502],0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
median,B-dir,small,cold,0,3,1346[1337..1435],1347[1338..1434],392[377..413],392[377..412],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,B-dir,small,cold,1,3,223125[222541..224972],3116[2535..4903],94297[93996..94851],1257[869..1656],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,B-dir,small,cold,20,3,4185316[4184517..4186141],10871[9212..11473],1770354[1770279..1771013],4157[3874..4636],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,B-dir,small,list,0,3,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,B-dir,small,list,1,3,1076[1073..1084],17[13..25],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,B-dir,small,list,20,3,20123[20119..20128],58[58..69],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,B-dir,small,mtimes,0,3,525[525..529],526[525..529],313[304..318],313[304..318],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,B-dir,small,mtimes,1,3,134917[134873..135912],1525[1463..2496],92034[91969..92659],1003[971..1706],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,B-dir,small,mtimes,20,3,2534457[2534446..2535789],5883[5146..6448],1730142[1729855..1730648],4129[3578..4498],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,B-dir,small,one_small,0,3,9[8..9],9[8..9],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,B-dir,small,one_small,1,3,2157[2139..2165],38[19..46],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,B-dir,small,one_small,20,3,40227[40201..40368],101[81..114],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,B-dir,small,small_edit,0,3,573[556..591],573[556..591],351[327..361],352[326..361],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,B-dir,small,small_edit,1,3,138770[138489..138794],2035[1912..2216],93534[93442..93580],1369[1360..1508],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,B-dir,small,small_edit,20,3,2595652[2595150..2596583],5949[5564..6136],1750438[1750424..1751525],4039[3842..4315],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,B-dir,small,unchanged,0,3,278[270..285],279[270..286],60[58..73],60[58..73],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,B-dir,small,unchanged,1,3,88895[88584..89059],1036[742..1123],46101[45823..46191],568[323..590],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,B-dir,small,unchanged,20,3,1668919[1668584..1670197],3077[2878..3446],864674[864545..865032],1651[1509..1694],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,B-dir,small,whole,0,3,59[51..60],59[51..60],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,B-dir,small,whole,1,3,43703[43626..43765],358[247..359],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,B-dir,small,whole,20,3,824360[824032..824721],1457[1300..1462],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,B-dir,small-full,cold,0,3,704969[684348..723291],704784[683609..723102],197311[192089..204903],197306[192074..204899],60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
median,B-dir,small-full,list,0,3,1852[1796..1858],1850[1796..1856],0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
median,B-dir,small-full,mtimes,0,3,313440[301602..319331],313409[301590..319330],169513[160622..173165],169481[160609..173161],40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
median,B-dir,small-full,one_small,0,3,1876[1856..1906],1875[1855..1904],0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
median,B-dir,small-full,small_edit,0,3,311526[293496..314062],311517[293405..314059],166637[160684..170282],166627[160680..170279],40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
median,B-dir,small-full,unchanged,0,3,183660[183424..185273],183659[183422..185271],39174[38966..39723],39172[38965..39720],40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
median,B-dir,small-full,whole,0,3,78103[77170..78175],78101[77168..78173],0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
median,B-prefix,mixed,cold,0,3,16993[16473..17492],16993[16473..17480],6415[6361..6727],6414[6359..6725],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-prefix,mixed,cold,1,3,64572[62170..64753],19905[17763..20232],36580[35403..36818],7930[6851..8196],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-prefix,mixed,cold,20,3,866188[865848..867465],23253[22799..23959],551749[551172..552396],9568[9415..9939],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-prefix,mixed,list,0,3,20[19..21],20[19..21],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed,list,1,3,1089[1086..1090],29[28..29],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed,list,20,3,20118[20104..20157],55[41..70],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed,middle_edit,0,3,18158[17891..18213],18157[17891..18211],6769[6700..7015],6768[6698..7014],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-prefix,mixed,middle_edit,1,3,54756[53936..54811],19766[19007..19833],34963[34751..34976],7412[7228..7416],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-prefix,mixed,middle_edit,20,3,685135[684818..685511],22204[21947..22259],531480[531239..531615],9051[9027..9130],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-prefix,mixed,mtimes,0,3,8596[8425..8668],8595[8425..8668],4604[4428..4682],4603[4427..4681],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,mtimes,1,3,41044[40714..41132],9283[8922..9343],31839[31405..31843],5329[4916..5390],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,mtimes,20,3,614019[613269..614130],11554[11289..11695],508720[508281..508856],6742[6625..6747],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,one_large,0,3,2485[2478..2505],2483[2476..2502],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_large,1,3,6028[5739..6233],2842[2564..3076],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_large,20,3,63612[63564..63659],3401[3304..3401],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_small,0,3,26[21..48],26[21..48],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_small,1,3,2158[2146..2160],37[36..39],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_small,20,3,40295[40209..40337],94[87..103],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed,small_edit,0,3,8623[8563..8745],8622[8562..8743],4610[4585..4707],4609[4584..4706],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,small_edit,1,3,43307[42849..43329],9341[8950..9393],31584[31369..31804],5147[4889..5271],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,small_edit,20,3,653261[653018..655552],11300[11169..12966],507840[507655..509875],6323[6209..7800],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,unchanged,0,3,4005[3876..4026],4003[3874..4026],28[27..30],28[27..30],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-prefix,mixed,unchanged,1,3,18093[17754..18106],4294[3971..4360],8546[8518..8609],80[67..120],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-prefix,mixed,unchanged,20,3,266263[265978..266537],5259[5149..5345],161006[160704..161057],297[205..340],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-prefix,mixed,whole,0,3,2627[2580..2639],2599[2579..2637],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-prefix,mixed,whole,1,3,10588[10043..10613],3154[2659..3206],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-prefix,mixed,whole,20,3,145511[145188..145714],4906[4697..5143],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,cold,0,3,2606474[2586625..2614342],2603776[2584455..2612196],819673[815625..831954],819524[814910..831605],6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
median,B-prefix,mixed-full,list,0,3,298[289..309],297[289..309],0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,middle_edit,0,3,1132384[1125229..1144197],1132361[1125206..1143922],546173[545791..551081],546153[545779..551069],4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
median,B-prefix,mixed-full,mtimes,0,3,1118098[1117783..1125896],1118045[1117727..1125580],545110[540754..549046],545057[540748..549003],4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
median,B-prefix,mixed-full,one_large,0,3,3382[3254..3467],3381[3252..3465],0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,one_small,0,3,313[298..319],313[298..319],0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,small_edit,0,3,1122758[1119501..1131917],1122546[1119196..1131149],544917[543269..549375],544614[543122..549359],4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
median,B-prefix,mixed-full,unchanged,0,3,579659[578873..582887],579566[578858..582882],4561[4468..4608],4559[4466..4606],4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
median,B-prefix,mixed-full,whole,0,3,407809[400156..412294],407754[400132..412290],0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
median,B-prefix,small,cold,0,3,1391[1378..1402],1391[1378..1402],425[420..430],425[420..429],195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
median,B-prefix,small,cold,1,3,300364[299790..301569],4870[4700..6322],170601[170540..170847],2396[2292..2599],195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
median,B-prefix,small,cold,20,3,5612781[5612774..5613517],12899[12783..13472],3199112[3197772..3199303],6653[6554..7046],195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
median,B-prefix,small,list,0,3,9,9[9..10],0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
median,B-prefix,small,list,1,3,1076[1075..1076],17[16..24],0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
median,B-prefix,small,list,20,3,20129[20102..20137],71[41..72],0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
median,B-prefix,small,mtimes,0,3,572[570..583],572[570..583],369[353..377],368[353..376],155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
median,B-prefix,small,mtimes,1,3,210646[210172..211332],2587[2354..3324],167622[167353..168280],1994[1886..2631],155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
median,B-prefix,small,mtimes,20,3,3942092[3941398..3942704],8083[7353..8339],3137449[3137170..3137731],6420[5801..6536],155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
median,B-prefix,small,one_small,0,3,10,10,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
median,B-prefix,small,one_small,1,3,2150[2143..2151],32[29..32],0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
median,B-prefix,small,one_small,20,3,40224[40178..40263],103[58..108],0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
median,B-prefix,small,small_edit,0,3,614[599..654],614[599..638],373[366..426],373[366..411],156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
median,B-prefix,small,small_edit,1,3,213294[212455..214035],3350[2856..3559],168047[167422..168655],2509[2295..2742],156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
median,B-prefix,small,small_edit,20,3,3983089[3982047..3983490],8045[8041..8319],3138552[3137028..3139045],6303[6219..6631],156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
median,B-prefix,small,unchanged,0,3,271[266..294],271[266..294],62[61..67],62[62..67],83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
median,B-prefix,small,unchanged,1,3,90386[89814..90539],1349[946..1386],47329[47009..47339],622[503..696],83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
median,B-prefix,small,unchanged,20,3,1689247[1688039..1689287],3295[2595..3320],884382[884234..884809],1597[1434..1611],83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
median,B-prefix,small,whole,0,3,102[100..111],102[101..112],0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
median,B-prefix,small,whole,1,3,44234[43787..44344],736[417..830],0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
median,B-prefix,small,whole,20,3,825198[824987..825269],1919[1904..2007],0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
median,B-prefix,small-full,cold,0,3,713192[703847..723065],712231[703460..723026],205262[202927..209235],205259[202900..209231],60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
median,B-prefix,small-full,list,0,3,1810[1810..1815],1809[1809..1814],0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
median,B-prefix,small-full,mtimes,0,3,319205[297690..321463],319125[297621..321448],171397[161198..172357],171395[161196..172353],40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
median,B-prefix,small-full,one_small,0,3,1786[1759..1820],1785[1758..1819],0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
median,B-prefix,small-full,small_edit,0,3,310885[303609..321110],310874[303606..321095],168667[165480..176890],168654[165477..176874],40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
median,B-prefix,small-full,unchanged,0,3,184810[176981..186225],184802[176918..186223],38157[35904..39853],38147[35902..39851],40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
median,B-prefix,small-full,whole,0,3,69351[67865..69936],69349[67863..69934],0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
median,H-dir,mixed,cold,0,3,10422[10203..10776],10422[10167..10776],89[72..90],89[73..89],25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
median,H-dir,mixed,cold,1,3,48222[48084..48517],11176[10947..11368],21423[21323..21428],196[182..223],25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
median,H-dir,mixed,cold,20,3,716645[716645..717231],14376[14146..14524],402136[401414..402429],632[261..965],25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
median,H-dir,mixed,list,0,3,20[20..21],20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,H-dir,mixed,list,1,3,1088[1087..1090],26[26..29],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,H-dir,mixed,list,20,3,20127[20114..20129],60[54..64],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,H-dir,mixed,middle_edit,0,3,10595[10593..10742],10593[10592..10740],82[80..98],82[80..98],21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
median,H-dir,mixed,middle_edit,1,3,40533[40357..40845],11931[11731..12264],21393[21346..21483],203[194..272],21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
median,H-dir,mixed,middle_edit,20,3,556880[556301..557546],14142[13857..15267],402822[402812..402876],956[915..1180],21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
median,H-dir,mixed,mtimes,0,3,4010[3979..4038],4009[3978..4038],99[92..105],98[92..105],20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
median,H-dir,mixed,mtimes,1,3,30722[30703..31233],4218[4202..4323],21541[21394..21779],340[204..345],20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
median,H-dir,mixed,mtimes,20,3,508121[507890..508129],5981[5725..6002],402668[402531..402816],951[923..991],20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
median,H-dir,mixed,one_large,0,3,2467[2447..2628],2465[2445..2626],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_large,1,3,4954[4739..5033],2829[2648..2913],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_large,20,3,43706[43356..44179],3586[3133..3918],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_small,0,3,25[22..42],26[23..42],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_small,1,3,2160[2158..2162],36[34..38],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_small,20,3,40194[40174..40230],68[63..81],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed,small_edit,0,3,4055[4025..4132],4054[4024..4132],78[75..86],78[74..86],21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
median,H-dir,mixed,small_edit,1,3,32909[32833..33128],4236[4196..4424],21419[21405..21621],191[179..356],21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
median,H-dir,mixed,small_edit,20,3,548354[546462..548646],5897[4815..5969],402798[401555..402958],922[335..922],21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
median,H-dir,mixed,unchanged,0,3,3967[3933..4029],3966[3933..4029],24[23..24],23[23..25],10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
median,H-dir,mixed,unchanged,1,3,15810[15778..15835],4130[4103..4146],6430[6427..6434],62[55..65],10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
median,H-dir,mixed,unchanged,20,3,225935[225918..226159],5192[5184..5276],120562[120433..120791],187[83..288],10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
median,H-dir,mixed,whole,0,3,2470[2460..2875],2468[2459..2839],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,H-dir,mixed,whole,1,3,9516[9284..9592],3131[2931..3216],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,H-dir,mixed,whole,20,3,125535[125234..126624],5008[4875..5992],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,cold,0,3,1790178[1789077..1828088],1787651[1787429..1825270],20639[20492..20944],20637[20253..20941],6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
median,H-dir,mixed-full,list,0,3,308[301..317],307[302..316],0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,middle_edit,0,3,606835[601014..611278],606667[600999..611273],17906[17825..17938],17904[17823..17936],4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
median,H-dir,mixed-full,mtimes,0,3,592477[587154..615075],592208[587023..614782],17471[17372..17582],17469[17370..17580],4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
median,H-dir,mixed-full,one_large,0,3,3511[3503..3529],3510[3502..3528],0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,one_small,0,3,322[307..336],322[307..336],0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,small_edit,0,3,593293[593073..595132],593112[592983..594848],17713[17647..17719],17712[17645..17717],4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
median,H-dir,mixed-full,unchanged,0,3,580529[579196..581136],580524[579162..580881],3927[3816..4006],3924[3814..4004],4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
median,H-dir,mixed-full,whole,0,3,706809[694940..716544],706783[694927..716367],0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
median,H-dir,small,cold,0,3,1300[1294..1324],1301[1294..1324],368[361..384],368[361..383],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,H-dir,small,cold,1,3,225009[224008..225780],4259[3592..4910],94763[94591..94837],1455[1246..1499],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,H-dir,small,cold,20,3,4186903[4181807..4187206],10724[8779..12678],1771299[1769165..1771546],4419[3634..5382],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,H-dir,small,list,0,3,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,H-dir,small,list,1,3,1082[1078..1105],22[19..52],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,H-dir,small,list,20,3,20155[20143..20171],88[76..93],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,H-dir,small,mtimes,0,3,515,515[515..516],298[293..312],298[294..311],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,H-dir,small,mtimes,1,3,135690[134784..136402],2319[1379..2363],92808[92004..93059],1704[910..1744],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,H-dir,small,mtimes,20,3,2535274[2534023..2535855],5341[5227..5704],1730274[1729835..1731039],3926[3423..4083],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,H-dir,small,one_small,0,3,9[8..9],9[8..9],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,H-dir,small,one_small,1,3,2159[2121..2165],49[40..61],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,H-dir,small,one_small,20,3,40302[40222..40316],106[102..129],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,H-dir,small,small_edit,0,3,571[549..576],571[549..576],324[324..351],324[324..351],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,H-dir,small,small_edit,1,3,138720[138069..139723],2107[1619..2464],93470[93064..94119],1415[1041..1439],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,H-dir,small,small_edit,20,3,2595468[2593155..2597624],5807[5385..6983],1750875[1748759..1752300],3895[3778..4866],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,H-dir,small,unchanged,0,3,266[264..283],266[265..283],59[58..73],59[58..73],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,H-dir,small,unchanged,1,3,88786[88737..88862],991[861..1104],45883[45741..46053],346[334..543],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,H-dir,small,unchanged,20,3,1669855[1669740..1669920],3479[3438..4573],865108[865080..865410],1916[1697..2299],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,H-dir,small,whole,0,3,50[48..50],50[48..50],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,H-dir,small,whole,1,3,43997[43726..44971],480[352..654],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,H-dir,small,whole,20,3,824577[824428..824584],1547[1533..1643],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,H-dir,small-full,cold,0,3,720285[695399..732053],720264[695375..731958],204255[196385..208662],204244[196360..208575],60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
median,H-dir,small-full,list,0,3,1821[1770..1843],1820[1768..1842],0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
median,H-dir,small-full,mtimes,0,3,306564[301455..306657],306540[301384..306655],163493[160704..164492],163490[160658..164489],40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
median,H-dir,small-full,one_small,0,3,1811[1799..1850],1810[1798..1849],0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
median,H-dir,small-full,small_edit,0,3,315421[312799..317240],315408[312790..317239],170120[168825..171576],170106[168815..171573],40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
median,H-dir,small-full,unchanged,0,3,185972[182384..189141],185970[182382..189102],39878[37416..40233],39876[37414..40231],40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
median,H-dir,small-full,whole,0,3,77373[76138..79248],77364[76136..79245],0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
median,P,mixed,cold,0,3,17129[16142..27745],17129[16125..27675],6548[6149..7000],6547[6132..6998],22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
median,P,mixed,cold,1,3,56168[56137..56933],16915[16875..17663],30282[29868..30560],6956[6523..7217],22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
median,P,mixed,cold,20,3,766162[761045..767378],22785[18842..23433],451217[449365..451427],9086[8042..9483],22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
median,P,mixed,list,0,3,21[19..21],20[19..21],0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
median,P,mixed,list,1,3,1093[1088..1099],27[26..37],0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
median,P,mixed,list,20,3,20139[20123..20291],60[56..74],0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
median,P,mixed,middle_edit,0,3,18584[17285..19047],18583[17283..19046],6909[6707..7124],6907[6706..7122],18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
median,P,mixed,middle_edit,1,3,47724[47600..48438],19077[19026..19811],28506[28275..28924],7289[7093..7748],18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
median,P,mixed,middle_edit,20,3,563025[562485..564863],20894[20861..23197],409667[409112..410336],8170[7923..9139],18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
median,P,mixed,mtimes,0,3,8394[8305..8459],8394[8305..8459],4529[4392..4590],4528[4390..4590],17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
median,P,mixed,mtimes,1,3,34225[33731..34245],8737[8315..8779],24920[24614..24953],4762[4469..4774],17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
median,P,mixed,mtimes,20,3,492843[491778..493636],10950[10394..12124],387686[386857..388321],6155[5749..7104],17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
median,P,mixed,one_large,0,3,2625[2448..2935],2624[2447..2933],0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
median,P,mixed,one_large,1,3,5819[5770..6029],2633[2586..2845],0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
median,P,mixed,one_large,20,3,63682[63238..64880],3295[2994..4589],0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
median,P,mixed,one_small,0,3,23[21..25],22[21..25],0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
median,P,mixed,one_small,1,3,2167[2156..2168],40[33..41],0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
median,P,mixed,one_small,20,3,40241[40179..40260],92[55..103],0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
median,P,mixed,small_edit,0,3,8673[8390..8755],8673[8390..8734],4689[4514..4828],4688[4513..4826],18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
median,P,mixed,small_edit,1,3,37378[37086..37730],8753[8476..9093],26056[25623..26322],4827[4445..5084],18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
median,P,mixed,small_edit,20,3,553433[553393..554103],11481[10924..12278],408069[407795..408402],6534[6047..7091],18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
median,P,mixed,unchanged,0,3,8449[8416..8744],8448[8414..8743],4461[4380..4788],4459[4378..4787],17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
median,P,mixed,unchanged,1,3,33153[33013..33201],8742[8573..8819],23818[23786..23840],4716[4655..4765],17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
median,P,mixed,unchanged,20,3,473078[472414..473541],10933[10776..11518],367878[367267..368215],6083[5938..6523],17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
median,P,mixed,whole,0,3,2864[2524..5528],2842[2522..5519],0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
median,P,mixed,whole,1,3,10134[10028..10385],2698[2594..2953],0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
median,P,mixed,whole,20,3,144774[144759..145210],4327[4255..4532],0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
median,P,mixed-full,cold,0,3,2613318[2600349..2749236],2611424[2599048..2748293],817698[792932..823411],817683[792903..823385],6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
median,P,mixed-full,list,0,3,292[281..302],292[281..301],0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
median,P,mixed-full,middle_edit,0,3,1143562[1118385..1145410],1143407[1118273..1145369],547666[525029..552757],547641[524920..552699],4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
median,P,mixed-full,mtimes,0,3,1131325[1115467..1137679],1131310[1115442..1137657],549180[526684..549863],549168[526671..549850],4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
median,P,mixed-full,one_large,0,3,3242[3234..3605],3241[3233..3604],0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
median,P,mixed-full,one_small,0,3,313[299..322],312[299..322],0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
median,P,mixed-full,small_edit,0,3,1129620[1108808..1134470],1129596[1108707..1134431],549059[525685..549889],549037[525607..549860],4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
median,P,mixed-full,unchanged,0,3,1131324[1110846..1137350],1131263[1110666..1137332],547252[525973..550405],547226[525967..550400],4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
median,P,mixed-full,whole,0,3,413129[403010..519298],413125[402998..519293],0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
median,P,small,cold,0,3,1558[1314..1566],1558[1314..1561],497[364..590],496[364..589],123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
median,P,small,cold,1,3,220649[220007..221027],3570[2945..3733],91483[91184..91484],1359[1158..1542],123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
median,P,small,cold,20,3,4125667[4124989..4129289],10673[10429..10861],1710738[1709817..1713550],4049[3685..4727],123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
median,P,small,list,0,3,8,8,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
median,P,small,list,1,3,1078[1077..1084],17[16..25],0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
median,P,small,list,20,3,20132[20117..20151],66[51..73],0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
median,P,small,mtimes,0,3,513[492..828],513[492..587],308[286..623],308[286..381],83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
median,P,small,mtimes,1,3,133832[132588..133835],2301[1456..2372],90622[89786..90854],1546[1014..1637],83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
median,P,small,mtimes,20,3,2495945[2494377..2496390],6026[5931..6110],1690869[1689889..1690883],4073[4002..4371],83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
median,P,small,one_small,0,3,9[9..10],9[8..10],0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
median,P,small,one_small,1,3,2164[2163..2167],47[39..55],0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
median,P,small,one_small,20,3,40259[40205..40421],115[84..117],0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
median,P,small,small_edit,0,3,641[629..750],641[629..650],389[372..498],388[372..397],84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
median,P,small,small_edit,1,3,136997[136596..137218],2416[1819..2501],91716[91092..91798],1660[1106..1690],84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
median,P,small,small_edit,20,3,2556938[2555963..2557010],6336[6111..7420],1711744[1710343..1712176],4634[4129..5474],84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
median,P,small,unchanged,0,3,555[494..583],555[494..583],343[273..367],342[272..367],83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
median,P,small,unchanged,1,3,132022[131821..133098],1728[1548..2444],89122[88870..89732],1101[1074..1653],83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
median,P,small,unchanged,20,3,2476053[2474163..2477307],6202[5161..6356],1671642[1670428..1671953],4287[3837..4495],83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
median,P,small,whole,0,3,49[47..82],49[47..82],0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
median,P,small,whole,1,3,43809[43779..43982],448[321..512],0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
median,P,small,whole,20,3,824681[824183..825233],1544[1138..1653],0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
median,P,small-full,cold,0,3,666651[654336..681922],666601[654257..681850],161409[157792..172542],161360[157789..172538],60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
median,P,small-full,list,0,3,1790[1781..1825],1789[1779..1824],0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
median,P,small-full,mtimes,0,3,276972[269467..276986],276970[269465..276984],135132[133312..136443],135129[133309..136439],40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
median,P,small-full,one_small,0,3,1779[1752..1790],1778[1750..1789],0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
median,P,small-full,small_edit,0,3,275871[275642..283534],275765[275640..283532],135631[135616..140181],135629[135541..140178],40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
median,P,small-full,unchanged,0,3,284210[283480..287358],284209[283478..287341],139872[138590..143452],139870[138588..143433],40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
median,P,small-full,whole,0,3,36726[36003..37112],36724[36001..37110],0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
```

</details>

<details>
<summary>Raw output from all 960 measured repetitions</summary>

```text
start scale=0.002 full_zero=true load1=15.35
record,layout,tree,op,latency_ms,rep,wall_us,cpu_us,commit_wall_us,commit_cpu_us,head,get,range,put,get_B,range_B,put_B,commit_head,commit_get,commit_range,commit_put,commit_get_B,commit_range_B,commit_put_B
raw,P,small,cold,0,1,1566,1561,497,496,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,0,1,82,82,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,0,1,10,10,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,0,1,8,8,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,0,1,583,583,367,367,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,0,1,641,641,372,372,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,0,1,513,513,308,308,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,0,1,1119,1118,145,145,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,0,1,113,113,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,0,1,11,11,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,0,1,23,23,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,0,1,325,326,119,119,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,0,1,368,368,130,130,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,0,1,341,341,138,138,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,0,1,1337,1338,392,392,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,0,1,51,51,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,0,1,8,8,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,0,1,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,0,1,270,270,58,58,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,0,1,573,573,351,352,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,0,1,525,526,318,318,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,0,1,1391,1391,425,425,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,0,1,102,102,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,0,1,10,10,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,0,1,9,9,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,0,1,271,271,62,62,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,0,1,654,638,426,411,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,0,1,583,583,377,376,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,0,1,1300,1301,361,361,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,0,1,50,50,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,0,1,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,0,1,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,0,1,283,283,73,73,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,0,1,549,549,324,324,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,0,1,515,515,293,294,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,1,1,220007,2945,91184,1158,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,1,1,43809,321,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,1,1,2163,39,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,1,1,1078,16,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,1,1,132022,1548,89122,1101,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,1,1,136596,1819,91092,1106,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,1,1,132588,1456,89786,1014,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,1,1,216526,2738,87371,635,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,1,1,43757,378,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,1,1,2159,43,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,1,1,1079,16,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,1,1,129306,1155,86464,697,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,1,1,132546,1339,87648,834,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,1,1,130165,1106,87459,704,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,1,1,222541,2535,93996,869,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,1,1,43626,247,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,1,1,2139,19,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,1,1,1073,13,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,1,1,88584,742,45823,323,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,1,1,138770,2035,93442,1360,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,1,1,134873,1463,92034,1003,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,1,1,301569,6322,170847,2599,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,1,1,43787,417,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,1,1,2150,29,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,1,1,1075,24,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,1,1,89814,946,47009,503,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,1,1,213294,3350,168047,2509,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,1,1,210646,3324,167622,2631,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,1,1,225780,4910,94591,1246,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,1,1,43726,352,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,1,1,2159,40,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,1,1,1082,22,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,1,1,88737,861,45883,346,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,1,1,138069,1619,93064,1041,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,1,1,134784,1379,92004,910,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,20,1,4129289,10861,1713550,4727,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,20,1,825233,1544,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,20,1,40259,117,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,20,1,20151,73,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,20,1,2477307,6202,1671953,4495,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,20,1,2556938,6336,1712176,4634,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,20,1,2496390,6026,1690883,4073,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,20,1,4065339,9872,1650076,3177,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,20,1,825516,2089,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,20,1,40216,90,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,20,1,20126,60,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,20,1,2433555,4761,1629028,3110,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,20,1,2493831,4539,1649348,2849,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,20,1,2455050,4956,1650454,3507,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,20,1,4184517,9212,1770279,3874,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,20,1,824721,1462,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,20,1,40368,114,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,20,1,20128,58,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,20,1,1668919,3077,864674,1651,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,20,1,2596583,6136,1751525,4315,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,20,1,2534457,5146,1729855,3578,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,20,1,5613517,13472,3199112,7046,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,20,1,825198,2007,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,20,1,40224,103,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,20,1,20129,72,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,20,1,1689287,3295,884809,1597,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,20,1,3982047,8041,3137028,6219,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,20,1,3942092,8083,3137449,6420,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,20,1,4187206,12678,1771299,5382,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,20,1,824577,1643,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,20,1,40316,129,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,20,1,20171,88,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,20,1,1669920,3479,865410,1916,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,20,1,2597624,6983,1752300,4866,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,20,1,2535274,5227,1729835,3423,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,A,small,cold,0,2,1159,1159,161,160,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,0,2,120,121,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,0,2,10,11,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,0,2,9,9,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,0,2,327,327,121,121,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,0,2,373,373,129,130,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,0,2,333,333,128,129,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,0,2,1346,1347,377,377,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,0,2,60,60,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,0,2,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,0,2,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,0,2,278,279,73,73,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,0,2,556,556,327,326,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,0,2,529,529,304,304,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,0,2,1402,1402,430,429,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,0,2,100,101,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,0,2,10,10,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,0,2,9,10,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,0,2,266,266,61,62,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,0,2,614,614,373,373,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,0,2,572,572,369,368,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,0,2,1324,1324,384,383,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,0,2,48,48,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,0,2,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,0,2,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,0,2,266,266,58,58,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,0,2,576,576,351,351,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,0,2,515,515,298,298,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,0,2,1558,1558,590,589,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,0,2,49,49,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,0,2,9,9,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,0,2,8,8,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,0,2,555,555,343,342,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,0,2,629,629,389,388,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,0,2,828,587,623,381,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,1,2,217274,2871,87668,784,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,1,2,43858,494,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,1,2,2190,58,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,1,2,1097,37,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,1,2,129571,1304,86734,823,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,1,2,132971,2061,87942,1366,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,1,2,130554,1563,87611,890,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,1,2,223125,3116,94297,1257,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,1,2,43703,358,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,1,2,2165,46,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,1,2,1084,25,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,1,2,89059,1123,46191,568,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,1,2,138489,1912,93534,1369,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,1,2,134917,1525,91969,971,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,1,2,299790,4700,170540,2396,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,1,2,44234,736,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,1,2,2143,32,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,1,2,1076,17,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,1,2,90386,1349,47329,622,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,1,2,212455,2856,167422,2295,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,1,2,210172,2354,167353,1886,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,1,2,224008,3592,94763,1455,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,1,2,43997,480,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,1,2,2121,61,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,1,2,1105,52,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,1,2,88862,1104,46053,543,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,1,2,138720,2464,93470,1415,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,1,2,135690,2319,92808,1704,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,1,2,220649,3570,91484,1542,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,1,2,43779,448,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,1,2,2167,55,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,1,2,1084,25,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,1,2,131821,1728,88870,1074,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,1,2,136997,2501,91716,1690,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,1,2,133832,2372,90622,1546,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,20,2,4062462,8787,1648456,2758,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,20,2,824345,1688,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,20,2,40275,108,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,20,2,20129,64,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,20,2,2433779,4723,1629167,3077,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,20,2,2494840,5096,1648831,3158,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,20,2,2451923,4455,1647609,2593,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,20,2,4185316,11473,1770354,4636,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,20,2,824032,1300,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,20,2,40201,81,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,20,2,20123,69,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,20,2,1668584,2878,864545,1509,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,20,2,2595150,5564,1750424,3842,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,20,2,2534446,6448,1730142,4498,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,20,2,5612781,12783,3199303,6653,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,20,2,824987,1919,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,20,2,40178,58,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,20,2,20102,41,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,20,2,1688039,2595,884234,1434,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,20,2,3983089,8045,3138552,6303,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,20,2,3941398,7353,3137170,5801,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,20,2,4181807,8779,1769165,3634,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,20,2,824428,1533,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,20,2,40222,102,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,20,2,20155,93,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,20,2,1669740,4573,865080,2299,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,20,2,2593155,5807,1748759,3895,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,20,2,2534023,5341,1730274,3926,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,20,2,4124989,10429,1709817,3685,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,20,2,824183,1138,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,20,2,40205,84,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,20,2,20117,51,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,20,2,2474163,5161,1670428,3837,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,20,2,2557010,7420,1711744,5474,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,20,2,2494377,5931,1689889,4002,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,B-dir,small,cold,0,3,1435,1434,413,412,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,0,3,59,59,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,0,3,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,0,3,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,0,3,285,286,60,60,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,0,3,591,591,361,361,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,0,3,525,525,313,313,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,0,3,1378,1378,420,420,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,0,3,111,112,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,0,3,10,10,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,0,3,9,9,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,0,3,294,294,67,67,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,0,3,599,599,366,366,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,0,3,570,570,353,353,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,0,3,1294,1294,368,368,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,0,3,50,50,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,0,3,8,8,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,0,3,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,0,3,264,265,59,59,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,0,3,571,571,324,324,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,0,3,515,516,312,311,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,0,3,1314,1314,364,364,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,0,3,47,47,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,0,3,9,8,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,0,3,8,8,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,0,3,494,494,273,272,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,0,3,750,650,498,397,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,0,3,492,492,286,286,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,0,3,1039,1039,141,142,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,0,3,109,109,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,0,3,10,10,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,0,3,9,9,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,0,3,332,332,127,127,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,0,3,351,351,124,124,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,0,3,350,350,135,135,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,1,3,224972,4903,94851,1656,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,1,3,43765,359,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,1,3,2157,38,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,1,3,1076,17,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,1,3,88895,1036,46101,590,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,1,3,138794,2216,93580,1508,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,1,3,135912,2496,92659,1706,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,1,3,300364,4870,170601,2292,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,1,3,44344,830,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,1,3,2151,32,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,1,3,1076,16,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,1,3,90539,1386,47339,696,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,1,3,214035,3559,168655,2742,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,1,3,211332,2587,168280,1994,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,1,3,225009,4259,94837,1499,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,1,3,44971,654,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,1,3,2165,49,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,1,3,1078,19,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,1,3,88786,991,45741,334,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,1,3,139723,2107,94119,1439,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,1,3,136402,2363,93059,1744,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,1,3,221027,3733,91483,1359,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,1,3,43982,512,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,1,3,2164,47,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,1,3,1077,17,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,1,3,133098,2444,89732,1653,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,1,3,137218,2416,91798,1660,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,1,3,133835,2301,90854,1637,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,1,3,217883,3417,88686,1188,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,1,3,44073,664,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,1,3,2163,43,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,1,3,1078,19,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,1,3,129685,1759,86867,1195,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,1,3,132944,1741,87697,970,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,1,3,131625,2027,88681,1393,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,20,3,4186141,10871,1771013,4157,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,20,3,824360,1457,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,20,3,40227,101,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,20,3,20119,58,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,20,3,1670197,3446,865032,1694,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,20,3,2595652,5949,1750438,4039,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,20,3,2535789,5883,1730648,4129,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,20,3,5612774,12899,3197772,6554,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,20,3,825269,1904,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,20,3,40263,108,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,20,3,20137,71,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,20,3,1689247,3320,884382,1611,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,20,3,3983490,8319,3139045,6631,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,20,3,3942704,8339,3137731,6536,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,20,3,4186903,10724,1771546,4419,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,20,3,824584,1547,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,20,3,40302,106,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,20,3,20143,76,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,20,3,1669855,3438,865108,1697,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,20,3,2595468,5385,1750875,3778,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,20,3,2535855,5704,1731039,4083,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,20,3,4125667,10673,1710738,4049,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,20,3,824681,1653,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,20,3,40421,115,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,20,3,20132,66,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,20,3,2476053,6356,1671642,4287,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,20,3,2555963,6111,1710343,4129,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,20,3,2495945,6110,1690869,4371,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,20,3,4066025,10193,1649866,3218,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,20,3,825727,2346,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,20,3,40240,109,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,20,3,20144,68,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,20,3,2434789,4996,1629586,3158,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,20,3,2493520,4424,1648279,2522,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,20,3,2451415,3464,1647485,2232,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,P,mixed,cold,0,1,27745,27675,7000,6998,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,0,1,5528,5519,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,0,1,25,25,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,0,1,2935,2933,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,0,1,21,21,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,0,1,8744,8743,4788,4787,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,0,1,8673,8673,4828,4826,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,0,1,8394,8394,4590,4590,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,0,1,19047,19046,6909,6907,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,0,1,10275,10275,71,70,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,0,1,2966,2964,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,0,1,43,42,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,0,1,2702,2700,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,0,1,20,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,0,1,3833,3832,38,38,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,0,1,3892,3891,49,49,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,0,1,3869,3868,83,83,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,0,1,10617,10616,57,56,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,0,1,15925,15924,6141,6139,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,0,1,2692,2691,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,0,1,22,22,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,0,1,2540,2525,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,0,1,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,0,1,3814,3814,27,26,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,0,1,8254,8253,4407,4406,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,0,1,8248,8246,4382,4381,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,0,1,18053,18053,6832,6830,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,0,1,16473,16473,6361,6359,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,0,1,2639,2637,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,0,1,48,48,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,0,1,2485,2483,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,0,1,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,0,1,3876,3874,30,30,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,0,1,8563,8562,4585,4584,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,0,1,8668,8668,4604,4603,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,0,1,18213,18211,6769,6768,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,0,1,10422,10422,90,89,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,0,1,2470,2468,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,0,1,25,26,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,0,1,2467,2465,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,0,1,20,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,0,1,3933,3933,24,25,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,0,1,4025,4024,78,78,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,0,1,4010,4009,105,105,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,0,1,10742,10740,82,82,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,1,1,56137,16875,29868,6523,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,1,1,10028,2594,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,1,1,2156,33,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,1,1,5770,2586,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,1,1,1088,26,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,1,1,33013,8573,23786,4655,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,1,1,37086,8476,25623,4445,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,1,1,33731,8315,24614,4469,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,1,1,47724,19077,28506,7289,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,1,1,40132,11449,12880,133,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,1,1,9412,3038,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,1,1,2157,34,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,1,1,4997,2872,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,1,1,1088,26,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,1,1,20901,3938,11790,94,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,1,1,24286,4126,12836,115,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,1,1,22114,4077,12848,129,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,1,1,31658,11553,12829,132,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,1,1,61555,16927,35349,6671,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,1,1,10419,2993,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,1,1,2156,32,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,1,1,6012,2826,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,1,1,1089,27,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,1,1,17868,4056,8575,74,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,1,1,42669,8793,31267,4798,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,1,1,40558,8665,31389,4832,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,1,1,54463,19446,35117,7530,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,1,1,64753,20232,36818,8196,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,1,1,10613,3206,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,1,1,2158,39,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,1,1,6233,3076,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,1,1,1086,29,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,1,1,18106,4360,8518,80,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,1,1,43329,9393,31584,5147,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,1,1,41132,9343,31839,5329,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,1,1,54756,19766,34976,7412,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,1,1,48517,11368,21428,223,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,1,1,9516,3131,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,1,1,2160,36,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,1,1,5033,2913,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,1,1,1087,26,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,1,1,15778,4103,6430,65,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,1,1,33128,4424,21621,356,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,1,1,30722,4218,21541,345,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,1,1,40533,11931,21483,272,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,20,1,761045,18842,449365,8042,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,20,1,144759,4327,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,20,1,40179,55,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,20,1,63682,3295,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,20,1,20291,60,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,20,1,472414,10776,367267,5938,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,20,1,553433,11481,408069,6534,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,20,1,491778,10394,386857,5749,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,20,1,562485,20894,409112,7923,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,20,1,554948,13378,241000,302,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,20,1,125192,4832,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,20,1,40211,50,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,20,1,43318,3195,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,20,1,20100,38,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,20,1,326429,5175,221267,305,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,20,1,386248,5026,241000,319,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,20,1,346191,5061,241032,299,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,20,1,394206,13105,240895,210,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,20,1,865121,22497,550544,8827,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,20,1,144800,4206,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,20,1,40200,77,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,20,1,63484,3302,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,20,1,20229,59,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,20,1,266513,5275,161056,329,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,20,1,653095,11171,507894,6427,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,20,1,612653,10886,507468,6000,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,20,1,684907,22243,530743,8724,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,20,1,865848,23253,551172,9415,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,20,1,145714,5143,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,20,1,40337,103,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,20,1,63659,3401,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,20,1,20157,70,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,20,1,266537,5345,161057,297,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,20,1,653018,11169,507655,6209,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,20,1,614130,11695,508856,6742,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,20,1,684818,22204,531239,9130,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,20,1,716645,14146,402136,632,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,20,1,125234,4875,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,20,1,40174,63,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,20,1,43706,3586,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,20,1,20114,54,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,20,1,225918,5276,120433,83,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,20,1,546462,4815,401555,335,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,20,1,508121,5981,402816,951,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,20,1,557546,15267,402812,1180,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,A,mixed,cold,0,2,13035,13035,73,72,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,0,2,2981,2979,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,0,2,42,42,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,0,2,2743,2722,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,0,2,19,19,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,0,2,4114,4113,42,42,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,0,2,4065,4064,50,49,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,0,2,4012,4010,68,68,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,0,2,12510,12509,60,59,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,0,2,16903,16903,6882,6881,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,0,2,2843,2834,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,0,2,20,20,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,0,2,2705,2703,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,0,2,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,0,2,3971,3970,27,27,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,0,2,8468,8466,4466,4464,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,0,2,8275,8274,4343,4341,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,0,2,18582,18581,7178,7177,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,0,2,16993,16993,6415,6414,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,0,2,2627,2599,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,0,2,21,21,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,0,2,2478,2476,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,0,2,21,21,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,0,2,4005,4003,27,27,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,0,2,8623,8622,4610,4609,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,0,2,8425,8425,4428,4427,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,0,2,17891,17891,6700,6698,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,0,2,10203,10167,72,73,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,0,2,2460,2459,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,0,2,42,42,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,0,2,2447,2445,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,0,2,20,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,0,2,3967,3966,23,23,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,0,2,4055,4054,75,74,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,0,2,4038,4038,92,92,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,0,2,10595,10593,80,80,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,0,2,16142,16125,6149,6132,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,0,2,2524,2522,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,0,2,21,21,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,0,2,2448,2447,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,0,2,19,19,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,0,2,8416,8414,4461,4459,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,0,2,8390,8390,4514,4513,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,0,2,8305,8305,4392,4390,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,0,2,17285,17283,6707,6706,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,1,2,38956,10430,12899,210,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,1,2,8901,2550,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,1,2,2149,34,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,1,2,4559,2440,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,1,2,1087,28,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,1,2,21085,4102,11866,180,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,1,2,24526,4293,13066,231,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,1,2,22121,4193,12893,237,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,1,2,32601,12421,12973,188,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,1,2,62536,17975,36270,7554,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,1,2,10311,2964,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,1,2,2144,35,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,1,2,6035,2867,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,1,2,1086,36,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,1,2,18015,4290,8594,149,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,1,2,43743,9429,32274,5298,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,1,2,41126,9270,31490,5025,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,1,2,55259,20341,35052,7553,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,1,2,64572,19905,36580,7930,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,1,2,10588,3154,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,1,2,2160,37,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,1,2,6028,2842,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,1,2,1089,28,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,1,2,18093,4294,8609,120,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,1,2,43307,9341,31804,5271,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,1,2,41044,9283,31843,5390,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,1,2,54811,19833,34963,7416,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,1,2,48084,10947,21423,182,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,1,2,9592,3216,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,1,2,2158,34,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,1,2,4954,2829,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,1,2,1088,26,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,1,2,15835,4146,6434,62,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,1,2,32909,4236,21419,179,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,1,2,30703,4202,21394,204,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,1,2,40357,11731,21393,194,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,1,2,56168,16915,30282,6956,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,1,2,10134,2698,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,1,2,2168,40,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,1,2,5819,2633,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,1,2,1093,27,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,1,2,33153,8742,23818,4716,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,1,2,37378,8753,26056,4827,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,1,2,34225,8737,24953,4774,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,1,2,47600,19026,28924,7748,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,20,2,554842,12471,241646,558,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,20,2,125037,4644,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,20,2,40271,115,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,20,2,43370,3214,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,20,2,20124,59,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,20,2,326569,5218,221456,499,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,20,2,387190,5710,241468,563,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,20,2,346478,5228,241429,555,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,20,2,395373,13920,241575,595,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,20,2,865906,22499,551286,9132,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,20,2,145561,5003,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,20,2,40316,100,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,20,2,63403,3179,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,20,2,20128,60,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,20,2,266561,5330,161183,353,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,20,2,653967,11417,508858,6750,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,20,2,613799,11462,508718,6674,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,20,2,684492,21850,530630,8478,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,20,2,866188,22799,552396,9939,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,20,2,145188,4697,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,20,2,40295,94,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,20,2,63564,3401,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,20,2,20104,41,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,20,2,265978,5149,160704,205,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,20,2,653261,11300,507840,6323,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,20,2,613269,11289,508281,6625,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,20,2,685135,21947,531615,9051,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,20,2,717231,14524,402429,965,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,20,2,125535,5008,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,20,2,40230,68,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,20,2,43356,3133,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,20,2,20129,64,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,20,2,226159,5192,120791,288,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,20,2,548354,5969,402798,922,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,20,2,507890,5725,402668,923,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,20,2,556301,13857,402876,956,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,20,2,766162,22785,451427,9483,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,20,2,144774,4255,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,20,2,40241,92,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,20,2,63238,2994,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,20,2,20123,56,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,20,2,473078,10933,367878,6083,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,20,2,553393,10924,407795,6047,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,20,2,492843,10950,387686,6155,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,20,2,563025,20861,409667,8170,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,B-dir,mixed,cold,0,3,20791,20771,7938,7936,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,0,3,2947,2946,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,0,3,30,30,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,0,3,2846,2844,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,0,3,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,0,3,4434,4433,31,30,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,0,3,9054,9052,4995,4994,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,0,3,8893,8892,4969,4968,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,0,3,19967,19965,7518,7517,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,0,3,17492,17480,6727,6725,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,0,3,2580,2579,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,0,3,26,26,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,0,3,2505,2502,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,0,3,19,19,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,0,3,4026,4026,28,28,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,0,3,8745,8743,4707,4706,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,0,3,8596,8595,4682,4681,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,0,3,18158,18157,7015,7014,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,0,3,10776,10776,89,89,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,0,3,2875,2839,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,0,3,22,23,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,0,3,2628,2626,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,0,3,21,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,0,3,4029,4029,24,23,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,0,3,4132,4132,86,86,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,0,3,3979,3978,99,98,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,0,3,10593,10592,98,98,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,0,3,17129,17129,6548,6547,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,0,3,2864,2842,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,0,3,23,22,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,0,3,2625,2624,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,0,3,21,20,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,0,3,8449,8448,4380,4378,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,0,3,8755,8734,4689,4688,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,0,3,8459,8459,4529,4528,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,0,3,18584,18583,7124,7122,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,0,3,10462,10461,59,59,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,0,3,2643,2613,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,0,3,25,25,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,0,3,2512,2510,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,0,3,20,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,0,3,3957,3955,36,36,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,0,3,4106,4104,47,46,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,0,3,3970,3969,69,68,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,0,3,10510,10509,55,55,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,1,3,61805,17363,35298,6737,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,1,3,10170,2767,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,1,3,2158,36,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,1,3,5740,2557,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,1,3,1095,30,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,1,3,17826,4079,8563,75,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,1,3,42798,8890,31318,4830,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,1,3,40633,8844,31351,4866,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,1,3,54311,19379,34935,7413,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,1,3,62170,17763,35403,6851,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,1,3,10043,2659,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,1,3,2146,36,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,1,3,5739,2564,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,1,3,1090,29,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,1,3,17754,3971,8546,67,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,1,3,42849,8950,31369,4889,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,1,3,40714,8922,31405,4916,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,1,3,53936,19007,34751,7228,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,1,3,48222,11176,21323,196,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,1,3,9284,2931,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,1,3,2162,38,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,1,3,4739,2648,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,1,3,1090,29,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,1,3,15810,4130,6427,55,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,1,3,32833,4196,21405,191,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,1,3,31233,4323,21779,340,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,1,3,40845,12264,21346,203,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,1,3,56933,17663,30560,7217,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,1,3,10385,2953,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,1,3,2167,41,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,1,3,6029,2845,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,1,3,1099,37,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,1,3,33201,8819,23840,4765,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,1,3,37730,9093,26322,5084,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,1,3,34245,8779,24920,4762,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,1,3,48438,19811,28275,7093,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,1,3,40375,11822,12823,137,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,1,3,9790,3470,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,1,3,2158,36,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,1,3,5065,2944,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,1,3,1087,27,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,1,3,21085,4157,11721,92,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,1,3,24335,4221,12814,110,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,1,3,22235,4198,12874,142,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,1,3,32070,12022,12789,129,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,20,3,862649,19458,551029,8925,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,20,3,145074,4340,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,20,3,40275,102,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,20,3,63527,3276,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,20,3,20142,60,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,20,3,265977,5019,160975,318,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,20,3,653839,11077,508849,6764,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,20,3,613871,11270,508314,6332,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,20,3,684491,21702,530386,8396,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,20,3,867465,23959,551749,9568,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,20,3,145511,4906,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,20,3,40209,87,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,20,3,63612,3304,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,20,3,20118,55,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,20,3,266263,5259,161006,340,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,20,3,655552,12966,509875,7800,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,20,3,614019,11554,508720,6747,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,20,3,685511,22259,531480,9027,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,20,3,716645,14376,401414,261,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,20,3,126624,5992,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,20,3,40194,81,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,20,3,44179,3918,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,20,3,20127,60,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,20,3,225935,5184,120562,187,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,20,3,548646,5897,402958,922,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,20,3,508129,6002,402531,991,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,20,3,556880,14142,402822,915,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,20,3,767378,23433,451217,9086,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,20,3,145210,4532,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,20,3,40260,103,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,20,3,64880,4589,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,20,3,20139,74,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,20,3,473541,11518,368215,6523,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,20,3,554103,12278,408402,7091,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,20,3,493636,12124,388321,7104,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,20,3,564863,23197,410336,9139,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,20,3,558526,15971,242090,601,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,20,3,125190,4780,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,20,3,40519,93,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,20,3,43413,3302,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,20,3,20102,40,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,20,3,326600,5274,221315,496,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,20,3,387074,5635,241420,535,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,20,3,346813,5114,241636,572,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,20,3,394809,13420,241348,583,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,P,small-full,cold,0,1,681922,681850,172542,172538,60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
raw,P,small-full,whole,0,1,36003,36001,0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
raw,P,small-full,one_small,0,1,1752,1750,0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
raw,P,small-full,list,0,1,1781,1779,0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
raw,P,small-full,unchanged,0,1,284210,284209,138590,138588,40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
raw,P,small-full,small_edit,0,1,275871,275765,135616,135541,40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
raw,P,small-full,mtimes,0,1,276972,276970,135132,135129,40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
raw,A,small-full,cold,0,1,575600,575560,72953,72949,80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
raw,A,small-full,whole,0,1,78383,78381,0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
raw,A,small-full,one_small,0,1,2247,2246,0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
raw,A,small-full,list,0,1,2243,2242,0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
raw,A,small-full,unchanged,0,1,199131,199129,61684,61681,60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
raw,A,small-full,small_edit,0,1,197327,197278,61737,61734,60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
raw,A,small-full,mtimes,0,1,198879,198878,63431,63429,60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
raw,B-dir,small-full,cold,0,1,684348,683609,192089,192074,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,B-dir,small-full,whole,0,1,77170,77168,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,B-dir,small-full,one_small,0,1,1856,1855,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,B-dir,small-full,list,0,1,1852,1850,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,B-dir,small-full,unchanged,0,1,183424,183422,39174,39172,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,B-dir,small-full,small_edit,0,1,293496,293405,160684,160680,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,B-dir,small-full,mtimes,0,1,301602,301590,160622,160609,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,B-prefix,small-full,cold,0,1,703847,703460,202927,202900,60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
raw,B-prefix,small-full,whole,0,1,67865,67863,0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,one_small,0,1,1759,1758,0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,list,0,1,1810,1809,0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,unchanged,0,1,176981,176918,35904,35902,40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
raw,B-prefix,small-full,small_edit,0,1,303609,303606,165480,165477,40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
raw,B-prefix,small-full,mtimes,0,1,297690,297621,161198,161196,40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
raw,H-dir,small-full,cold,0,1,695399,695375,196385,196360,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,H-dir,small-full,whole,0,1,76138,76136,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,H-dir,small-full,one_small,0,1,1799,1798,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,H-dir,small-full,list,0,1,1821,1820,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,H-dir,small-full,unchanged,0,1,185972,185970,39878,39876,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,H-dir,small-full,small_edit,0,1,312799,312790,168825,168815,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,H-dir,small-full,mtimes,0,1,306657,306655,164492,164489,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,A,small-full,cold,0,2,590637,590348,77694,77602,80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
raw,A,small-full,whole,0,2,80238,80236,0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
raw,A,small-full,one_small,0,2,2216,2215,0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
raw,A,small-full,list,0,2,2219,2217,0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
raw,A,small-full,unchanged,0,2,206197,206195,64789,64787,60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
raw,A,small-full,small_edit,0,2,208527,208427,66223,66220,60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
raw,A,small-full,mtimes,0,2,220156,220155,73072,73068,60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
raw,B-dir,small-full,cold,0,2,723291,723102,204903,204899,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,B-dir,small-full,whole,0,2,78103,78101,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,B-dir,small-full,one_small,0,2,1906,1904,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,B-dir,small-full,list,0,2,1796,1796,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,B-dir,small-full,unchanged,0,2,185273,185271,39723,39720,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,B-dir,small-full,small_edit,0,2,314062,314059,170282,170279,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,B-dir,small-full,mtimes,0,2,313440,313409,169513,169481,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,B-prefix,small-full,cold,0,2,713192,712231,205262,205259,60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
raw,B-prefix,small-full,whole,0,2,69936,69934,0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,one_small,0,2,1786,1785,0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,list,0,2,1815,1814,0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,unchanged,0,2,186225,186223,39853,39851,40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
raw,B-prefix,small-full,small_edit,0,2,321110,321095,176890,176874,40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
raw,B-prefix,small-full,mtimes,0,2,321463,321448,172357,172353,40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
raw,H-dir,small-full,cold,0,2,732053,731958,208662,208575,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,H-dir,small-full,whole,0,2,79248,79245,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,H-dir,small-full,one_small,0,2,1811,1810,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,H-dir,small-full,list,0,2,1770,1768,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,H-dir,small-full,unchanged,0,2,189141,189102,40233,40231,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,H-dir,small-full,small_edit,0,2,317240,317239,171576,171573,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,H-dir,small-full,mtimes,0,2,306564,306540,163493,163490,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,P,small-full,cold,0,2,666651,666601,161409,161360,60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
raw,P,small-full,whole,0,2,36726,36724,0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
raw,P,small-full,one_small,0,2,1790,1789,0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
raw,P,small-full,list,0,2,1825,1824,0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
raw,P,small-full,unchanged,0,2,283480,283478,139872,139870,40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
raw,P,small-full,small_edit,0,2,283534,283532,140181,140178,40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
raw,P,small-full,mtimes,0,2,276986,276984,136443,136439,40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
raw,B-dir,small-full,cold,0,3,704969,704784,197311,197306,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,B-dir,small-full,whole,0,3,78175,78173,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,B-dir,small-full,one_small,0,3,1876,1875,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,B-dir,small-full,list,0,3,1858,1856,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,B-dir,small-full,unchanged,0,3,183660,183659,38966,38965,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,B-dir,small-full,small_edit,0,3,311526,311517,166637,166627,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,B-dir,small-full,mtimes,0,3,319331,319330,173165,173161,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,B-prefix,small-full,cold,0,3,723065,723026,209235,209231,60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
raw,B-prefix,small-full,whole,0,3,69351,69349,0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,one_small,0,3,1820,1819,0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,list,0,3,1810,1809,0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,unchanged,0,3,184810,184802,38157,38147,40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
raw,B-prefix,small-full,small_edit,0,3,310885,310874,168667,168654,40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
raw,B-prefix,small-full,mtimes,0,3,319205,319125,171397,171395,40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
raw,H-dir,small-full,cold,0,3,720285,720264,204255,204244,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,H-dir,small-full,whole,0,3,77373,77364,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,H-dir,small-full,one_small,0,3,1850,1849,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,H-dir,small-full,list,0,3,1843,1842,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,H-dir,small-full,unchanged,0,3,182384,182382,37416,37414,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,H-dir,small-full,small_edit,0,3,315421,315408,170120,170106,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,H-dir,small-full,mtimes,0,3,301455,301384,160704,160658,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,P,small-full,cold,0,3,654336,654257,157792,157789,60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
raw,P,small-full,whole,0,3,37112,37110,0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
raw,P,small-full,one_small,0,3,1779,1778,0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
raw,P,small-full,list,0,3,1790,1789,0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
raw,P,small-full,unchanged,0,3,287358,287341,143452,143433,40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
raw,P,small-full,small_edit,0,3,275642,275640,135631,135629,40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
raw,P,small-full,mtimes,0,3,269467,269465,133312,133309,40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
raw,A,small-full,cold,0,3,566551,566539,68964,68961,80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
raw,A,small-full,whole,0,3,75672,75670,0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
raw,A,small-full,one_small,0,3,2302,2301,0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
raw,A,small-full,list,0,3,2296,2295,0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
raw,A,small-full,unchanged,0,3,200175,200174,63328,63325,60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
raw,A,small-full,small_edit,0,3,196878,196876,62091,62089,60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
raw,A,small-full,mtimes,0,3,194577,194576,62029,62025,60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
raw,P,mixed-full,cold,0,1,2749236,2748293,792932,792903,6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
raw,P,mixed-full,whole,0,1,519298,519293,0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_small,0,1,322,322,0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_large,0,1,3234,3233,0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
raw,P,mixed-full,list,0,1,292,292,0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
raw,P,mixed-full,unchanged,0,1,1110846,1110666,525973,525967,4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
raw,P,mixed-full,small_edit,0,1,1108808,1108707,525685,525607,4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
raw,P,mixed-full,mtimes,0,1,1115467,1115442,526684,526671,4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
raw,P,mixed-full,middle_edit,0,1,1118385,1118273,525029,524920,4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
raw,A,mixed-full,cold,0,1,1818899,1816693,8164,8162,8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
raw,A,mixed-full,whole,0,1,697340,697334,0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_small,0,1,375,375,0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_large,0,1,3595,3593,0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
raw,A,mixed-full,list,0,1,354,354,0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
raw,A,mixed-full,unchanged,0,1,580345,580217,7130,7128,6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
raw,A,mixed-full,small_edit,0,1,583056,583013,7175,7173,6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
raw,A,mixed-full,mtimes,0,1,584853,584841,7246,7240,6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
raw,A,mixed-full,middle_edit,0,1,592387,592382,7512,7510,6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
raw,B-dir,mixed-full,cold,0,1,2579823,2576963,813210,813058,6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
raw,B-dir,mixed-full,whole,0,1,393711,393707,0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_small,0,1,297,297,0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_large,0,1,3270,3268,0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,list,0,1,283,282,0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,unchanged,0,1,576442,576413,4245,4244,4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
raw,B-dir,mixed-full,small_edit,0,1,1122645,1122580,544529,544517,4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
raw,B-dir,mixed-full,mtimes,0,1,1137160,1137125,548813,548782,4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
raw,B-dir,mixed-full,middle_edit,0,1,1134181,1134074,547004,546908,4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
raw,B-prefix,mixed-full,cold,0,1,2606474,2603776,819673,819524,6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
raw,B-prefix,mixed-full,whole,0,1,400156,400132,0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_small,0,1,313,313,0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_large,0,1,3254,3252,0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,list,0,1,289,289,0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,unchanged,0,1,579659,579566,4608,4606,4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
raw,B-prefix,mixed-full,small_edit,0,1,1119501,1119196,544917,544614,4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
raw,B-prefix,mixed-full,mtimes,0,1,1117783,1117727,545110,545057,4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
raw,B-prefix,mixed-full,middle_edit,0,1,1125229,1125206,546173,546153,4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
raw,H-dir,mixed-full,cold,0,1,1790178,1787429,20639,20637,6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
raw,H-dir,mixed-full,whole,0,1,694940,694927,0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_small,0,1,307,307,0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_large,0,1,3529,3528,0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,list,0,1,301,302,0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,unchanged,0,1,579196,579162,3816,3814,4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
raw,H-dir,mixed-full,small_edit,0,1,593073,592983,17647,17645,4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
raw,H-dir,mixed-full,mtimes,0,1,592477,592208,17372,17370,4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
raw,H-dir,mixed-full,middle_edit,0,1,606835,606667,17825,17823,4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
raw,A,mixed-full,cold,0,2,1808733,1806750,7800,7712,8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
raw,A,mixed-full,whole,0,2,737874,737531,0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_small,0,2,389,389,0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_large,0,2,3429,3427,0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
raw,A,mixed-full,list,0,2,352,351,0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
raw,A,mixed-full,unchanged,0,2,584399,584394,7278,7275,6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
raw,A,mixed-full,small_edit,0,2,584743,584676,7240,7238,6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
raw,A,mixed-full,mtimes,0,2,590280,590220,7222,7220,6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
raw,A,mixed-full,middle_edit,0,2,593593,593499,7763,7762,6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
raw,B-dir,mixed-full,cold,0,2,2574596,2573005,816250,815992,6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
raw,B-dir,mixed-full,whole,0,2,402834,402830,0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_small,0,2,297,296,0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_large,0,2,3472,3471,0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,list,0,2,281,281,0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,unchanged,0,2,574655,574642,4289,4287,4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
raw,B-dir,mixed-full,small_edit,0,2,1122212,1122137,545644,545620,4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
raw,B-dir,mixed-full,mtimes,0,2,1119875,1119861,545864,545851,4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
raw,B-dir,mixed-full,middle_edit,0,2,1130496,1130308,547905,547884,4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
raw,B-prefix,mixed-full,cold,0,2,2586625,2584455,815625,814910,6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
raw,B-prefix,mixed-full,whole,0,2,412294,412290,0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_small,0,2,319,319,0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_large,0,2,3467,3465,0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,list,0,2,298,297,0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,unchanged,0,2,578873,578858,4468,4466,4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
raw,B-prefix,mixed-full,small_edit,0,2,1131917,1131149,543269,543122,4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
raw,B-prefix,mixed-full,mtimes,0,2,1118098,1118045,540754,540748,4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
raw,B-prefix,mixed-full,middle_edit,0,2,1132384,1132361,545791,545779,4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
raw,H-dir,mixed-full,cold,0,2,1789077,1787651,20492,20253,6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
raw,H-dir,mixed-full,whole,0,2,706809,706783,0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_small,0,2,336,336,0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_large,0,2,3503,3502,0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,list,0,2,317,316,0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,unchanged,0,2,580529,580524,3927,3924,4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
raw,H-dir,mixed-full,small_edit,0,2,593293,593112,17719,17717,4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
raw,H-dir,mixed-full,mtimes,0,2,587154,587023,17471,17469,4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
raw,H-dir,mixed-full,middle_edit,0,2,601014,600999,17938,17936,4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
raw,P,mixed-full,cold,0,2,2600349,2599048,823411,823385,6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
raw,P,mixed-full,whole,0,2,413129,413125,0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_small,0,2,313,312,0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_large,0,2,3242,3241,0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
raw,P,mixed-full,list,0,2,281,281,0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
raw,P,mixed-full,unchanged,0,2,1137350,1137332,550405,550400,4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
raw,P,mixed-full,small_edit,0,2,1134470,1134431,549889,549860,4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
raw,P,mixed-full,mtimes,0,2,1137679,1137657,549863,549850,4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
raw,P,mixed-full,middle_edit,0,2,1145410,1145369,547666,547641,4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
raw,B-dir,mixed-full,cold,0,3,2642962,2641311,827777,827440,6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
raw,B-dir,mixed-full,whole,0,3,403614,403502,0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_small,0,3,321,321,0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_large,0,3,3380,3379,0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,list,0,3,294,294,0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,unchanged,0,3,584035,583860,4269,4267,4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
raw,B-dir,mixed-full,small_edit,0,3,1122353,1122011,547500,547408,4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
raw,B-dir,mixed-full,mtimes,0,3,1121653,1121320,547384,547293,4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
raw,B-dir,mixed-full,middle_edit,0,3,1132597,1132190,547660,547498,4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
raw,B-prefix,mixed-full,cold,0,3,2614342,2612196,831954,831605,6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
raw,B-prefix,mixed-full,whole,0,3,407809,407754,0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_small,0,3,298,298,0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_large,0,3,3382,3381,0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,list,0,3,309,309,0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,unchanged,0,3,582887,582882,4561,4559,4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
raw,B-prefix,mixed-full,small_edit,0,3,1122758,1122546,549375,549359,4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
raw,B-prefix,mixed-full,mtimes,0,3,1125896,1125580,549046,549003,4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
raw,B-prefix,mixed-full,middle_edit,0,3,1144197,1143922,551081,551069,4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
raw,H-dir,mixed-full,cold,0,3,1828088,1825270,20944,20941,6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
raw,H-dir,mixed-full,whole,0,3,716544,716367,0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_small,0,3,322,322,0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_large,0,3,3511,3510,0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,list,0,3,308,307,0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,unchanged,0,3,581136,580881,4006,4004,4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
raw,H-dir,mixed-full,small_edit,0,3,595132,594848,17713,17712,4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
raw,H-dir,mixed-full,mtimes,0,3,615075,614782,17582,17580,4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
raw,H-dir,mixed-full,middle_edit,0,3,611278,611273,17906,17904,4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
raw,P,mixed-full,cold,0,3,2613318,2611424,817698,817683,6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
raw,P,mixed-full,whole,0,3,403010,402998,0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_small,0,3,299,299,0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_large,0,3,3605,3604,0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
raw,P,mixed-full,list,0,3,302,301,0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
raw,P,mixed-full,unchanged,0,3,1131324,1131263,547252,547226,4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
raw,P,mixed-full,small_edit,0,3,1129620,1129596,549059,549037,4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
raw,P,mixed-full,mtimes,0,3,1131325,1131310,549180,549168,4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
raw,P,mixed-full,middle_edit,0,3,1143562,1143407,552757,552699,4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
raw,A,mixed-full,cold,0,3,1837385,1835790,8646,8643,8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
raw,A,mixed-full,whole,0,3,732095,731946,0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_small,0,3,396,397,0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_large,0,3,3520,3518,0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
raw,A,mixed-full,list,0,3,361,361,0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
raw,A,mixed-full,unchanged,0,3,586529,586423,7296,7294,6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
raw,A,mixed-full,small_edit,0,3,587830,587558,7240,7239,6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
raw,A,mixed-full,mtimes,0,3,585047,584701,7327,7325,6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
raw,A,mixed-full,middle_edit,0,3,597401,597035,7853,7851,6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
end elapsed_s=465.628 load1=10.84
```

</details>
