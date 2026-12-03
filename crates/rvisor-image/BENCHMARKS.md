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

The digest transport uploads missing files under their per-file content ids. This comparison varies the receiver’s commit layout. The HTTP receiver uses H-dir for digest commits. Tar ingest retains its path-order packing. Each transport reproduces its context ID for a given tree and layout options. Both preserve the file bytes and manifest metadata even when their RVIM IDs differ. The two-machine transport baseline is in [the context upload record](../rvisor-bench/BENCHMARKS.md#build-context-upload-one-tar-stream-against-per-file-digests-client-and-receiver-on-two-machines-context_uploadrunpy).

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
nice -n 19 timeout 25m cargo bench -p rvisor-image --bench context_layout -- --scale 0.002 --full-zero
```

The run was made at `82ddbd831`, a commit of this change's first branch, on the head of #2362 before that merged. The change as merged carries the same `benches/context_layout.rs` (SHA-256 `c4d6c8aeb00e75c43a2662ded081893ba0c91ed49460dc2dda578459a31b2a66`, equal to the copy on the build host). The upload, direct ImageReader and pager tables all come from this invocation. It replaces the upload and direct-reader measurements originally recorded at `8cf9ca1a`. Rust 1.100.0 (`0ef1bc386 2026-11-09`), optimized bench profile. Shared 192-vCPU x86-64 cloud VM, Intel Xeon 6975P-C with two threads per core, 371.7 GiB RAM, Ubuntu 24.04.5 LTS and Linux 7.0.0-1017-aws. All sources, edited files and `LocalDirStore` blobs reside in a fresh temporary directory on the host’s memory file system under `/dev/shm`, removed on drop. The shell used `CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0` and a 65,536 soft file descriptor limit.

Full scale uses the seed-1 file size distributions and directory layout from the two-machine harness, with generated repeating text and deterministic pseudorandom binary bytes. It has 20,000 text files (1–8 KiB) on small, and 2,000 text files plus 40 binary files (4–64 MiB) on mixed. Scale 0.002 has 40 text files on small and four text files plus one full-sized binary on mixed. It retains multiple directory groups. The full-size supplement measures zero added latency. At the other delays the smaller population keeps actual per-request sleeps practical. File sizes match the seed-1 distributions exactly. The text and binary generators produce different bytes from the transport harness. Both mixed samples retain an above-cap binary. Manifest modes are 0644 for files and 0755 for directories. The two manifest mtimes are 1 and 2 seconds.

Each candidate starts with a fresh store and memo for each repetition, tree and latency. Candidate order rotates over three repetitions. The scenarios run in sequence on that store. The unchanged manifest reverses submission order. The small edit flips one byte of one text file. The mtimes scenario changes every explicitly submitted timestamp and preserves that edit. The middle edit then flips one byte in the middle of one binary file. All uploads scan and hash the source files, call `missing`, stream the requested frames through `put_files` and commit. Whole-upload process CPU and wall time include the scan and all three library calls. Separate clocks measure commit alone. Each scenario verifies the bytes of every image file against its source outside the timed interval. Fresh uploads reverse frame and manifest order on alternating repetitions and must reproduce every image id.

The store wrapper sleeps once per primitive call at 1 or 20 ms, and calls through immediately at zero. The 0/1/20 ms rows model local, same-zone and object-store request overhead on the same tmpfs backend. Calls are serial, including range reads. HEAD counts include the uploader’s duplicate checks and the finalizer’s statistics. Bytes count payloads crossing the store interface, including index bytes. The upload checks its new-byte accounting against PUT payloads. The four read operations each load and verify the index afresh after cold commit, then read each complete file into memory one at a time, read one complete small or large file, or traverse all directory entries. The underlying tmpfs page cache and the local store’s descriptor cache are shared by the four operations. Source I/O, correctness checks outside the timer and filesystem allocation overhead add no store requests.

The upload and direct-reader rows cover a single process and its own concurrency. They do not measure a real object store, network transfer, pager cache hits, disk latency, arm64, full tree timings at the two injected delays or a complete Dockerfile build.

The invocation produced 960 upload and direct-reader observations and 2,160 pager observations, summarized in 320 and 720 rows respectively. The benchmark took 977.431 s including corpus generation and verification (979.56 s for the Cargo command including compilation). The one-minute load average was 37.75 at the start and 32.28 at the end. A second run of the same command, on the same host with this change's tree over `main` `a574b353`, took 967.874 s (load 33.91 at the start, 13.72 at the end) and gave the same value in every count and byte column of all 3,120 observations. Its timings are not recorded.

### Upload and unchanged commit at zero added latency

Byte columns are new store payload bytes for the whole upload. Unchanged commit read B includes both file and index bytes. Timings throughout the tables are medians with [minimum–maximum] over three runs. A single value means all three agree in the underlying integer units. The complete tables below also give commit and whole-upload CPU, wall, operation counts and bytes at every delay.

| Tree | Layout | Cold B | Small edit B | Mtimes B | Middle edit B | Unchanged commit CPU ms | Unchanged commit wall ms | Unchanged commit read B |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| small-full | P | 166,003,045 | 10,703,700 | 2,312,579 | — | 148.47 [147.60–157.28] | 148.47 [147.60–157.28] | 81,845,233 |
| small-full | A | 84,817,482 | 2,975,309 | 2,972,249 | — | 80.94 [74.17–83.05] | 80.95 [74.17–83.05] | 0 |
| small-full | B-dir | 166,015,255 | 2,557,888 | 2,324,789 | — | 39.99 [39.84–41.63] | 40.08 [39.84–41.64] | 2,324,789 |
| small-full | B-prefix | 166,011,163 | 2,922,349 | 2,320,697 | — | 40.88 [40.78–42.51] | 40.88 [40.79–42.54] | 2,320,697 |
| small-full | H-dir | 166,015,255 | 2,557,888 | 2,324,789 | — | 40.38 [40.13–40.58] | 40.38 [40.13–40.58] | 2,324,789 |
| mixed-full | P | 2,304,229,023 | 8,498,807 | 244,180 | 19,537,565 | 533.23 [505.17–546.44] | 533.37 [505.36–546.53] | 1,145,420,170 |
| mixed-full | A | 1,158,868,208 | 307,356 | 303,535 | 11,208,312 | 7.57 [7.47–7.64] | 7.57 [7.48–7.64] | 0 |
| mixed-full | B-dir | 2,304,230,277 | 461,651 | 245,434 | 19,538,819 | 4.45 [4.31–4.61] | 4.45 [4.31–4.62] | 245,434 |
| mixed-full | B-prefix | 2,304,237,438 | 298,164 | 252,595 | 19,545,980 | 4.88 [4.79–4.97] | 4.88 [4.79–4.98] | 252,595 |
| mixed-full | H-dir | 1,167,054,301 | 455,039 | 238,822 | 11,143,599 | 4.22 [4.16–4.23] | 4.22 [4.16–4.24] | 238,822 |
| small | P | 339,808 | 175,491 | 5,054 | — | 0.39 [0.37–0.40] | 0.39 [0.37–0.40] | 167,377 |
| small | A | 173,718 | 9,401 | 6,341 | — | 0.14 [0.13–0.15] | 0.14 [0.13–0.15] | 0 |
| small | B-dir | 339,841 | 83,247 | 5,087 | — | 0.07 [0.07–0.08] | 0.07 [0.07–0.08] | 5,087 |
| small | B-prefix | 198,319 | 9,302 | 6,242 | — | 0.07 [0.07–0.07] | 0.07 [0.07–0.07] | 6,242 |
| small | H-dir | 339,841 | 83,247 | 5,087 | — | 0.07 [0.06–0.07] | 0.07 [0.06–0.07] | 5,087 |
| mixed | P | 21,837,198 | 18,310 | 1,334 | 19,294,719 | 4.92 [4.80–5.00] | 4.93 [4.80–5.00] | 10,917,932 |
| mixed | A | 10,919,308 | 5,197 | 1,376 | 10,906,153 | 0.05 [0.05–0.07] | 0.05 [0.05–0.07] | 0 |
| mixed | B-dir | 21,824,142 | 5,254 | 1,433 | 19,294,818 | 0.03 [0.03–0.03] | 0.03 [0.03–0.03] | 1,433 |
| mixed | B-prefix | 21,824,142 | 5,254 | 1,433 | 19,294,818 | 0.03 [0.03–0.03] | 0.03 [0.03–0.03] | 1,433 |
| mixed | H-dir | 10,919,308 | 5,197 | 1,376 | 10,906,153 | 0.03 [0.03–0.03] | 0.03 [0.03–0.03] | 1,376 |

### ImageReader costs

Each read includes its own index GET. Listing walks all directories. A dash means the small tree has no large file.

| Tree | Layout | Delay ms | Whole ms | One small ms | One large ms | List ms | Requests (whole / small / large / list) | Whole fetched B |
|---|---|---:|---:|---:|---:|---:|---|---:|
| small-full | P | 0 | 37.13 [36.83–39.33] | 1.87 [1.78–2.01] | — | 1.81 [1.80–1.86] | 20,001 / 2 / — / 1 | 84,157,812 |
| small-full | A | 0 | 85.46 [80.30–87.17] | 2.34 [2.30–2.47] | — | 2.26 [2.26–2.26] | 20,001 / 2 / — / 1 | 84,817,482 |
| small-full | B-dir | 0 | 79.20 [78.96–83.21] | 1.81 [1.81–1.91] | — | 1.81 [1.80–1.90] | 20,001 / 2 / — / 1 | 84,170,022 |
| small-full | B-prefix | 0 | 69.86 [68.31–70.18] | 1.87 [1.81–1.87] | — | 1.82 [1.80–1.83] | 20,001 / 2 / — / 1 | 84,165,930 |
| small-full | H-dir | 0 | 78.88 [78.54–80.08] | 1.83 [1.78–1.85] | — | 1.82 [1.78–1.82] | 20,001 / 2 / — / 1 | 84,170,022 |
| mixed-full | P | 0 | 447.70 [436.01–459.29] | 0.30 [0.30–0.34] | 3.32 [3.06–3.51] | 0.30 [0.29–0.30] | 2,157 / 2 / 3 / 1 | 1,158,808,853 |
| mixed-full | A | 0 | 741.92 [727.90–749.89] | 0.38 [0.38–0.39] | 3.59 [3.25–3.64] | 0.36 [0.35–0.36] | 2,041 / 2 / 2 / 1 | 1,158,868,208 |
| mixed-full | B-dir | 0 | 438.14 [432.92–480.73] | 0.32 [0.30–0.33] | 3.27 [3.23–3.54] | 0.30 [0.29–0.32] | 2,157 / 2 / 3 / 1 | 1,158,810,107 |
| mixed-full | B-prefix | 0 | 500.02 [479.61–514.25] | 0.32 [0.31–0.33] | 3.68 [3.58–3.75] | 0.30 [0.29–0.31] | 2,157 / 2 / 3 / 1 | 1,158,817,268 |
| mixed-full | H-dir | 0 | 713.83 [688.64–735.04] | 0.33 [0.30–0.34] | 3.51 [3.36–3.65] | 0.31 [0.29–0.32] | 2,041 / 2 / 2 / 1 | 1,158,803,495 |
| small | P | 0 | 0.05 [0.05–0.06] | 0.01 | — | 0.01 [0.01–0.01] | 41 / 2 / — / 1 | 172,431 |
| small | P | 1 | 43.76 [43.72–43.95] | 2.17 [2.15–2.17] | — | 1.09 [1.07–1.09] | 41 / 2 / — / 1 | 172,431 |
| small | P | 20 | 825.11 [824.84–825.38] | 40.29 [40.25–40.29] | — | 20.16 [20.13–20.17] | 41 / 2 / — / 1 | 172,431 |
| small | A | 0 | 0.12 [0.11–0.13] | 0.01 [0.01–0.01] | — | 0.01 | 41 / 2 / — / 1 | 173,718 |
| small | A | 1 | 43.93 [43.78–44.00] | 2.14 [2.10–2.15] | — | 1.08 [1.08–1.08] | 41 / 2 / — / 1 | 173,718 |
| small | A | 20 | 826.04 [825.81–826.30] | 40.25 [40.24–40.27] | — | 20.18 [20.17–20.20] | 41 / 2 / — / 1 | 173,718 |
| small | B-dir | 0 | 0.06 [0.06–0.06] | 0.01 | — | 0.01 | 41 / 2 / — / 1 | 172,464 |
| small | B-dir | 1 | 43.71 [43.60–44.17] | 2.16 [2.14–2.16] | — | 1.07 [1.07–1.08] | 41 / 2 / — / 1 | 172,464 |
| small | B-dir | 20 | 825.40 [824.62–825.47] | 40.27 [40.17–40.37] | — | 20.19 [20.11–20.26] | 41 / 2 / — / 1 | 172,464 |
| small | B-prefix | 0 | 0.11 [0.11–0.11] | 0.01 [0.01–0.01] | — | 0.01 | 41 / 2 / — / 1 | 173,619 |
| small | B-prefix | 1 | 43.77 [43.77–43.90] | 2.14 [2.14–2.14] | — | 1.07 [1.07–1.08] | 41 / 2 / — / 1 | 173,619 |
| small | B-prefix | 20 | 825.72 [825.59–825.90] | 40.23 [40.20–40.24] | — | 20.19 [20.13–20.23] | 41 / 2 / — / 1 | 173,619 |
| small | H-dir | 0 | 0.06 [0.06–0.06] | 0.01 | — | 0.01 | 41 / 2 / — / 1 | 172,464 |
| small | H-dir | 1 | 43.75 [43.62–43.92] | 2.14 [2.14–2.15] | — | 1.07 [1.07–1.07] | 41 / 2 / — / 1 | 172,464 |
| small | H-dir | 20 | 825.45 [825.33–825.70] | 40.29 [40.23–40.35] | — | 20.15 [20.15–20.16] | 41 / 2 / — / 1 | 172,464 |
| mixed | P | 0 | 2.72 [2.61–4.88] | 0.02 [0.02–0.03] | 2.62 [2.52–2.88] | 0.02 | 7 / 2 / 3 / 1 | 10,919,266 |
| mixed | P | 1 | 10.18 [10.11–10.19] | 2.15 [2.15–2.37] | 5.74 [5.71–5.74] | 1.09 [1.08–1.14] | 7 / 2 / 3 / 1 | 10,919,266 |
| mixed | P | 20 | 144.60 [143.55–146.07] | 40.26 [40.18–40.29] | 63.42 [63.12–66.11] | 20.12 [20.11–20.16] | 7 / 2 / 3 / 1 | 10,919,266 |
| mixed | A | 0 | 2.48 [2.46–3.00] | 0.02 [0.02–0.05] | 2.43 [2.41–2.85] | 0.02 [0.02–0.02] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | A | 1 | 9.02 [8.79–9.54] | 2.16 [2.15–2.22] | 4.70 [4.55–5.07] | 1.08 [1.07–1.11] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | A | 20 | 125.07 [124.37–127.59] | 40.27 [40.25–40.30] | 43.20 [43.15–72.75] | 20.16 [20.13–20.20] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | B-dir | 0 | 2.61 [2.48–3.20] | 0.03 [0.02–0.05] | 2.54 [2.43–2.92] | 0.02 [0.02–0.02] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-dir | 1 | 10.06 [9.86–10.39] | 2.15 [2.15–2.16] | 5.70 [5.59–6.23] | 1.09 [1.08–1.12] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-dir | 20 | 145.11 [144.78–145.34] | 40.31 [40.21–40.35] | 63.40 [63.27–63.63] | 20.12 [20.12–20.16] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-prefix | 0 | 2.47 [2.44–2.53] | 0.02 [0.02–0.05] | 2.48 [2.40–2.52] | 0.02 [0.02–0.02] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-prefix | 1 | 10.11 [9.83–10.38] | 2.15 [2.15–2.16] | 5.74 [5.69–5.89] | 1.09 [1.08–1.10] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | B-prefix | 20 | 144.96 [144.82–145.52] | 40.23 [40.21–40.28] | 63.39 [63.34–63.67] | 20.14 [20.14–20.17] | 7 / 2 / 3 / 1 | 10,919,365 |
| mixed | H-dir | 0 | 2.71 [2.52–2.77] | 0.02 [0.02–0.02] | 2.58 [2.49–2.73] | 0.02 [0.02–0.02] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | H-dir | 1 | 9.25 [9.18–9.40] | 2.16 [2.11–2.25] | 4.93 [4.87–5.02] | 1.08 [1.08–1.08] | 6 / 2 / 2 / 1 | 10,919,308 |
| mixed | H-dir | 20 | 125.56 [125.11–125.68] | 40.30 [40.22–40.36] | 43.27 [43.20–43.88] | 20.12 [20.12–20.13] | 6 / 2 / 2 / 1 | 10,919,308 |

### What the rows show

A one-file edit in full small wrote 10.21 MiB with P, 2.84 MiB with A, 2.44 MiB with directory packing (B-dir and H-dir), and 2.79 MiB with B-prefix. A wrote the uploaded change and a larger index containing one reference per distinct nonempty file. Both grouping schemes reduced the new pack bytes for this edit. B-dir and H-dir wrote one pack and the index. With B-prefix the edited file left one digest group and joined another, so that commit wrote two packs and the index. The edit is a memo miss: both B layouts and H read all 81,845,233 B of small files again to rebuild their groups, as P did, and A read none.

Cold storage on full mixed was 2.15 GiB with P and both B layouts, 1.08 GiB with A, and 1.09 GiB with H-dir. The middle edit wrote 18.63–18.64 MiB with P and B, 10.69 MiB with A, and 10.63 MiB with H-dir. A and H referenced the new upload directly.

At 20 ms on scaled small, every direct ImageReader whole read made 41 requests (one index GET and 40 ranges). On scaled mixed, P and both B layouts used seven requests. A and H used six because the selected binary fit in one direct extent. Listing fetched one index for every layout. Its byte size depended on the number of distinct references.

Every unchanged upload wrote zero bytes. P read 1,145,420,170 of the 1,158,564,673 file bytes on full mixed. The other 13,144,503 B are two binaries between the pack threshold and the 8 MiB cap: P and both B layouts reference those uploads as they are, on the cold commit as well, so the data blobs they store cold are that much short of twice the file bytes. Each layout's index comes on top: P's cold total is 12,900,323 B short of twice the file bytes, its index being 244,180 B. A read zero store payload bytes. Both B layouts and H fetched only their index on the memo hit. Their serial HEADs to validate inputs and derived blobs still contributed to elapsed time at positive latency.

An mtime-only change updates inode records in the RVIM payload. Its new hash addresses a new complete index. All layouts issued exactly one PUT for that scenario and reused all data blobs. The “Mtimes B” column gives the exact index size for each layout. On full small it ranged from 2,312,579 B (P) to 2,972,249 B (A). On full mixed it ranged from 238,822 B (H-dir) to 303,535 B (A). The context needs the source times under the approved COPY/ADD semantics. A cache miss copies the incoming timestamps and a hit reuses the timestamps of the cached layer. The lookup key ignores source mtimes in both cases. [Build key implementation](src/build.rs) · [#1661](https://github.com/motivic-ai/rvisor/issues/1661) · [#1755](https://github.com/motivic-ai/rvisor/pull/1755)

**What was decided.** H-dir is the default for digest-transport commits. In the full mixed upload rows, referencing large uploads directly reduces cold storage and the bytes a middle edit writes. In the full small pager rows, directory packs keep the cold request count below A’s for a directory and for a whole-tree read. P still uses the fewest requests for a whole small tree. A changed manifest still rereads every small file, and which unreferenced uploads survive collection remains open. [Upload rows](#upload-and-unchanged-commit-at-zero-added-latency) · [Pager rows](#what-the-pager-rows-show) · [Decision on #1804](https://github.com/motivic-ai/rvisor/issues/1804)

### Worker pager reads of the committed context

For each cold commit, this arm connects the warden’s `PagerClientBlobStore` to a `PagerDaemon` over a temporary Unix socket. It uses the worker’s ring protocol, verified cache file descriptors and client-side span cache. Both ends run in the benchmark process, so process CPU includes both ends. Daemon startup and connection setup finish before the timer starts. The daemon uses `PagerConfig::new` with its default 8 MiB fill unit (one default-cap blob, clipped at the tail) and eager verification. A second configuration sets the fill unit to 256 KiB. The order of the two configurations reverses on the middle repetition. Both use an 8 GiB cache budget that also covers the per-job rounded charges for 20,000 small files. Every pass checks the daemon’s eviction count. [Client adapter](../rvisor-worker-pager/src/store_adapter.rs) · [daemon configuration](../rvisor-worker-pager/src/daemon.rs) · [cache and accounting](../rvisor-worker-pager/src/cache.rs)

Each operation starts with a fresh cache directory, daemon and client. **Cold** loads the index and reads the selected complete files. **Warm** reloads the index and repeats the same file sequence on that client and daemon with the previously filled units present. The client retains at most 256 open blob descriptors and their verified spans. A warm read can still issue a ring resolve when a descriptor has left the client cache. Generated sources, the upstream store and pager cache were on tmpfs. Host page residency was not sampled.

The two whole reads use lexical path order and a fixed Fisher–Yates permutation of that order (xorshift64, seed 1). The directory contains the first text file in lexical order. It is `d00/s00` on small and `src/pkg00` on mixed. The single-file cases use that text file and the lexically first binary, where present. Timing includes loading and verifying the index, resolving paths, reading the files and comparing every returned byte against an in-memory copy of the generated input. Cache statistics and upstream counters are sampled outside the timer.

At positive injected latency the upstream wrapper sleeps once per sidecar lookup, HEAD, GET or range GET. It forwards sidecar lookups to the actual store left by the commit. Every lookup missed on every cold whole-context scan, including the scans of A’s uploads, the P/B/H packs and all five layouts’ indexes. On first touch of each raw blob, the pager looked for a sidecar, issued a HEAD, read a prefix of up to 8,192 B by range, and fetched the whole blob to derive and verify a manifest. It then fetched and verified the required units by range. The derived manifest lives in the pager cache. The raw rows distinguish whole GETs from fills and include probe bytes in range traffic. In the store implementation used here, writing a leaf-manifest sidecar takes a separate call from the ordinary blob PUT used for uploads, packs and indexes. [Local store](../rvisor-blob/src/store.rs) · [digest upload](src/context_upload.rs)

In the raw and median tables, upstream requests are `sidecar + head + get + range`, and upstream payload bytes are `sidecar_B + get_B + range_B`. The daemon’s `fill` and `fill_B` are the unit-fetch subset of the range counters. `resolves`, `local_span_hits` and `pager_read_B` are per-pass client adapter deltas. `cache_blob_files` counts cached blob payload files, and `cache_accounted_B` is the daemon’s end-of-pass byte accounting for those files, including allocation rounding. It excludes manifest, presence and other bookkeeping files. `file_requested_B` counts the logical file bytes requested. Dividing upstream bytes by this column includes the cost of loading the index in the numerator. For a denominator that also includes the index, use `pager_read_B`.

#### What the pager rows show

The full trees below ran at zero added latency with the default 8 MiB fill unit. Request and byte totals in the three cold columns were identical in all three repetitions. **Every warm pass made zero upstream requests and fetched zero upstream bytes**, including both whole read orders, the directory and each single-file read, across all trees and delays. Wall times are for the path-order scan, in ms as median [minimum–maximum].

| Full tree | Layout | Whole cold requests / B | Directory cold requests / B | One small cold requests / B | Whole cold wall ms | Whole warm wall ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| small | P | 55 / 168,405,736 | 10 / 21,417,664 | 10 / 21,417,664 | 137.56 [133.41–140.47] | 39.40 [39.19–40.88] |
| small | A | 100,005 / 251,488,389 | 270 / 6,642,807 | 10 / 5,961,870 | 1,809.39 [1,776.84–1,828.22] | 704.31 [562.24–716.17] |
| small | B-dir | 1,905 / 171,461,196 | 10 / 5,126,040 | 10 / 5,126,040 | 220.71 [216.87–260.64] | 52.74 [49.95–52.75] |
| small | B-prefix | 1,285 / 170,437,204 | 255 / 37,535,634 | 10 / 5,274,008 | 222.34 [219.46–224.04] | 47.80 [47.48–50.09] |
| small | H-dir | 1,905 / 171,461,196 | 10 / 5,126,040 | 10 / 5,126,040 | 223.36 [215.08–239.23] | 61.03 [58.51–64.45] |
| mixed | P | 790 / 2,318,912,042 | 10 / 17,006,356 | 10 / 17,006,356 | 1,907.02 [1,880.00–2,102.56] | 635.58 [634.55–678.79] |
| mixed | A | 10,321 / 2,326,323,094 | 265 / 1,252,450 | 10 / 626,725 | 2,705.81 [2,486.17–3,339.34] | 936.04 [902.51–1,145.91] |
| mixed | B-dir | 980 / 2,319,225,846 | 10 / 932,044 | 10 / 932,044 | 1,946.81 [1,943.49–1,973.41] | 644.38 [636.77–685.83] |
| mixed | B-prefix | 2,065 / 2,321,008,516 | 230 / 4,122,316 | 10 / 549,732 | 2,072.12 [1,968.60–2,145.14] | 739.06 [666.50–742.23] |
| mixed | H-dir | 516 / 2,318,262,350 | 10 / 918,820 | 10 / 918,820 | 2,464.19 [2,433.74–2,479.90] | 835.60 [824.62–877.27] |

- On full small, P filled ten payload packs and the index for the whole tree. A filled 20,000 uploads and the index. B-dir and H-dir each filled one pack per directory plus the index. B-prefix filled one pack per represented digest prefix plus the index. In the directory read, B-prefix touched many groups, while P, B-dir and H-dir each touched one pack. With the default unit, each of the latter three fetched the same bytes for one file as for its whole directory. All five layouts made ten upstream requests for one small file, with different byte costs for their index and payload blob.
- On full mixed, H-dir fetched the fewest upstream bytes and made the fewest upstream requests for the whole tree in this run. It kept the binary uploads intact and packed the text files by directory. H-dir and B-dir both made 196 fills, but H-dir derived 80 manifests and B-dir derived 196. The default-unit warm path-order scan of full small still issued 20,001 client resolves with A. H-dir issued 381 in path order and 6,678 in shuffled order, with zero upstream traffic in all three cases.
- At 20 ms on scaled small, the default-unit cold path-order scan made 205 requests with A and 15 with H-dir. At 20 ms on scaled mixed, changing H-dir’s unit from 8 MiB to 256 KiB raised the cold one-large-file fill count from 3 to 43, including the index, with the same 21,821,874 upstream bytes. Finer units reduced overfetch on some partial reads. On full small, reading one text file with P fetched 21,417,664 upstream bytes at 8 MiB and 13,291,747 at 256 KiB.

**Guest path, from code inspection.** A regular-file COPY forwards the source size and extents to the output overlay, so the referenced data blobs keep their offsets. The warden loads and verifies the output image's index when it starts the sandbox, and the guest opens paths in the file system mounted from it. With a pager-backed store, the warden’s extent filesystem reads through the kernel’s `FileContent` cache. On a miss it pages in the needed page and can read ahead across contiguous non-hole pages. It asks the store for the portions of those extents that overlap the window. A resident file page can satisfy a subsequent read above the pager. Here the reader loads the context's own index on each timed pass and asks for complete files directly through the adapter. [Warden image load](../rvisor-warden/src/image.rs) [COPY implementation](src/executor.rs) · [warden root filesystem](../rvisor-warden/src/rootfs.rs) · [extent filesystem and page-in](../rvisor-kernel-fs/src/extentfs.rs)

This run covers one serial reader on x86-64 at both fill sizes. Guest execution, a complete build, a real object store, network transfer, disk I/O, arm64, pager eviction and concurrent readers are outside this measurement.

<details>
<summary>All 720 pager summaries</summary>

```csv
pager_record,layout,tree,op,latency_ms,rep,pass,unit_B,wall_us,cpu_us,sidecar,sidecar_hits,head,get,range,sidecar_B,get_B,range_B,fill,fill_B,resolves,local_span_hits,pager_read_B,cache_blob_files,cache_accounted_B,file_requested_B
pager_median,A,mixed,directory,0,3,cold,262144,260[200..274],313[296..583],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,directory,0,3,cold,8388608,274[254..296],306[294..336],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,directory,0,3,warm,262144,4[4..5],5[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,directory,0,3,warm,8388608,5[4..5],5[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,directory,1,3,cold,262144,10952[10846..11028],405[397..619],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,directory,1,3,cold,8388608,10869[10860..10932],360[326..392],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,directory,1,3,warm,262144,6[5..12],6[5..12],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,directory,1,3,warm,8388608,6[5..6],6[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,directory,20,3,cold,262144,201887[201569..201951],932[861..957],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,directory,20,3,cold,8388608,202055[201395..202109],926[816..940],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,directory,20,3,warm,262144,17[14..18],17[15..18],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,directory,20,3,warm,8388608,16[13..23],16[13..23],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,one_large,0,3,cold,262144,18699[17159..26065],18732[17071..26014],2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,0,3,cold,8388608,19067[14962..19711],18674[14951..20086],2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,0,3,warm,262144,3613[3365..3932],3610[3362..3908],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,0,3,warm,8388608,3695[3448..3891],3692[3445..3888],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,1,3,cold,262144,74487[73550..77765],20394[19449..23772],2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,1,3,cold,8388608,28288[26937..29619],16431[15152..17891],2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,1,3,warm,262144,3737[3593..4287],3734[3591..4284],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,1,3,warm,8388608,3873[3462..3906],3871[3459..3904],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,20,3,cold,262144,1051543[1049653..1056227],27195[25692..32398],2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,20,3,cold,8388608,242064[241938..248187],20807[20802..27447],2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,20,3,warm,262144,4534[4506..4712],4530[4502..4709],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,A,mixed,one_large,20,3,warm,8388608,4641[4619..4775],4639[4616..4772],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,A,mixed,one_small,0,3,cold,262144,250[178..277],283[215..312],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,one_small,0,3,cold,8388608,273[254..275],314[287..315],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,one_small,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,one_small,0,3,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,one_small,1,3,cold,262144,10929[10883..10935],389[362..754],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,one_small,1,3,cold,8388608,10941[10927..11144],379[378..477],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,one_small,1,3,warm,262144,5,5[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,one_small,1,3,warm,8388608,5,6[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,one_small,20,3,cold,262144,201733[201728..201793],874[742..898],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,one_small,20,3,cold,8388608,201880[201702..201895],863[842..902],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,A,mixed,one_small,20,3,warm,262144,14[13..14],15[13..15],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,one_small,20,3,warm,8388608,14[14..16],14[14..16],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,A,mixed,whole_path,0,3,cold,262144,18797[17802..19838],18919[17884..19969],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,0,3,cold,8388608,16656[15794..18963],16778[15915..18733],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,0,3,warm,262144,3801[3501..4109],3799[3499..4106],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,0,3,warm,8388608,3792[3306..3877],3790[3305..3875],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,1,3,cold,262144,95890[95472..96026],20101[19960..20185],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,1,3,cold,8388608,50501[49703..53674],17312[16649..20359],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,1,3,warm,262144,3589[3545..3671],3587[3543..3669],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,1,3,warm,8388608,3711[3463..4237],3709[3461..4234],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,20,3,cold,262144,1452553[1452097..1454190],26522[26455..28072],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,20,3,cold,8388608,642863[642558..669924],19928[19890..47533],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,20,3,warm,262144,5744[5464..5889],5742[5462..5886],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_path,20,3,warm,8388608,4239[4041..7053],4236[4015..7049],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,0,3,cold,262144,18679[18061..19072],18756[18163..19187],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,0,3,cold,8388608,15675[15096..22333],15793[15199..22428],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,0,3,warm,262144,3758[3507..3768],3740[3506..3766],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,0,3,warm,8388608,3743[3437..3764],3741[3435..3762],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,1,3,cold,262144,96130[95300..96152],20636[19958..20681],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,1,3,cold,8388608,49742[49044..51243],16475[15910..17961],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,1,3,warm,262144,3822[3591..4239],3819[3590..4237],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,1,3,warm,8388608,3739[3573..4011],3737[3570..4009],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,20,3,cold,262144,1452643[1450976..1454826],26719[25943..28548],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,20,3,cold,8388608,645198[645187..652905],22270[22263..28920],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,20,3,warm,262144,5387[5101..5865],5385[5099..5863],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed,whole_shuffled,20,3,warm,8388608,4824[4801..5879],4815[4799..5862],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,A,mixed-full,directory,0,3,cold,262144,6102[5948..6514],7073[6984..7449],53,0,53,53,107,0,515931,736519,54,515931,54,0,515931,53,618496,212396
pager_median,A,mixed-full,directory,0,3,cold,8388608,6097[5975..6558],7180[7019..7366],53,0,53,53,106,0,515931,736519,53,515931,53,0,515931,53,618496,212396
pager_median,A,mixed-full,directory,0,3,warm,262144,438[434..711],437[433..709],0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_median,A,mixed-full,directory,0,3,warm,8388608,444[434..450],443[433..450],0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_median,A,mixed-full,one_large,0,3,cold,262144,23713[21812..25020],23776[21867..25083],2,0,2,2,46,0,11208312,11224696,44,11208312,3,0,11208312,2,11214848,10904777
pager_median,A,mixed-full,one_large,0,3,cold,8388608,21274[19610..27519],21189[19455..24100],2,0,2,2,5,0,11208312,11224696,3,11208312,2,0,11208312,2,11214848,10904777
pager_median,A,mixed-full,one_large,0,3,warm,262144,4411[4296..4450],4408[4293..4448],0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_median,A,mixed-full,one_large,0,3,warm,8388608,4234[4116..4381],4231[4113..4377],0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_median,A,mixed-full,one_small,0,3,cold,262144,1291[1236..1434],1557[1342..1583],2,0,2,2,5,0,307356,319369,3,307356,3,0,307356,2,311296,3821
pager_median,A,mixed-full,one_small,0,3,cold,8388608,1151[1108..8051],1189[1144..1486],2,0,2,2,4,0,307356,319369,2,307356,2,0,307356,2,311296,3821
pager_median,A,mixed-full,one_small,0,3,warm,262144,280[272..284],280[272..284],0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_median,A,mixed-full,one_small,0,3,warm,8388608,281[281..288],281[281..288],0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_median,A,mixed-full,whole_path,0,3,cold,262144,2928662[2840237..3083397],2958432[2875129..3112288],2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_path,0,3,cold,8388608,2705809[2486170..3339342],2651665[2517331..3255664],2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_path,0,3,warm,262144,974112[918114..980951],1014039[958776..1023087],0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_path,0,3,warm,8388608,936036[902510..1145914],975960[945468..1188408],0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_shuffled,0,3,cold,262144,2984676[2943233..3021748],3011209[2976069..3048380],2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_shuffled,0,3,cold,8388608,2606150[2490630..2614588],2640669[2520206..2645559],2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_shuffled,0,3,warm,262144,1020352[950397..1131983],1051029[982030..1168525],0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_median,A,mixed-full,whole_shuffled,0,3,warm,8388608,992577[953888..1040113],1023136[979227..1081929],0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_median,A,small,directory,0,3,cold,262144,2262[1959..2401],2464[2355..2659],21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_median,A,small,directory,0,3,cold,8388608,1940[1887..1997],2329[2295..2400],21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_median,A,small,directory,0,3,warm,262144,35[33..82],35[33..82],0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_median,A,small,directory,0,3,warm,8388608,35[33..36],34[33..36],0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_median,A,small,directory,1,3,cold,262144,116190[115113..117000],4264[3674..4351],21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_median,A,small,directory,1,3,cold,8388608,117146[114231..118067],3913[3417..4503],21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_median,A,small,directory,1,3,warm,262144,58[57..61],58[57..60],0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_median,A,small,directory,1,3,warm,8388608,59[51..72],60[52..72],0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_median,A,small,directory,20,3,cold,262144,2121814[2119369..2121994],10548[10233..11943],21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_median,A,small,directory,20,3,cold,8388608,2121256[2118597..2122320],10075[8658..11481],21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_median,A,small,directory,20,3,warm,262144,96[82..114],96[83..114],0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_median,A,small,directory,20,3,warm,8388608,83[82..97],84[82..97],0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_median,A,small,one_small,0,3,cold,262144,274[252..294],312[290..333],2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_median,A,small,one_small,0,3,cold,8388608,291[277..332],328[311..370],2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_median,A,small,one_small,0,3,warm,262144,9[9..10],9[8..10],0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_median,A,small,one_small,0,3,warm,8388608,9[9..10],10[9..10],0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_median,A,small,one_small,1,3,cold,262144,10970[10964..11017],428[406..455],2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_median,A,small,one_small,1,3,cold,8388608,10953[10896..10981],411[379..453],2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_median,A,small,one_small,1,3,warm,262144,12[10..13],12[10..13],0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_median,A,small,one_small,1,3,warm,8388608,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_median,A,small,one_small,20,3,cold,262144,202009[201478..202050],997[635..1115],2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_median,A,small,one_small,20,3,cold,8388608,201931[201835..202491],969[964..1151],2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_median,A,small,one_small,20,3,warm,262144,19[19..26],19[18..27],0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_median,A,small,one_small,20,3,warm,8388608,18[17..18],18[17..19],0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_median,A,small,whole_path,0,3,cold,262144,3719[3597..3746],4501[4389..4520],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_path,0,3,cold,8388608,3728[3660..14376],4508[4444..4802],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_path,0,3,warm,262144,62[56..74],62[56..74],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_path,0,3,warm,8388608,60[60..74],61[60..74],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_path,1,3,cold,262144,228200[223980..228242],7543[7159..7616],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_path,1,3,cold,8388608,228682[227677..231094],8334[7504..9832],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_path,1,3,warm,262144,101[90..121],101[90..122],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_path,1,3,warm,8388608,117[106..123],116[106..123],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_path,20,3,cold,262144,4142124[4138866..4142681],20239[18247..22276],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_path,20,3,cold,8388608,4139378[4139312..4142461],18261[18127..21144],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_path,20,3,warm,262144,167[163..177],167[163..176],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_path,20,3,warm,8388608,149[116..180],150[116..180],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_shuffled,0,3,cold,262144,4010[3637..4104],4589[4408..4710],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_shuffled,0,3,cold,8388608,3739[3719..3815],4524[4505..4897],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_shuffled,0,3,warm,262144,74[70..74],74[70..74],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_shuffled,0,3,warm,8388608,67[61..68],68[62..68],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_shuffled,1,3,cold,262144,228889[225900..230459],8250[7876..9660],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_shuffled,1,3,cold,8388608,228749[227067..230961],8103[7996..9736],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_shuffled,1,3,warm,262144,113[97..116],113[98..116],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_shuffled,1,3,warm,8388608,117[94..119],116[94..119],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_shuffled,20,3,cold,262144,4141023[4140470..4144091],19888[19767..21372],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_shuffled,20,3,cold,8388608,4142649[4139925..4142889],19862[19052..21475],41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_median,A,small,whole_shuffled,20,3,warm,262144,150[132..205],150[132..205],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small,whole_shuffled,20,3,warm,8388608,134[126..170],134[125..170],0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_median,A,small-full,directory,0,3,cold,262144,14138[13443..15590],14200[13407..14627],54,0,54,54,119,0,3202288,3440519,65,3202288,55,0,3202288,54,3317760,230039
pager_median,A,small-full,directory,0,3,cold,8388608,12816[12755..14201],12891[12861..15254],54,0,54,54,108,0,3202288,3440519,54,3202288,54,0,3202288,54,3317760,230039
pager_median,A,small-full,directory,0,3,warm,262144,2489[2467..2496],2487[2466..2488],0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_median,A,small-full,directory,0,3,warm,8388608,2548[2452..2647],2546[2450..2646],0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_median,A,small-full,one_small,0,3,cold,262144,7003[6943..7052],7065[7007..7115],2,0,2,2,15,0,2975309,2986561,13,2975309,3,0,2975309,2,2977792,3060
pager_median,A,small-full,one_small,0,3,cold,8388608,5853[5694..5992],5866[5738..6035],2,0,2,2,4,0,2975309,2986561,2,2975309,2,0,2975309,2,2977792,3060
pager_median,A,small-full,one_small,0,3,warm,262144,2331[2312..2371],2329[2310..2368],0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_median,A,small-full,one_small,0,3,warm,8388608,2386[2316..2526],2384[2313..2404],0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_median,A,small-full,whole_path,0,3,cold,262144,1790735[1784468..1847695],2152595[2146632..2200137],20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_path,0,3,cold,8388608,1809392[1776836..1828225],2154968[2139473..2189857],20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_path,0,3,warm,262144,703379[508389..704359],1117423[819339..1118866],0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_path,0,3,warm,8388608,704307[562239..716173],1121363[901690..1130508],0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_shuffled,0,3,cold,262144,1810305[1746500..1933138],2169941[2124755..2292033],20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_shuffled,0,3,cold,8388608,1824312[1805422..1863464],2186975[2165109..2218638],20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_shuffled,0,3,warm,262144,721396[647764..731818],1129476[1009985..1130869],0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_median,A,small-full,whole_shuffled,0,3,warm,8388608,694018[592441..710350],1096969[940456..1123007],0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_median,B-dir,mixed,directory,0,3,cold,262144,262[257..270],296[295..308],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,directory,0,3,cold,8388608,282[265..291],318[301..330],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,directory,0,3,warm,262144,4[4..24],5[4..20],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,directory,0,3,warm,8388608,5[4..5],5[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,directory,1,3,cold,262144,11066[10909..11118],387[367..453],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,directory,1,3,cold,8388608,10946[10886..11057],422[367..527],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,directory,1,3,warm,262144,5[5..12],6[6..11],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,directory,1,3,warm,8388608,6[5..11],6[5..11],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,directory,20,3,cold,262144,201874[201785..201904],930[845..931],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,directory,20,3,cold,8388608,201739[201738..202014],924[860..959],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,directory,20,3,warm,262144,14[13..15],15[14..15],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,directory,20,3,warm,8388608,13[13..14],13[13..15],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,one_large,0,3,cold,262144,18705[18327..22496],18758[18381..22409],3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,0,3,cold,8388608,15776[15547..17972],15844[15497..17814],3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,0,3,warm,262144,3850[3683..4230],3848[3680..4228],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,0,3,warm,8388608,3746[3613..4266],3744[3610..4263],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,1,3,cold,262144,77949[77767..79130],19692[19383..20248],3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,1,3,cold,8388608,32315[31169..32610],16370[15075..16539],3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,1,3,warm,262144,3657[3624..3719],3655[3621..3717],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,1,3,warm,8388608,3675[3575..3739],3671[3573..3736],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,20,3,cold,262144,1130844[1130350..1132933],26469[26183..29169],3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,20,3,cold,8388608,321653[321380..321949],20203[19817..20408],3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,20,3,warm,262144,5254[5207..5567],5252[5204..5565],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_large,20,3,warm,8388608,4474[3965..4765],4471[3963..4763],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-dir,mixed,one_small,0,3,cold,262144,256[254..312],292[290..353],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,0,3,cold,8388608,274[271..276],313[299..317],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,0,3,warm,262144,4,4[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,0,3,warm,8388608,4,4[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,1,3,cold,262144,11087[11033..11094],463[399..473],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,1,3,cold,8388608,10947[10895..10963],383[377..402],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,1,3,warm,262144,5[5..13],5[5..13],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,1,3,warm,8388608,5[5..6],6[5..7],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,20,3,cold,262144,201798[201722..201933],882[845..941],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,20,3,cold,8388608,201869[201624..202012],879[869..967],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,20,3,warm,262144,14,14[13..15],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,one_small,20,3,warm,8388608,14[12..15],13[12..15],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-dir,mixed,whole_path,0,3,cold,262144,18934[18844..19611],19006[18833..19611],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,0,3,cold,8388608,17465[17054..18636],17613[17009..18714],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,0,3,warm,262144,3645[3606..3781],3643[3604..3779],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,0,3,warm,8388608,3865[3863..4290],3863[3860..4287],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,1,3,cold,262144,100412[100072..100812],20493[20057..20719],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,1,3,cold,8388608,54940[53755..57079],16975[16193..19001],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,1,3,warm,262144,3788[3632..3794],3785[3629..3792],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,1,3,warm,8388608,3538[3508..3711],3536[3505..3709],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,20,3,cold,262144,1533947[1533339..1534506],27356[26526..27750],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,20,3,cold,8388608,725462[723345..725799],21680[20162..22054],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,20,3,warm,262144,5545[5050..5741],5542[5021..5738],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_path,20,3,warm,8388608,5408[5194..5956],5405[5192..5953],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,0,3,cold,262144,19005[18579..20504],19156[18715..20648],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,0,3,cold,8388608,16158[15766..20381],16186[15885..20413],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,0,3,warm,262144,3733[3712..4519],3718[3710..4516],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,0,3,warm,8388608,3803[3653..4260],3801[3651..4258],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,1,3,cold,262144,100501[99475..100631],20371[19879..20769],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,1,3,cold,8388608,54063[53411..54648],16521[16061..17311],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,1,3,warm,262144,3654[3507..3984],3652[3505..3983],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,1,3,warm,8388608,3689[3461..4020],3687[3458..4018],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,20,3,cold,262144,1533798[1533795..1535557],27684[27605..29017],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,20,3,cold,8388608,724887[724579..726042],21650[21413..22562],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,20,3,warm,262144,5277[5025..5386],5274[5023..5384],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed,whole_shuffled,20,3,warm,8388608,4798[3999..4931],4796[3989..4930],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-dir,mixed-full,directory,0,3,cold,262144,1618[1521..1663],1651[1565..1700],2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_median,B-dir,mixed-full,directory,0,3,cold,8388608,1673[1553..1829],1605[1590..1663],2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_median,B-dir,mixed-full,directory,0,3,warm,262144,318[310..342],317[310..342],0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_median,B-dir,mixed-full,directory,0,3,warm,8388608,317[314..345],316[314..345],0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_median,B-dir,mixed-full,one_large,0,3,cold,262144,22876[21196..26779],22913[21252..26810],3,0,3,3,46,0,11150211,11174787,43,11150211,3,0,11150211,3,11153408,10904777
pager_median,B-dir,mixed-full,one_large,0,3,cold,8388608,18957[18517..20871],19015[18568..20920],3,0,3,3,6,0,11150211,11174787,3,11150211,3,0,11150211,3,11153408,10904777
pager_median,B-dir,mixed-full,one_large,0,3,warm,262144,4889[4159..5795],4886[4157..5790],0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_median,B-dir,mixed-full,one_large,0,3,warm,8388608,4245[4150..5575],4242[4147..5220],0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_median,B-dir,mixed-full,one_small,0,3,cold,262144,1514[1437..1667],1551[1468..1612],2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_median,B-dir,mixed-full,one_small,0,3,cold,8388608,1371[1361..1424],1409[1402..1460],2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_median,B-dir,mixed-full,one_small,0,3,warm,262144,233[229..235],233[229..235],0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_median,B-dir,mixed-full,one_small,0,3,warm,8388608,226[221..232],226[221..232],0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_median,B-dir,mixed-full,whole_path,0,3,cold,262144,2257310[2241625..2278285],2259323[2226319..2264388],196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_path,0,3,cold,8388608,1946807[1943490..1973407],1934389[1931360..1959139],196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_path,0,3,warm,262144,602448[597784..623987],603235[598712..625059],0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_path,0,3,warm,8388608,644384[636775..685826],645352[637497..686624],0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_shuffled,0,3,cold,262144,2385187[2353838..2466144],2373551[2341339..2465475],196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_shuffled,0,3,cold,8388608,2022997[2019629..2186527],2008824[2008469..2178801],196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_shuffled,0,3,warm,262144,631489[612324..690339],632503[613354..691370],0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_median,B-dir,mixed-full,whole_shuffled,0,3,warm,8388608,610773[605654..654961],606656[604475..656042],0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_median,B-dir,small,directory,0,3,cold,262144,478[400..508],517[436..549],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,B-dir,small,directory,0,3,cold,8388608,406[382..426],443[419..464],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,B-dir,small,directory,0,3,warm,262144,25[24..26],25[24..26],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,B-dir,small,directory,0,3,warm,8388608,26[25..30],26[25..31],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,B-dir,small,directory,1,3,cold,262144,11031[10997..11083],520[479..559],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,B-dir,small,directory,1,3,cold,8388608,11138[11108..11175],611[580..629],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,B-dir,small,directory,1,3,warm,262144,26[26..27],26[26..27],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,B-dir,small,directory,1,3,warm,8388608,27[27..31],27[27..31],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,B-dir,small,directory,20,3,cold,262144,202127[201904..202312],1165[970..1249],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,B-dir,small,directory,20,3,cold,8388608,202056[201507..202284],1091[812..1151],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,B-dir,small,directory,20,3,warm,262144,36[35..61],36[35..61],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,B-dir,small,directory,20,3,warm,8388608,35[34..36],35[35..36],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,B-dir,small,one_small,0,3,cold,262144,417[416..423],456[450..462],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,B-dir,small,one_small,0,3,cold,8388608,412[404..447],454[442..500],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,B-dir,small,one_small,0,3,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,B-dir,small,one_small,0,3,warm,8388608,8[7..8],8[7..8],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,B-dir,small,one_small,1,3,cold,262144,11074[10996..11172],619[507..660],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,B-dir,small,one_small,1,3,cold,8388608,11101[11053..11200],526[516..652],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,B-dir,small,one_small,1,3,warm,262144,14[9..17],14[9..17],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,B-dir,small,one_small,1,3,warm,8388608,9[9..11],9[9..11],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,B-dir,small,one_small,20,3,cold,262144,202409[202197..202625],1170[1157..1222],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,B-dir,small,one_small,20,3,cold,8388608,202048[201678..202440],1184[956..1206],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,B-dir,small,one_small,20,3,warm,262144,17[17..18],17[17..18],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,B-dir,small,one_small,20,3,warm,8388608,16[16..19],16[16..19],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,B-dir,small,whole_path,0,3,cold,262144,750[667..805],807[725..862],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_path,0,3,cold,8388608,771[732..840],829[791..897],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_path,0,3,warm,262144,49[46..50],49[46..50],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_path,0,3,warm,8388608,50[46..50],49[47..51],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_path,1,3,cold,262144,16819[16722..17322],1002[942..1032],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_path,1,3,cold,8388608,16800[16627..16857],984[808..1062],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_path,1,3,warm,262144,62[50..68],62[50..69],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_path,1,3,warm,8388608,59[53..66],59[53..66],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_path,20,3,cold,262144,303126[302630..303404],1710[1489..1818],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_path,20,3,cold,8388608,303554[302910..303737],1876[1722..2014],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_path,20,3,warm,262144,68[64..75],68[64..75],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_path,20,3,warm,8388608,72[67..75],72[67..75],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,0,3,cold,262144,805[787..820],861[846..863],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,0,3,cold,8388608,774[712..828],830[770..887],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,0,3,warm,262144,49[46..61],49[46..62],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,0,3,warm,8388608,47[46..47],47[45..47],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,1,3,cold,262144,16768[16706..16916],932[901..1021],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,1,3,cold,8388608,16784[16650..17021],957[885..1147],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,1,3,warm,262144,50[48..60],50[48..60],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,1,3,warm,8388608,52[50..55],52[49..56],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,20,3,cold,262144,303461[303096..303496],1748[1723..2005],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,20,3,cold,8388608,303530[303239..303540],1833[1825..2002],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,20,3,warm,262144,57[57..64],57[57..64],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small,whole_shuffled,20,3,warm,8388608,60[58..66],61[57..65],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,B-dir,small-full,directory,0,3,cold,262144,6793[6469..7463],6856[6533..7064],2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_median,B-dir,small-full,directory,0,3,cold,8388608,5914[5910..6212],5961[5946..6249],2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_median,B-dir,small-full,directory,0,3,warm,262144,1936[1911..2106],1933[1910..2104],0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_median,B-dir,small-full,directory,0,3,warm,8388608,2703[1967..2744],2036[1964..2191],0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_median,B-dir,small-full,one_small,0,3,cold,262144,6055[5844..6184],6120[5919..6253],2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_median,B-dir,small-full,one_small,0,3,cold,8388608,5361[5228..5776],5278[5184..5507],2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_median,B-dir,small-full,one_small,0,3,warm,262144,1853[1821..2105],1851[1819..2103],0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_median,B-dir,small-full,one_small,0,3,warm,8388608,1860[1807..1975],1857[1806..1973],0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_median,B-dir,small-full,whole_path,0,3,cold,262144,254541[219045..268255],241844[223833..256641],381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_path,0,3,cold,8388608,220707[216868..260645],225631[222010..244596],381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_path,0,3,warm,262144,51805[50697..51813],56578[56426..57728],0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_path,0,3,warm,8388608,52738[49955..52749],58098[55839..58760],0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_shuffled,0,3,cold,262144,430102[402712..432914],535485[525611..538183],381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_shuffled,0,3,cold,8388608,410103[402477..422636],529605[524318..531956],381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_shuffled,0,3,warm,262144,242353[242027..244996],366740[364426..367446],0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_median,B-dir,small-full,whole_shuffled,0,3,warm,8388608,245087[243195..246305],367079[364737..368428],0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_median,B-prefix,mixed,directory,0,3,cold,262144,270[264..289],312[298..319],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,0,3,cold,8388608,295[270..303],322[300..342],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,0,3,warm,262144,5[4..5],5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,0,3,warm,8388608,5[5..7],5[5..7],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,1,3,cold,262144,10948[10865..10992],403[362..449],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,1,3,cold,8388608,10944[10880..11116],392[367..520],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,1,3,warm,262144,6[5..6],6[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,1,3,warm,8388608,6[5..6],6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,20,3,cold,262144,201859[201782..201962],851[836..926],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,20,3,cold,8388608,201875[201725..201917],932[825..939],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,20,3,warm,262144,14[13..16],14[13..16],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,directory,20,3,warm,8388608,14[13..15],14[13..15],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,one_large,0,3,cold,262144,19267[18758..19531],19287[18702..19605],3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,0,3,cold,8388608,16657[16552..17286],16689[16606..17259],3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,0,3,warm,262144,3846[3641..3975],3842[3638..3966],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,0,3,warm,8388608,3812[3735..4024],3770[3732..4019],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,1,3,cold,262144,78358[78311..78616],19758[19679..20250],3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,1,3,cold,8388608,33110[31769..33601],16915[15572..17568],3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,1,3,warm,262144,3739[3488..3854],3736[3485..3851],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,1,3,warm,8388608,3685[3642..4092],3682[3639..4088],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,20,3,cold,262144,1130729[1130301..1131521],26276[25862..26624],3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,20,3,cold,8388608,321391[321373..321399],19924[19866..20174],3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,20,3,warm,262144,5031[4923..5344],5027[4814..5342],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_large,20,3,warm,8388608,4036[3955..4693],4032[3951..4691],0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_median,B-prefix,mixed,one_small,0,3,cold,262144,274[262..306],313[296..347],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,0,3,cold,8388608,259[221..271],301[299..572],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,0,3,warm,262144,5[4..9],5[5..9],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,0,3,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,1,3,cold,262144,10885[10881..10914],368[366..393],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,1,3,cold,8388608,10921[10873..11043],387[323..471],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,1,3,warm,262144,5,5[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,1,3,warm,8388608,5[5..6],5[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,20,3,cold,262144,201830[201750..201891],908[854..944],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,20,3,cold,8388608,201821[201643..201837],891[877..899],2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,20,3,warm,262144,14[12..14],14[13..15],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,one_small,20,3,warm,8388608,13[12..13],13[12..13],0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_median,B-prefix,mixed,whole_path,0,3,cold,262144,19031[18637..20855],18916[18786..20881],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,0,3,cold,8388608,16781[16179..17561],16913[16329..17480],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,0,3,warm,262144,3715[3641..4469],3712[3639..4467],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,0,3,warm,8388608,3786[3719..3977],3784[3718..3975],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,1,3,cold,262144,101248[100057..101883],21305[19953..21862],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,1,3,cold,8388608,54526[54514..55584],17063[16751..18012],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,1,3,warm,262144,3796[3639..4043],3793[3638..4042],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,1,3,warm,8388608,3693[3601..3886],3690[3600..3885],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,20,3,cold,262144,1533483[1532473..1533764],26804[26587..27039],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,20,3,cold,8388608,723814[723689..724421],19959[19845..20938],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,20,3,warm,262144,5943[5753..5999],5941[5751..5997],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_path,20,3,warm,8388608,5478[5209..5699],5475[5208..5696],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,0,3,cold,262144,19232[18599..19428],19247[18746..19560],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,0,3,cold,8388608,16513[16213..16898],16648[16351..16870],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,0,3,warm,262144,3738[3613..3867],3736[3610..3866],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,0,3,warm,8388608,3772[3746..3942],3770[3742..3934],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,1,3,cold,262144,100458[100156..100627],20479[20302..20791],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,1,3,cold,8388608,54558[54295..56442],16983[16860..19314],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,1,3,warm,262144,3856[3712..3913],3855[3709..3911],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,1,3,warm,8388608,3667[3644..3802],3665[3641..3800],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,20,3,cold,262144,1533858[1532647..1534285],27230[26700..28021],7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,20,3,cold,8388608,725154[723966..726856],21493[20445..23380],7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,20,3,warm,262144,4618[4531..5582],4615[4529..5579],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed,whole_shuffled,20,3,warm,8388608,4564[4443..5096],4561[4441..5093],0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_median,B-prefix,mixed-full,directory,0,3,cold,262144,7412[7311..7484],8280[8088..8291],46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_median,B-prefix,mixed-full,directory,0,3,cold,8388608,7594[7148..7947],8248[7883..8378],46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_median,B-prefix,mixed-full,directory,0,3,warm,262144,374[367..429],373[367..429],0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_median,B-prefix,mixed-full,directory,0,3,warm,8388608,390[379..502],389[377..501],0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_median,B-prefix,mixed-full,one_large,0,3,cold,262144,21769[21365..22315],21741[21421..22135],3,0,3,3,46,0,11157372,11181948,43,11157372,3,0,11157372,3,11161600,10904777
pager_median,B-prefix,mixed-full,one_large,0,3,cold,8388608,19315[19300..22241],19351[19153..23198],3,0,3,3,6,0,11157372,11181948,3,11157372,3,0,11157372,3,11161600,10904777
pager_median,B-prefix,mixed-full,one_large,0,3,warm,262144,4354[4245..4456],4255[4242..4453],0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_median,B-prefix,mixed-full,one_large,0,3,warm,8388608,4138[4131..4156],4129[4127..4153],0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_median,B-prefix,mixed-full,one_small,0,3,cold,262144,1056[1016..1075],1096[1054..1111],2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_median,B-prefix,mixed-full,one_small,0,3,cold,8388608,1007[947..1014],1044[986..1045],2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_median,B-prefix,mixed-full,one_small,0,3,warm,262144,228[225..246],227[225..246],0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_median,B-prefix,mixed-full,one_small,0,3,warm,8388608,227[225..234],227[226..233],0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_median,B-prefix,mixed-full,whole_path,0,3,cold,262144,2342027[2319415..2435967],2329433[2304392..2430399],413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_path,0,3,cold,8388608,2072121[1968599..2145145],2060173[1957929..2111372],413,0,413,413,826,0,1158817268,1162191248,413,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_path,0,3,warm,262144,690508[661369..727105],682135[650705..725283],0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_path,0,3,warm,8388608,739057[666503..742230],728450[661462..747843],0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_shuffled,0,3,cold,262144,2428065[2417055..2464371],2421722[2408907..2451256],413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_shuffled,0,3,cold,8388608,2107508[2058009..2115192],2104462[2056563..2109025],413,0,413,413,826,0,1158817268,1162191248,413,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_shuffled,0,3,warm,262144,670511[664959..695694],660088[648977..678535],0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_median,B-prefix,mixed-full,whole_shuffled,0,3,warm,8388608,665987[660298..690869],647609[642533..679115],0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_median,B-prefix,small,directory,0,3,cold,262144,1944[1855..2005],2386[2321..3106],20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_median,B-prefix,small,directory,0,3,cold,8388608,1960[1814..1966],2286[2175..2359],20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_median,B-prefix,small,directory,0,3,warm,262144,43[32..68],44[32..68],0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_median,B-prefix,small,directory,0,3,warm,8388608,35[34..41],35[34..41],0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_median,B-prefix,small,directory,1,3,cold,262144,111146[109972..111502],3862[3858..4450],20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_median,B-prefix,small,directory,1,3,cold,8388608,111746[110607..112098],4180[3657..4593],20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_median,B-prefix,small,directory,1,3,warm,262144,61[54..61],61[54..62],0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_median,B-prefix,small,directory,1,3,warm,8388608,58[53..70],58[53..71],0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_median,B-prefix,small,directory,20,3,cold,262144,2018619[2018575..2021566],9279[8726..10756],20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_median,B-prefix,small,directory,20,3,cold,8388608,2018813[2016641..2019786],9011[8677..9998],20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_median,B-prefix,small,directory,20,3,warm,262144,83[72..84],84[72..84],0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_median,B-prefix,small,directory,20,3,warm,8388608,70[61..77],69[61..78],0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_median,B-prefix,small,one_small,0,3,cold,262144,267[242..310],305[279..348],2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_median,B-prefix,small,one_small,0,3,cold,8388608,304[217..305],343[259..345],2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_median,B-prefix,small,one_small,0,3,warm,262144,8[8..9],9[8..9],0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_median,B-prefix,small,one_small,0,3,warm,8388608,9,9[9..10],0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_median,B-prefix,small,one_small,1,3,cold,262144,10960[10932..11208],408[353..716],2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_median,B-prefix,small,one_small,1,3,cold,8388608,11088[10912..11158],407[365..496],2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_median,B-prefix,small,one_small,1,3,warm,262144,10[9..11],10[10..11],0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_median,B-prefix,small,one_small,1,3,warm,8388608,17[10..18],17[10..19],0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_median,B-prefix,small,one_small,20,3,cold,262144,202015[201723..202056],974[883..1872],2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_median,B-prefix,small,one_small,20,3,cold,8388608,201869[201868..202067],958[926..1083],2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_median,B-prefix,small,one_small,20,3,warm,262144,18[17..19],19[16..19],0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_median,B-prefix,small,one_small,20,3,warm,8388608,18[17..18],18[17..18],0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_median,B-prefix,small,whole_path,0,3,cold,262144,3543[3533..3573],4191[4186..4260],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,0,3,cold,8388608,3590[3559..3705],4318[4270..4347],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,0,3,warm,262144,63[62..67],64[63..67],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,0,3,warm,8388608,85[60..88],85[61..88],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,1,3,cold,262144,211981[211804..212862],7284[6965..7961],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,1,3,cold,8388608,213417[211154..213886],8442[6852..8874],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,1,3,warm,262144,120[99..128],120[100..128],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,1,3,warm,8388608,107[100..121],108[100..121],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,20,3,cold,262144,3837796[3834941..3840451],18737[17441..19984],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,20,3,cold,8388608,3835440[3834263..3836738],17058[16426..18079],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,20,3,warm,262144,150[120..169],149[120..169],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_path,20,3,warm,8388608,150[146..151],150[145..151],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,0,3,cold,262144,3606[3542..3753],4283[4262..4426],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,0,3,cold,8388608,3488[3471..3672],4228[4204..4287],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,0,3,warm,262144,63[60..179],63[60..179],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,0,3,warm,8388608,61[58..63],61[59..64],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,1,3,cold,262144,211621[206788..212692],7064[6658..8193],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,1,3,cold,8388608,211889[210692..214100],7127[7049..8547],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,1,3,warm,262144,119[96..123],118[97..123],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,1,3,warm,8388608,116[90..125],116[90..125],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,20,3,cold,262144,3838391[3838114..3841291],19226[18617..20608],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,20,3,cold,8388608,3834403[3833070..3836592],17583[17457..17584],38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,20,3,warm,262144,137[100..143],136[99..143],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small,whole_shuffled,20,3,warm,8388608,152[130..186],151[130..186],0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_median,B-prefix,small-full,directory,0,3,cold,262144,35127[33712..37570],34793[34136..34891],51,0,51,51,110,0,18558921,15844370,59,15426578,52,3,2550736,51,15429632,230039
pager_median,B-prefix,small-full,directory,0,3,cold,8388608,39119[38871..39901],37248[36862..37704],51,0,51,51,102,0,18558921,18976713,51,18558921,51,3,2550736,51,18657280,230039
pager_median,B-prefix,small-full,directory,0,3,warm,262144,2014[1993..2015],2012[1991..2012],0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,15429632,230039
pager_median,B-prefix,small-full,directory,0,3,warm,8388608,2029[2010..2030],2028[2008..2028],0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,18657280,230039
pager_median,B-prefix,small-full,one_small,0,3,cold,262144,6093[5951..6127],6155[6036..6195],2,0,2,2,12,0,2628812,2599225,10,2582841,3,0,2323757,2,2584576,3060
pager_median,B-prefix,small-full,one_small,0,3,cold,8388608,5290[5223..5497],5332[5264..5542],2,0,2,2,4,0,2628812,2645196,2,2628812,2,0,2323757,2,2633728,3060
pager_median,B-prefix,small-full,one_small,0,3,warm,262144,1848[1847..1852],1846[1845..1850],0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2584576,3060
pager_median,B-prefix,small-full,one_small,0,3,warm,8388608,1851[1833..1853],1849[1831..1851],0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2633728,3060
pager_median,B-prefix,small-full,whole_path,0,3,cold,262144,245557[244659..245733],237225[234592..237849],257,0,257,257,759,0,84165930,86271274,502,84165930,495,19507,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_path,0,3,cold,8388608,222345[219455..224039],211763[208717..213959],257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_path,0,3,warm,262144,47869[46659..48332],47701[46539..48453],0,0,0,0,0,0,0,0,0,0,12,19990,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_path,0,3,warm,8388608,47801[47479..50090],47040[46669..48976],0,0,0,0,0,0,0,0,0,0,6,19995,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_shuffled,0,3,cold,262144,257322[246200..264832],246951[244917..250256],257,0,257,257,759,0,84165930,86271274,502,84165930,489,19513,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_shuffled,0,3,cold,8388608,240404[240386..241946],229793[228983..229909],257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_shuffled,0,3,warm,262144,58829[57819..59017],58489[57866..58663],0,0,0,0,0,0,0,0,0,0,13,19989,84165930,257,84701184,81845233
pager_median,B-prefix,small-full,whole_shuffled,0,3,warm,8388608,59905[59698..59954],59667[59514..59681],0,0,0,0,0,0,0,0,0,0,7,19994,84165930,257,84701184,81845233
pager_median,H-dir,mixed,directory,0,3,cold,262144,300[201..301],336[238..340],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,directory,0,3,cold,8388608,287[279..290],319[296..328],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,directory,0,3,warm,262144,4[4..5],5[4..6],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,directory,0,3,warm,8388608,5[4..5],5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,directory,1,3,cold,262144,10933[10932..10995],384[370..442],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,directory,1,3,cold,8388608,10927[10904..10929],385[373..400],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,directory,1,3,warm,262144,5[5..11],5[5..11],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,directory,1,3,warm,8388608,6[5..6],6[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,directory,20,3,cold,262144,201943[201765..202345],916[859..1190],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,directory,20,3,cold,8388608,201883[201688..201969],949[902..996],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,directory,20,3,warm,262144,13[13..45],13[13..45],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,directory,20,3,warm,8388608,13[12..13],13[12..14],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,one_large,0,3,cold,262144,19070[18915..19750],19101[18914..19792],2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,0,3,cold,8388608,16163[15841..16722],16205[15875..16747],2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,0,3,warm,262144,3862[3823..3897],3859[3780..3894],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,0,3,warm,8388608,3744[3637..3875],3741[3635..3843],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,1,3,cold,262144,73407[73061..74006],19299[18848..19668],2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,1,3,cold,8388608,27463[27174..27806],15767[15371..16073],2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,1,3,warm,262144,3723[3529..3725],3721[3527..3722],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,1,3,warm,8388608,3698[3499..3732],3695[3496..3728],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,20,3,cold,262144,1050512[1049578..1051081],26400[25788..27050],2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,20,3,cold,8388608,241199[240368..241262],20180[19393..20369],2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,20,3,warm,262144,4964[4548..5326],4961[4545..5321],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_large,20,3,warm,8388608,4351[4259..4719],4347[4256..4716],0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_median,H-dir,mixed,one_small,0,3,cold,262144,264[263..282],304[303..322],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,0,3,cold,8388608,284[251..292],319[284..327],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,0,3,warm,262144,4[4..5],4[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,0,3,warm,8388608,4[4..5],4[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,1,3,cold,262144,10995[10916..11110],401[375..453],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,1,3,cold,8388608,11036[10959..11108],474[372..510],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,1,3,warm,262144,5[5..11],5[5..11],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,1,3,warm,8388608,5[5..11],6[5..12],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,20,3,cold,262144,202044[201619..202085],921[793..1154],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,20,3,cold,8388608,201727[201668..202140],917[899..966],2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,20,3,warm,262144,14[13..21],14[13..20],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,one_small,20,3,warm,8388608,13[12..18],13[13..19],0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_median,H-dir,mixed,whole_path,0,3,cold,262144,18835[18701..19352],18957[18468..19419],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,0,3,cold,8388608,17525[16764..18533],17489[16888..18627],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,0,3,warm,262144,3754[3558..3819],3752[3555..3817],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,0,3,warm,8388608,3753[3748..4436],3752[3745..4433],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,1,3,cold,262144,95993[95368..96009],20223[19753..20337],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,1,3,cold,8388608,50478[50267..50571],17425[17309..17460],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,1,3,warm,262144,3646[3530..3652],3644[3527..3649],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,1,3,warm,8388608,3635[3588..3781],3632[3586..3780],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,20,3,cold,262144,1454413[1453928..1454777],27926[27715..28279],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,20,3,cold,8388608,643206[642581..643946],20574[19677..20938],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,20,3,warm,262144,5948[4936..5958],5945[4934..5945],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_path,20,3,warm,8388608,4332[4127..5448],4322[4124..5446],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,0,3,cold,262144,18860[18807..19162],18992[18911..19294],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,0,3,cold,8388608,16076[16021..17515],16201[16136..17241],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,0,3,warm,262144,3714[3697..3766],3710[3694..3764],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,0,3,warm,8388608,3782[3737..4186],3767[3725..4184],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,1,3,cold,262144,95582[95019..97453],20092[19658..21871],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,1,3,cold,8388608,49882[49091..49930],16762[16153..16952],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,1,3,warm,262144,3762[3572..4119],3760[3570..4118],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,1,3,warm,8388608,3886[3828..4010],3884[3826..4008],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,20,3,cold,262144,1453701[1453633..1455795],27868[27672..29377],6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,20,3,cold,8388608,644275[643243..644379],21247[20541..21745],6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,20,3,warm,262144,4935[4822..5960],4932[4819..5958],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed,whole_shuffled,20,3,warm,8388608,4222[3887..4406],4220[3885..4405],0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_median,H-dir,mixed-full,directory,0,3,cold,262144,1582[1542..1614],1635[1581..1654],2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_median,H-dir,mixed-full,directory,0,3,cold,8388608,1562[1535..1587],1581[1571..1603],2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_median,H-dir,mixed-full,directory,0,3,warm,262144,312[301..326],312[302..326],0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_median,H-dir,mixed-full,directory,0,3,warm,8388608,308[304..308],307[304..307],0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_median,H-dir,mixed-full,one_large,0,3,cold,262144,21297[21251..22082],21339[21284..22046],2,0,2,2,45,0,11143599,11159983,43,11143599,2,0,11143599,2,11149312,10904777
pager_median,H-dir,mixed-full,one_large,0,3,cold,8388608,18815[18639..23475],18723[18684..23518],2,0,2,2,5,0,11143599,11159983,3,11143599,2,0,11143599,2,11149312,10904777
pager_median,H-dir,mixed-full,one_large,0,3,warm,262144,4301[4144..4337],4299[4141..4335],0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_median,H-dir,mixed-full,one_large,0,3,warm,8388608,4048[4035..4234],4045[4033..4231],0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_median,H-dir,mixed-full,one_small,0,3,cold,262144,1379[1350..1444],1420[1388..1431],2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_median,H-dir,mixed-full,one_small,0,3,cold,8388608,1363[1344..1449],1402[1385..1813],2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_median,H-dir,mixed-full,one_small,0,3,warm,262144,221[219..227],221[219..227],0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_median,H-dir,mixed-full,one_small,0,3,warm,8388608,221[213..227],221[213..228],0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_median,H-dir,mixed-full,whole_path,0,3,cold,262144,2803022[2762993..2861604],2800229[2758711..2852852],80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_path,0,3,cold,8388608,2464187[2433735..2479896],2460127[2430740..2475286],80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_path,0,3,warm,262144,891636[814073..956339],892420[814914..957314],0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_path,0,3,warm,8388608,835602[824617..877269],836659[825762..878682],0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_shuffled,0,3,cold,262144,2781608[2727040..2882671],2778812[2720858..2873313],80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_shuffled,0,3,cold,8388608,2449275[2422912..2468067],2444672[2420296..2464996],80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_shuffled,0,3,warm,262144,913523[875861..949023],914615[877057..950036],0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_median,H-dir,mixed-full,whole_shuffled,0,3,warm,8388608,873850[872971..881757],874701[874393..883189],0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_median,H-dir,small,directory,0,3,cold,262144,444[406..680],484[445..567],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,H-dir,small,directory,0,3,cold,8388608,452[412..494],471[450..534],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,H-dir,small,directory,0,3,warm,262144,26[26..29],26[26..30],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,H-dir,small,directory,0,3,warm,8388608,26[26..29],26[26..29],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,H-dir,small,directory,1,3,cold,262144,11137[11026..11170],584[531..620],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,H-dir,small,directory,1,3,cold,8388608,11121[11008..11125],571[487..606],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,H-dir,small,directory,1,3,warm,262144,25[25..33],26[25..33],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,H-dir,small,directory,1,3,warm,8388608,27[26..27],27[25..28],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,H-dir,small,directory,20,3,cold,262144,202297[202200..202416],1229[1197..1350],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,H-dir,small,directory,20,3,cold,8388608,201983[201744..202203],1189[1148..1205],2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_median,H-dir,small,directory,20,3,warm,262144,34[33..44],34[33..44],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,H-dir,small,directory,20,3,warm,8388608,34[32..42],34[32..42],0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_median,H-dir,small,one_small,0,3,cold,262144,413[309..460],439[347..501],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,H-dir,small,one_small,0,3,cold,8388608,390[309..447],428[347..483],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,H-dir,small,one_small,0,3,warm,262144,8[7..8],8[7..8],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,H-dir,small,one_small,0,3,warm,8388608,7[7..8],8[7..9],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,H-dir,small,one_small,1,3,cold,262144,11081[11029..11287],503[471..719],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,H-dir,small,one_small,1,3,cold,8388608,11090[10995..11131],558[489..577],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,H-dir,small,one_small,1,3,warm,262144,9[8..10],9[8..10],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,H-dir,small,one_small,1,3,warm,8388608,8[8..9],9[9..10],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,H-dir,small,one_small,20,3,cold,262144,202078[201896..202275],1136[1130..1159],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,H-dir,small,one_small,20,3,cold,8388608,201805[201797..202301],956[921..1031],2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_median,H-dir,small,one_small,20,3,warm,262144,16[16..21],17[16..21],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,H-dir,small,one_small,20,3,warm,8388608,16[16..18],16[16..18],0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_median,H-dir,small,whole_path,0,3,cold,262144,727[679..757],789[735..818],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_path,0,3,cold,8388608,841[642..865],856[699..924],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_path,0,3,warm,262144,49[48..49],49[48..50],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_path,0,3,warm,8388608,50[49..82],50[48..82],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_path,1,3,cold,262144,16709[16641..16932],892[848..1008],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_path,1,3,cold,8388608,16647[16579..16730],897[838..919],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_path,1,3,warm,262144,50[47..69],50[47..69],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_path,1,3,warm,8388608,52[50..52],51[50..52],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_path,20,3,cold,262144,303232[303059..303683],1806[1748..2213],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_path,20,3,cold,8388608,303531[303383..303628],1988[1903..2043],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_path,20,3,warm,262144,82[65..88],82[66..88],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_path,20,3,warm,8388608,80[65..83],80[65..82],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,0,3,cold,262144,745[741..751],803[793..809],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,0,3,cold,8388608,694[659..788],752[717..840],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,0,3,warm,262144,48[47..48],47[47..48],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,0,3,warm,8388608,48[46..54],47[46..54],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,1,3,cold,262144,16932[16780..16967],970[967..978],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,1,3,cold,8388608,16750[16617..16951],948[821..1065],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,1,3,warm,262144,55[49..57],55[50..57],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,1,3,warm,8388608,51[50..54],52[49..55],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,20,3,cold,262144,303592[303112..303637],1773[1756..2202],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,20,3,cold,8388608,303213[302251..303353],1888[1237..1948],3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,20,3,warm,262144,62[59..63],62[59..63],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small,whole_shuffled,20,3,warm,8388608,66[60..91],66[60..91],0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_median,H-dir,small-full,directory,0,3,cold,262144,6724[6594..7118],6615[6448..6648],2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_median,H-dir,small-full,directory,0,3,cold,8388608,5829[5796..5956],5873[5834..6006],2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_median,H-dir,small-full,directory,0,3,warm,262144,1945[1890..2031],1943[1888..2029],0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_median,H-dir,small-full,directory,0,3,warm,8388608,1936[1924..1940],1934[1922..1937],0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_median,H-dir,small-full,one_small,0,3,cold,262144,6033[6006..6387],6102[6071..6446],2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_median,H-dir,small-full,one_small,0,3,cold,8388608,5238[5214..5373],5211[5074..5267],2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_median,H-dir,small-full,one_small,0,3,warm,262144,1873[1810..1908],1872[1807..1907],0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_median,H-dir,small-full,one_small,0,3,warm,8388608,1818[1806..2141],1816[1804..1875],0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_median,H-dir,small-full,whole_path,0,3,cold,262144,218934[215783..252700],223613[220639..238209],381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_path,0,3,cold,8388608,223362[215079..239230],224698[220098..234291],381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_path,0,3,warm,262144,52349[50428..57777],58306[56498..60237],0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_path,0,3,warm,8388608,61034[58506..64454],61152[60383..62970],0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_shuffled,0,3,cold,262144,410474[398788..459542],530678[520700..555812],381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_shuffled,0,3,cold,8388608,414690[402043..421625],529384[521550..532702],381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_shuffled,0,3,warm,262144,246342[240303..255244],367804[365829..373185],0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_median,H-dir,small-full,whole_shuffled,0,3,warm,8388608,247681[241654..249252],369785[364567..372097],0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_median,P,mixed,directory,0,3,cold,262144,275[271..277],310[309..313],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,directory,0,3,cold,8388608,296[279..333],336[313..370],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,directory,0,3,warm,262144,4,4[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,directory,0,3,warm,8388608,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,directory,1,3,cold,262144,10956[10894..11214],387[385..517],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,directory,1,3,cold,8388608,10966[10946..11040],405[405..439],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,directory,1,3,warm,262144,5[5..6],6[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,directory,1,3,warm,8388608,5[5..12],5[5..12],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,directory,20,3,cold,262144,201914[201873..201920],921[912..961],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,directory,20,3,cold,8388608,202229[202068..202232],992[919..1057],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,directory,20,3,warm,262144,13[13..16],14[12..16],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,directory,20,3,warm,8388608,14[14..18],14[13..18],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,one_large,0,3,cold,262144,19114[18807..21056],19073[18845..21128],3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,0,3,cold,8388608,16026[15903..16508],16084[15969..16388],3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,0,3,warm,262144,3684[3588..3795],3682[3585..3753],0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,0,3,warm,8388608,3700[3693..3779],3690[3682..3776],0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,1,3,cold,262144,78185[77441..78562],19648[19101..20049],3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,1,3,cold,8388608,32663[31723..32787],16607[15592..16717],3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,1,3,warm,262144,3631[3599..3715],3628[3597..3713],0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,1,3,warm,8388608,3731[3727..3748],3729[3724..3745],0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,20,3,cold,262144,1130714[1130148..1131152],26261[26049..26919],3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,20,3,cold,8388608,321418[320637..322518],20038[19038..21153],3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,20,3,warm,262144,5428[4885..5460],5425[4882..5437],0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_median,P,mixed,one_large,20,3,warm,8388608,4628[3907..4812],4624[3905..4808],0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_median,P,mixed,one_small,0,3,cold,262144,312[300..325],340[334..700],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,one_small,0,3,cold,8388608,278[278..299],317[312..333],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,one_small,0,3,warm,262144,4,5[4..5],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,one_small,0,3,warm,8388608,4[4..5],4[4..6],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,one_small,1,3,cold,262144,11017[10931..11075],405[378..466],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,one_small,1,3,cold,8388608,10992[10972..11230],414[405..610],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,one_small,1,3,warm,262144,5[5..12],6[5..13],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,one_small,1,3,warm,8388608,5[5..6],6[5..6],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,one_small,20,3,cold,262144,201873[201798..202128],906[841..1296],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,one_small,20,3,cold,8388608,201861[201780..202185],892[874..945],2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_median,P,mixed,one_small,20,3,warm,262144,13[12..15],13[12..15],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,one_small,20,3,warm,8388608,14[13..23],14[12..22],0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_median,P,mixed,whole_path,0,3,cold,262144,18892[18445..21403],18965[18430..21313],4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,0,3,cold,8388608,15879[15410..19285],15967[15481..19380],4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,0,3,warm,262144,3772[3594..3894],3770[3592..3883],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,0,3,warm,8388608,3827[3613..4036],3824[3606..4034],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,1,3,cold,262144,84586[83213..84996],20851[19427..20930],4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,1,3,cold,8388608,38251[37216..38598],16873[15859..17254],4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,1,3,warm,262144,3855[3664..4295],3833[3661..4292],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,1,3,warm,8388608,3876[3492..4027],3874[3488..4024],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,20,3,cold,262144,1231531[1230749..1231960],26217[26157..26539],4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,20,3,cold,8388608,421442[419731..423751],19715[17976..22065],4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,20,3,warm,262144,5153[4618..5259],5152[4616..5256],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_path,20,3,warm,8388608,4511[4165..5829],4508[4162..5825],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,0,3,cold,262144,18512[18402..18542],18575[18489..18890],4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,0,3,cold,8388608,15814[15277..16232],15898[15337..15991],4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,0,3,warm,262144,3724[3717..3767],3715[3713..3765],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,0,3,warm,8388608,3663[3602..3704],3661[3600..3702],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,1,3,cold,262144,83417[83230..84479],19753[19693..20668],4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,1,3,cold,8388608,37550[36680..38363],16290[15351..16847],4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,1,3,warm,262144,3730[3689..3911],3728[3686..3909],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,1,3,warm,8388608,3743[3579..3798],3741[3577..3796],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,20,3,cold,262144,1230844[1230708..1231151],25900[25660..26486],4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,20,3,cold,8388608,422742[420876..423875],20722[18944..22184],4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,20,3,warm,262144,4734[4442..4857],4724[4439..4855],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed,whole_shuffled,20,3,warm,8388608,4495[3789..5376],4492[3786..5374],0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_median,P,mixed-full,directory,0,3,cold,262144,6926[5547..7146],6964[5586..7175],2,0,2,2,4,0,8494986,522708,2,506324,2,51,456576,2,507904,212396
pager_median,P,mixed-full,directory,0,3,cold,8388608,11111[10506..12671],11153[10551..11320],2,0,2,2,4,0,8494986,8511370,2,8494986,2,51,456576,2,8499200,212396
pager_median,P,mixed-full,directory,0,3,warm,262144,324[312..338],324[312..337],0,0,0,0,0,0,0,0,0,0,0,53,456576,2,507904,212396
pager_median,P,mixed-full,directory,0,3,warm,8388608,351[324..377],350[324..376],0,0,0,0,0,0,0,0,0,0,0,53,456576,2,8499200,212396
pager_median,P,mixed-full,one_large,0,3,cold,262144,21768[20995..22314],21652[21042..22382],3,0,3,3,46,0,11148957,11173533,43,11148957,3,0,11148957,3,11153408,10904777
pager_median,P,mixed-full,one_large,0,3,cold,8388608,18554[17262..20594],18624[17311..20546],3,0,3,3,6,0,11148957,11173533,3,11148957,3,0,11148957,3,11153408,10904777
pager_median,P,mixed-full,one_large,0,3,warm,262144,4317[4223..4385],4220[4198..4314],0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_median,P,mixed-full,one_large,0,3,warm,8388608,4213[4106..4222],4209[4103..4219],0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_median,P,mixed-full,one_small,0,3,cold,262144,4983[4767..5085],5025[4806..5127],2,0,2,2,4,0,8494986,522708,2,506324,2,0,248001,2,507904,3821
pager_median,P,mixed-full,one_small,0,3,cold,8388608,9510[9128..9519],9545[9162..9562],2,0,2,2,4,0,8494986,8511370,2,8494986,2,0,248001,2,8499200,3821
pager_median,P,mixed-full,one_small,0,3,warm,262144,224[218..231],223[218..231],0,0,0,0,0,0,0,0,0,0,0,2,248001,2,507904,3821
pager_median,P,mixed-full,one_small,0,3,warm,8388608,242[231..268],241[231..268],0,0,0,0,0,0,0,0,0,0,0,2,248001,2,8499200,3821
pager_median,P,mixed-full,whole_path,0,3,cold,262144,2289614[2228157..2428384],2276224[2214335..2383722],158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_path,0,3,cold,8388608,1907021[1879997..2102560],1892163[1865786..2095034],158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_path,0,3,warm,262144,636491[618070..661005],637153[619094..661850],0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_path,0,3,warm,8388608,635579[634546..678792],636448[635653..679660],0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_shuffled,0,3,cold,262144,2357149[2330486..2534446],2346021[2317738..2491855],158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_shuffled,0,3,cold,8388608,2012100[1966820..2166742],1998753[1956261..2157113],158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_shuffled,0,3,warm,262144,663093[611694..782673],663981[612636..779543],0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_median,P,mixed-full,whole_shuffled,0,3,warm,8388608,663383[606555..707256],664198[607358..708127],0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_median,P,small,directory,0,3,cold,262144,583[573..599],621[611..639],2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_median,P,small,directory,0,3,cold,8388608,634[522..655],672[561..695],2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_median,P,small,directory,0,3,warm,262144,26[26..27],27[26..27],0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_median,P,small,directory,0,3,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_median,P,small,directory,1,3,cold,262144,11293[11271..11329],718[716..772],2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_median,P,small,directory,1,3,cold,8388608,11251[11217..11290],699[695..1139],2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_median,P,small,directory,1,3,warm,262144,26[26..27],26[26..27],0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_median,P,small,directory,1,3,warm,8388608,28[27..28],27[27..28],0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_median,P,small,directory,20,3,cold,262144,202382[202286..202519],1355[1256..1540],2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_median,P,small,directory,20,3,cold,8388608,202460[202215..202566],1370[1334..1391],2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_median,P,small,directory,20,3,warm,262144,44[36..74],44[36..74],0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_median,P,small,directory,20,3,warm,8388608,34[31..36],34[32..37],0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_median,P,small,one_small,0,3,cold,262144,547[475..554],586[522..591],2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_median,P,small,one_small,0,3,cold,8388608,564[540..699],604[580..735],2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_median,P,small,one_small,0,3,warm,262144,8,9[8..9],0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_median,P,small,one_small,0,3,warm,8388608,8[8..19],8[7..19],0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_median,P,small,one_small,1,3,cold,262144,11252[11202..11430],690[656..748],2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_median,P,small,one_small,1,3,cold,8388608,11221[11190..11231],672[647..715],2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_median,P,small,one_small,1,3,warm,262144,11[8..11],11[9..11],0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_median,P,small,one_small,1,3,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_median,P,small,one_small,20,3,cold,262144,202300[201654..202421],1194[895..1349],2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_median,P,small,one_small,20,3,cold,8388608,202438[202408..202440],1340[1327..1475],2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_median,P,small,one_small,20,3,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_median,P,small,one_small,20,3,warm,8388608,17[16..17],17[15..17],0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_median,P,small,whole_path,0,3,cold,262144,670[607..747],695[644..786],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_path,0,3,cold,8388608,666[566..768],701[603..811],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_path,0,3,warm,262144,53[48..67],53[48..66],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_path,0,3,warm,8388608,47[46..48],48[46..49],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_path,1,3,cold,262144,11309[11259..11375],774[737..846],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_path,1,3,cold,8388608,11397[11370..11426],837[808..850],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_path,1,3,warm,262144,50[49..64],49[49..64],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_path,1,3,warm,8388608,53[48..53],52[48..54],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_path,20,3,cold,262144,202516[202443..202652],1390[1296..1423],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_path,20,3,cold,8388608,202747[202357..202763],1433[1425..1525],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_path,20,3,warm,262144,60[56..62],60[56..63],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_path,20,3,warm,8388608,65[61..89],65[60..89],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_shuffled,0,3,cold,262144,614[586..633],672[652..867],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_shuffled,0,3,cold,8388608,644[571..736],686[609..774],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_shuffled,0,3,warm,262144,49[46..50],49[47..50],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_shuffled,0,3,warm,8388608,62[48..64],61[48..64],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_shuffled,1,3,cold,262144,11320[11238..11412],762[683..890],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_shuffled,1,3,cold,8388608,11294[11272..11542],927[783..1006],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_shuffled,1,3,warm,262144,48[46..52],48[47..53],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_shuffled,1,3,warm,8388608,60[50..68],60[50..69],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_shuffled,20,3,cold,262144,202412[202326..202554],1333[1306..1506],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_shuffled,20,3,cold,8388608,202379[202142..202860],1378[1281..1433],2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_median,P,small,whole_shuffled,20,3,warm,262144,60[56..64],60[56..65],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small,whole_shuffled,20,3,warm,8388608,59[58..62],59[57..62],0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_median,P,small-full,directory,0,3,cold,262144,10148[9931..10213],10149[9987..10200],2,0,2,2,12,0,10700640,2591107,10,2574723,3,52,2542618,2,2576384,230039
pager_median,P,small-full,directory,0,3,cold,8388608,15154[14905..15493],15249[15197..15346],2,0,2,2,4,0,10700640,10717024,2,10700640,2,52,2542618,2,10702848,230039
pager_median,P,small-full,directory,0,3,warm,262144,1925[1895..1989],1923[1892..1986],0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,2576384,230039
pager_median,P,small-full,directory,0,3,warm,8388608,1949[1949..2110],1947[1947..2049],0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,10702848,230039
pager_median,P,small-full,one_small,0,3,cold,262144,9351[9239..9513],9421[9314..9585],2,0,2,2,12,0,10700640,2591107,10,2574723,3,0,2315639,2,2576384,3060
pager_median,P,small-full,one_small,0,3,cold,8388608,13235[12987..13806],13281[13031..13852],2,0,2,2,4,0,10700640,10717024,2,10700640,2,0,2315639,2,10702848,3060
pager_median,P,small-full,one_small,0,3,warm,262144,1810[1804..1867],1808[1802..1865],0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,2576384,3060
pager_median,P,small-full,one_small,0,3,warm,8388608,1852[1852..1898],1850[1850..1895],0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,10702848,3060
pager_median,P,small-full,whole_path,0,3,cold,262144,211874[193470..214243],202050[194422..206143],11,0,11,11,333,0,84157812,84247924,322,84157812,315,19687,84157812,11,84172800,81845233
pager_median,P,small-full,whole_path,0,3,cold,8388608,137561[133412..140475],136680[132373..139250],11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_median,P,small-full,whole_path,0,3,warm,262144,40969[39193..42165],40979[39233..42202],0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_median,P,small-full,whole_path,0,3,warm,8388608,39396[39194..40876],39421[39168..40914],0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_median,P,small-full,whole_shuffled,0,3,cold,262144,213049[209960..215398],206741[203553..209704],11,0,11,11,333,0,84157812,84247924,322,84157812,312,19690,84157812,11,84172800,81845233
pager_median,P,small-full,whole_shuffled,0,3,cold,8388608,152393[150714..165152],151852[150117..164460],11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_median,P,small-full,whole_shuffled,0,3,warm,262144,55110[53127..58551],55206[53204..58686],0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_median,P,small-full,whole_shuffled,0,3,warm,8388608,53500[52546..59238],53582[52623..59318],0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
```

</details>

<details>
<summary>All 2,160 raw pager observations</summary>

```csv
pager_record,layout,tree,op,latency_ms,rep,pass,unit_B,wall_us,cpu_us,sidecar,sidecar_hits,head,get,range,sidecar_B,get_B,range_B,fill,fill_B,resolves,local_span_hits,pager_read_B,cache_blob_files,cache_accounted_B,file_requested_B
pager_raw,P,small,whole_path,0,1,cold,8388608,768,811,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,0,1,warm,8388608,47,48,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,1,cold,8388608,736,774,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,1,warm,8388608,64,64,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,0,1,cold,8388608,655,695,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,0,1,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,0,1,cold,8388608,699,735,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,0,1,warm,8388608,19,19,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,0,1,cold,262144,747,786,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,0,1,warm,262144,53,53,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,1,cold,262144,614,652,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,1,warm,262144,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,0,1,cold,262144,583,621,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,0,1,warm,262144,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,0,1,cold,262144,547,586,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,0,1,warm,262144,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,0,1,cold,8388608,14376,4802,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,0,1,warm,8388608,74,74,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,1,cold,8388608,3719,4505,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,1,warm,8388608,61,62,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,0,1,cold,8388608,1887,2295,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,0,1,warm,8388608,33,33,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,0,1,cold,8388608,332,370,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,0,1,warm,8388608,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,0,1,cold,262144,3597,4389,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,0,1,warm,262144,56,56,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,1,cold,262144,4104,4589,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,1,warm,262144,74,74,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,0,1,cold,262144,2401,2659,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,0,1,warm,262144,82,82,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,0,1,cold,262144,274,312,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,0,1,warm,262144,9,9,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,0,1,cold,8388608,771,829,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,0,1,warm,8388608,50,51,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,1,cold,8388608,774,830,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,1,warm,8388608,47,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,0,1,cold,8388608,406,443,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,0,1,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,0,1,cold,8388608,404,442,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,0,1,warm,8388608,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,0,1,cold,262144,805,862,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,0,1,warm,262144,49,49,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,1,cold,262144,805,863,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,1,warm,262144,61,62,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,0,1,cold,262144,478,517,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,0,1,warm,262144,25,25,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,0,1,cold,262144,417,456,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,0,1,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,0,1,cold,8388608,3590,4347,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,0,1,warm,8388608,88,88,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,1,cold,8388608,3672,4287,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,1,warm,8388608,58,59,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,0,1,cold,8388608,1960,2286,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,0,1,warm,8388608,41,41,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,0,1,cold,8388608,305,343,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,0,1,warm,8388608,9,10,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,0,1,cold,262144,3533,4260,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,0,1,warm,262144,63,64,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,1,cold,262144,3753,4426,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,1,warm,262144,179,179,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,0,1,cold,262144,2005,2386,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,0,1,warm,262144,68,68,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,0,1,cold,262144,310,348,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,0,1,warm,262144,9,9,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,0,1,cold,8388608,841,856,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,0,1,warm,8388608,82,82,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,1,cold,8388608,788,840,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,1,warm,8388608,54,54,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,0,1,cold,8388608,494,534,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,0,1,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,0,1,cold,8388608,390,428,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,0,1,warm,8388608,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,0,1,cold,262144,727,789,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,0,1,warm,262144,49,49,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,1,cold,262144,751,809,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,1,warm,262144,47,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,0,1,cold,262144,680,567,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,0,1,warm,262144,29,30,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,0,1,cold,262144,413,439,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,0,1,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,1,1,cold,8388608,11426,850,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,1,1,warm,8388608,53,54,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,1,cold,8388608,11294,783,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,1,warm,8388608,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,1,1,cold,8388608,11217,699,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,1,1,warm,8388608,28,28,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,1,1,cold,8388608,11231,715,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,1,1,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,1,1,cold,262144,11259,737,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,1,1,warm,262144,50,49,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,1,cold,262144,11412,890,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,1,warm,262144,52,53,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,1,1,cold,262144,11271,716,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,1,1,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,1,1,cold,262144,11202,656,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,1,1,warm,262144,11,11,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,1,1,cold,8388608,227677,8334,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,1,1,warm,8388608,106,106,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,1,cold,8388608,227067,7996,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,1,warm,8388608,94,94,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,1,1,cold,8388608,114231,3417,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,1,1,warm,8388608,51,52,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,1,1,cold,8388608,10981,453,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,1,1,warm,8388608,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,1,1,cold,262144,223980,7159,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,1,1,warm,262144,90,90,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,1,cold,262144,225900,8250,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,1,warm,262144,97,98,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,1,1,cold,262144,115113,4264,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,1,1,warm,262144,58,58,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,1,1,cold,262144,10964,406,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,1,1,warm,262144,12,12,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,1,1,cold,8388608,16800,984,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,1,1,warm,8388608,59,59,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,1,cold,8388608,16784,957,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,1,warm,8388608,55,56,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,1,1,cold,8388608,11138,611,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,1,1,warm,8388608,31,31,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,1,1,cold,8388608,11053,526,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,1,1,warm,8388608,11,11,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,1,1,cold,262144,16819,1002,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,1,1,warm,262144,68,69,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,1,cold,262144,16706,901,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,1,warm,262144,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,1,1,cold,262144,11083,559,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,1,1,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,1,1,cold,262144,11172,619,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,1,1,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,1,1,cold,8388608,211154,6852,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,1,1,warm,8388608,100,100,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,1,cold,8388608,214100,8547,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,1,warm,8388608,116,116,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,1,1,cold,8388608,112098,4593,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,1,1,warm,8388608,58,58,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,1,1,cold,8388608,11088,365,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,1,1,warm,8388608,18,19,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,1,1,cold,262144,211804,6965,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,1,1,warm,262144,120,120,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,1,cold,262144,212692,8193,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,1,warm,262144,96,97,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,1,1,cold,262144,111146,3858,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,1,1,warm,262144,54,54,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,1,1,cold,262144,10932,353,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,1,1,warm,262144,9,10,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,1,1,cold,8388608,16730,897,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,1,1,warm,8388608,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,1,cold,8388608,16951,1065,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,1,warm,8388608,54,55,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,1,1,cold,8388608,11121,571,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,1,1,warm,8388608,26,25,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,1,1,cold,8388608,11090,558,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,1,1,warm,8388608,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,1,1,cold,262144,16709,892,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,1,1,warm,262144,47,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,1,cold,262144,16932,967,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,1,warm,262144,55,55,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,1,1,cold,262144,11170,620,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,1,1,warm,262144,25,25,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,1,1,cold,262144,11287,719,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,1,1,warm,262144,9,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,20,1,cold,8388608,202763,1525,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,20,1,warm,8388608,65,65,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,1,cold,8388608,202860,1433,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,1,warm,8388608,59,59,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,20,1,cold,8388608,202460,1370,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,20,1,warm,8388608,34,34,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,20,1,cold,8388608,202440,1475,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,20,1,warm,8388608,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,20,1,cold,262144,202516,1390,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,20,1,warm,262144,60,60,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,1,cold,262144,202554,1506,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,1,warm,262144,64,65,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,20,1,cold,262144,202519,1540,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,20,1,warm,262144,36,36,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,20,1,cold,262144,202300,1194,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,20,1,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,20,1,cold,8388608,4139378,18127,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,20,1,warm,8388608,149,150,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,1,cold,8388608,4142649,19862,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,1,warm,8388608,134,134,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,20,1,cold,8388608,2118597,8658,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,20,1,warm,8388608,82,82,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,20,1,cold,8388608,201931,969,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,20,1,warm,8388608,18,19,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,20,1,cold,262144,4138866,18247,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,20,1,warm,262144,167,167,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,1,cold,262144,4144091,19888,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,1,warm,262144,132,132,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,20,1,cold,262144,2119369,10233,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,20,1,warm,262144,82,83,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,20,1,cold,262144,202050,997,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,20,1,warm,262144,19,19,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,20,1,cold,8388608,302910,1722,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,20,1,warm,8388608,67,67,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,1,cold,8388608,303239,1825,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,1,warm,8388608,60,61,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,20,1,cold,8388608,202056,1091,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,20,1,warm,8388608,35,35,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,20,1,cold,8388608,201678,956,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,20,1,warm,8388608,16,16,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,20,1,cold,262144,303404,1818,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,20,1,warm,262144,64,64,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,1,cold,262144,303096,1723,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,1,warm,262144,57,57,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,20,1,cold,262144,201904,970,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,20,1,warm,262144,35,35,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,20,1,cold,262144,202625,1170,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,20,1,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,20,1,cold,8388608,3834263,16426,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,20,1,warm,8388608,150,150,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,1,cold,8388608,3834403,17583,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,1,warm,8388608,152,151,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,20,1,cold,8388608,2018813,9011,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,20,1,warm,8388608,77,78,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,20,1,cold,8388608,201869,926,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,20,1,warm,8388608,18,18,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,20,1,cold,262144,3834941,17441,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,20,1,warm,262144,169,169,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,1,cold,262144,3838391,18617,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,1,warm,262144,137,136,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,20,1,cold,262144,2018575,9279,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,20,1,warm,262144,72,72,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,20,1,cold,262144,202015,974,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,20,1,warm,262144,17,16,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,20,1,cold,8388608,303531,2043,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,20,1,warm,8388608,65,65,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,1,cold,8388608,303213,1888,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,1,warm,8388608,91,91,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,20,1,cold,8388608,201983,1189,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,20,1,warm,8388608,32,32,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,20,1,cold,8388608,202301,1031,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,20,1,warm,8388608,16,16,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,20,1,cold,262144,303059,1806,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,20,1,warm,262144,65,66,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,1,cold,262144,303112,1773,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,1,warm,262144,63,63,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,20,1,cold,262144,202200,1197,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,20,1,warm,262144,34,34,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,20,1,cold,262144,202275,1130,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,20,1,warm,262144,16,16,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,A,small,whole_path,0,2,cold,262144,3719,4501,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,0,2,warm,262144,74,74,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,2,cold,262144,4010,4710,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,2,warm,262144,74,74,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,0,2,cold,262144,2262,2464,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,0,2,warm,262144,33,33,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,0,2,cold,262144,294,333,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,0,2,warm,262144,9,8,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,0,2,cold,8388608,3728,4508,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,0,2,warm,8388608,60,61,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,2,cold,8388608,3815,4897,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,2,warm,8388608,67,68,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,0,2,cold,8388608,1940,2329,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,0,2,warm,8388608,36,36,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,0,2,cold,8388608,291,328,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,0,2,warm,8388608,9,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,0,2,cold,262144,750,807,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,0,2,warm,262144,46,46,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,2,cold,262144,787,846,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,2,warm,262144,46,46,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,0,2,cold,262144,400,436,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,0,2,warm,262144,24,24,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,0,2,cold,262144,423,462,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,0,2,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,0,2,cold,8388608,732,791,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,0,2,warm,8388608,46,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,2,cold,8388608,712,770,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,2,warm,8388608,46,45,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,0,2,cold,8388608,426,464,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,0,2,warm,8388608,25,25,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,0,2,cold,8388608,412,454,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,0,2,warm,8388608,7,7,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,0,2,cold,262144,3543,4191,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,0,2,warm,262144,62,63,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,2,cold,262144,3542,4262,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,2,warm,262144,60,60,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,0,2,cold,262144,1944,2321,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,0,2,warm,262144,43,44,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,0,2,cold,262144,267,305,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,0,2,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,0,2,cold,8388608,3559,4270,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,0,2,warm,8388608,60,61,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,2,cold,8388608,3488,4204,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,2,warm,8388608,61,61,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,0,2,cold,8388608,1814,2175,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,0,2,warm,8388608,34,34,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,0,2,cold,8388608,304,345,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,0,2,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,0,2,cold,262144,679,735,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,0,2,warm,262144,49,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,2,cold,262144,745,803,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,2,warm,262144,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,0,2,cold,262144,406,445,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,0,2,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,0,2,cold,262144,309,347,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,0,2,warm,262144,7,7,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,0,2,cold,8388608,642,699,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,0,2,warm,8388608,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,2,cold,8388608,694,752,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,2,warm,8388608,48,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,0,2,cold,8388608,412,450,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,0,2,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,0,2,cold,8388608,309,347,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,0,2,warm,8388608,7,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,0,2,cold,262144,607,644,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,0,2,warm,262144,67,66,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,2,cold,262144,586,867,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,2,warm,262144,49,49,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,0,2,cold,262144,573,611,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,0,2,warm,262144,26,27,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,0,2,cold,262144,554,591,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,0,2,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,0,2,cold,8388608,566,603,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,0,2,warm,8388608,48,49,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,2,cold,8388608,571,609,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,2,warm,8388608,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,0,2,cold,8388608,522,561,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,0,2,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,0,2,cold,8388608,540,580,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,0,2,warm,8388608,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,1,2,cold,262144,228200,7616,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,1,2,warm,262144,121,122,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,2,cold,262144,228889,7876,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,2,warm,262144,116,116,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,1,2,cold,262144,116190,3674,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,1,2,warm,262144,57,57,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,1,2,cold,262144,10970,428,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,1,2,warm,262144,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,1,2,cold,8388608,228682,7504,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,1,2,warm,8388608,117,116,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,2,cold,8388608,228749,8103,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,2,warm,8388608,119,119,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,1,2,cold,8388608,117146,3913,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,1,2,warm,8388608,72,72,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,1,2,cold,8388608,10953,411,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,1,2,warm,8388608,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,1,2,cold,262144,16722,942,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,1,2,warm,262144,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,2,cold,262144,16768,932,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,2,warm,262144,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,1,2,cold,262144,11031,520,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,1,2,warm,262144,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,1,2,cold,262144,10996,660,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,1,2,warm,262144,14,14,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,1,2,cold,8388608,16627,808,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,1,2,warm,8388608,53,53,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,2,cold,8388608,16650,885,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,2,warm,8388608,50,49,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,1,2,cold,8388608,11108,580,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,1,2,warm,8388608,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,1,2,cold,8388608,11101,516,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,1,2,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,1,2,cold,262144,211981,7284,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,1,2,warm,262144,99,100,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,2,cold,262144,211621,7064,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,2,warm,262144,119,118,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,1,2,cold,262144,111502,3862,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,1,2,warm,262144,61,62,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,1,2,cold,262144,10960,408,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,1,2,warm,262144,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,1,2,cold,8388608,213417,8442,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,1,2,warm,8388608,121,121,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,2,cold,8388608,211889,7127,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,2,warm,8388608,90,90,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,1,2,cold,8388608,110607,3657,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,1,2,warm,8388608,53,53,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,1,2,cold,8388608,10912,407,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,1,2,warm,8388608,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,1,2,cold,262144,16932,1008,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,1,2,warm,262144,69,69,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,2,cold,262144,16780,978,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,2,warm,262144,49,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,1,2,cold,262144,11137,584,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,1,2,warm,262144,33,33,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,1,2,cold,262144,11029,471,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,1,2,warm,262144,10,10,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,1,2,cold,8388608,16579,838,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,1,2,warm,8388608,52,51,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,2,cold,8388608,16617,821,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,2,warm,8388608,51,52,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,1,2,cold,8388608,11008,487,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,1,2,warm,8388608,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,1,2,cold,8388608,11131,577,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,1,2,warm,8388608,9,10,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,1,2,cold,262144,11375,846,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,1,2,warm,262144,64,64,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,2,cold,262144,11238,683,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,2,warm,262144,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,1,2,cold,262144,11329,772,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,1,2,warm,262144,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,1,2,cold,262144,11252,690,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,1,2,warm,262144,11,11,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,1,2,cold,8388608,11370,808,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,1,2,warm,8388608,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,2,cold,8388608,11272,927,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,2,warm,8388608,60,60,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,1,2,cold,8388608,11290,1139,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,1,2,warm,8388608,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,1,2,cold,8388608,11221,672,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,1,2,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,20,2,cold,262144,4142681,20239,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,20,2,warm,262144,163,163,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,2,cold,262144,4141023,19767,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,2,warm,262144,150,150,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,20,2,cold,262144,2121994,10548,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,20,2,warm,262144,114,114,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,20,2,cold,262144,202009,1115,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,20,2,warm,262144,19,18,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,20,2,cold,8388608,4142461,21144,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,20,2,warm,8388608,180,180,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,2,cold,8388608,4142889,21475,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,2,warm,8388608,126,125,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,20,2,cold,8388608,2122320,11481,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,20,2,warm,8388608,97,97,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,20,2,cold,8388608,202491,1151,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,20,2,warm,8388608,17,17,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,20,2,cold,262144,303126,1710,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,20,2,warm,262144,75,75,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,2,cold,262144,303496,2005,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,2,warm,262144,57,57,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,20,2,cold,262144,202312,1165,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,20,2,warm,262144,61,61,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,20,2,cold,262144,202197,1157,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,20,2,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,20,2,cold,8388608,303554,1876,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,20,2,warm,8388608,75,75,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,2,cold,8388608,303530,2002,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,2,warm,8388608,58,57,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,20,2,cold,8388608,202284,1151,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,20,2,warm,8388608,34,35,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,20,2,cold,8388608,202440,1206,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,20,2,warm,8388608,16,16,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,20,2,cold,262144,3840451,19984,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,20,2,warm,262144,120,120,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,2,cold,262144,3841291,20608,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,2,warm,262144,100,99,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,20,2,cold,262144,2021566,10756,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,20,2,warm,262144,83,84,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,20,2,cold,262144,202056,1872,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,20,2,warm,262144,18,19,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,20,2,cold,8388608,3836738,18079,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,20,2,warm,8388608,146,145,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,2,cold,8388608,3836592,17457,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,2,warm,8388608,186,186,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,20,2,cold,8388608,2019786,9998,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,20,2,warm,8388608,61,61,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,20,2,cold,8388608,202067,958,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,20,2,warm,8388608,18,18,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,20,2,cold,262144,303683,2213,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,20,2,warm,262144,82,82,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,2,cold,262144,303592,2202,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,2,warm,262144,59,59,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,20,2,cold,262144,202416,1350,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,20,2,warm,262144,44,44,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,20,2,cold,262144,202078,1136,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,20,2,warm,262144,21,21,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,20,2,cold,8388608,303628,1903,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,20,2,warm,8388608,80,80,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,2,cold,8388608,303353,1948,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,2,warm,8388608,66,66,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,20,2,cold,8388608,201744,1148,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,20,2,warm,8388608,42,42,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,20,2,cold,8388608,201805,956,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,20,2,warm,8388608,18,18,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,20,2,cold,262144,202443,1423,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,20,2,warm,262144,62,63,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,2,cold,262144,202326,1306,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,2,warm,262144,56,56,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,20,2,cold,262144,202382,1355,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,20,2,warm,262144,44,44,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,20,2,cold,262144,202421,1349,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,20,2,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,20,2,cold,8388608,202357,1425,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,20,2,warm,8388608,61,60,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,2,cold,8388608,202142,1378,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,2,warm,8388608,58,57,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,20,2,cold,8388608,202566,1391,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,20,2,warm,8388608,31,32,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,20,2,cold,8388608,202408,1327,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,20,2,warm,8388608,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,B-dir,small,whole_path,0,3,cold,8388608,840,897,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,0,3,warm,8388608,50,49,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,3,cold,8388608,828,887,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,3,warm,8388608,47,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,0,3,cold,8388608,382,419,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,0,3,warm,8388608,30,31,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,0,3,cold,8388608,447,500,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,0,3,warm,8388608,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,0,3,cold,262144,667,725,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,0,3,warm,262144,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,3,cold,262144,820,861,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,0,3,warm,262144,49,49,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,0,3,cold,262144,508,549,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,0,3,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,0,3,cold,262144,416,450,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,0,3,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,0,3,cold,8388608,3705,4318,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,0,3,warm,8388608,85,85,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,3,cold,8388608,3471,4228,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,3,warm,8388608,63,64,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,0,3,cold,8388608,1966,2359,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,0,3,warm,8388608,35,35,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,0,3,cold,8388608,217,259,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,0,3,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,0,3,cold,262144,3573,4186,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,0,3,warm,262144,67,67,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,3,cold,262144,3606,4283,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,0,3,warm,262144,63,63,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,0,3,cold,262144,1855,3106,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,0,3,warm,262144,32,32,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,0,3,cold,262144,242,279,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,0,3,warm,262144,8,9,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,0,3,cold,8388608,865,924,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,0,3,warm,8388608,49,48,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,3,cold,8388608,659,717,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,3,warm,8388608,46,46,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,0,3,cold,8388608,452,471,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,0,3,warm,8388608,29,29,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,0,3,cold,8388608,447,483,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,0,3,warm,8388608,7,7,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,0,3,cold,262144,757,818,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,0,3,warm,262144,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,3,cold,262144,741,793,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,0,3,warm,262144,48,47,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,0,3,cold,262144,444,484,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,0,3,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,0,3,cold,262144,460,501,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,0,3,warm,262144,8,8,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,0,3,cold,8388608,666,701,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,0,3,warm,8388608,46,46,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,3,cold,8388608,644,686,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,3,warm,8388608,62,61,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,0,3,cold,8388608,634,672,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,0,3,warm,8388608,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,0,3,cold,8388608,564,604,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,0,3,warm,8388608,8,7,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,0,3,cold,262144,670,695,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,0,3,warm,262144,48,48,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,3,cold,262144,633,672,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,0,3,warm,262144,46,47,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,0,3,cold,262144,599,639,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,0,3,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,0,3,cold,262144,475,522,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,0,3,warm,262144,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,0,3,cold,8388608,3660,4444,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,0,3,warm,8388608,60,60,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,3,cold,8388608,3739,4524,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,3,warm,8388608,68,68,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,0,3,cold,8388608,1997,2400,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,0,3,warm,8388608,35,34,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,0,3,cold,8388608,277,311,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,0,3,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,0,3,cold,262144,3746,4520,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,0,3,warm,262144,62,62,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,3,cold,262144,3637,4408,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,0,3,warm,262144,70,70,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,0,3,cold,262144,1959,2355,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,0,3,warm,262144,35,35,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,0,3,cold,262144,252,290,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,0,3,warm,262144,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,1,3,cold,8388608,16857,1062,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,1,3,warm,8388608,66,66,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,3,cold,8388608,17021,1147,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,3,warm,8388608,52,52,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,1,3,cold,8388608,11175,629,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,1,3,warm,8388608,27,27,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,1,3,cold,8388608,11200,652,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,1,3,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,1,3,cold,262144,17322,1032,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,1,3,warm,262144,62,62,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,3,cold,262144,16916,1021,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,1,3,warm,262144,60,60,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,1,3,cold,262144,10997,479,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,1,3,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,1,3,cold,262144,11074,507,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,1,3,warm,262144,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,1,3,cold,8388608,213886,8874,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,1,3,warm,8388608,107,108,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,3,cold,8388608,210692,7049,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,3,warm,8388608,125,125,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,1,3,cold,8388608,111746,4180,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,1,3,warm,8388608,70,71,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,1,3,cold,8388608,11158,496,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,1,3,warm,8388608,17,17,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,1,3,cold,262144,212862,7961,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,1,3,warm,262144,128,128,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,3,cold,262144,206788,6658,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,1,3,warm,262144,123,123,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,1,3,cold,262144,109972,4450,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,1,3,warm,262144,61,61,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,1,3,cold,262144,11208,716,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,1,3,warm,262144,11,11,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,1,3,cold,8388608,16647,919,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,1,3,warm,8388608,52,52,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,3,cold,8388608,16750,948,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,3,warm,8388608,50,49,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,1,3,cold,8388608,11125,606,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,1,3,warm,8388608,27,28,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,1,3,cold,8388608,10995,489,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,1,3,warm,8388608,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,1,3,cold,262144,16641,848,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,1,3,warm,262144,50,50,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,3,cold,262144,16967,970,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,1,3,warm,262144,57,57,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,1,3,cold,262144,11026,531,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,1,3,warm,262144,25,26,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,1,3,cold,262144,11081,503,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,1,3,warm,262144,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,1,3,cold,8388608,11397,837,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,1,3,warm,8388608,53,52,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,3,cold,8388608,11542,1006,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,3,warm,8388608,68,69,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,1,3,cold,8388608,11251,695,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,1,3,warm,8388608,28,27,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,1,3,cold,8388608,11190,647,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,1,3,warm,8388608,9,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,1,3,cold,262144,11309,774,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,1,3,warm,262144,49,49,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,3,cold,262144,11320,762,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,1,3,warm,262144,46,47,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,1,3,cold,262144,11293,718,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,1,3,warm,262144,26,26,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,1,3,cold,262144,11430,748,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,1,3,warm,262144,8,9,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,1,3,cold,8388608,231094,9832,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,1,3,warm,8388608,123,123,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,3,cold,8388608,230961,9736,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,3,warm,8388608,117,116,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,1,3,cold,8388608,118067,4503,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,1,3,warm,8388608,59,60,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,1,3,cold,8388608,10896,379,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,1,3,warm,8388608,10,10,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,1,3,cold,262144,228242,7543,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,1,3,warm,262144,101,101,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,3,cold,262144,230459,9660,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,1,3,warm,262144,113,113,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,1,3,cold,262144,117000,4351,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,1,3,warm,262144,61,60,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,1,3,cold,262144,11017,455,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,1,3,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,B-dir,small,whole_path,20,3,cold,8388608,303737,2014,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,20,3,warm,8388608,72,72,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,3,cold,8388608,303540,1833,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,3,warm,8388608,66,65,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,20,3,cold,8388608,201507,812,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,20,3,warm,8388608,36,36,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,20,3,cold,8388608,202048,1184,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,20,3,warm,8388608,19,19,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-dir,small,whole_path,20,3,cold,262144,302630,1489,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_path,20,3,warm,262144,68,68,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,3,cold,262144,303461,1748,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,B-dir,small,whole_shuffled,20,3,warm,262144,64,64,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,B-dir,small,directory,20,3,cold,262144,202127,1249,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,B-dir,small,directory,20,3,warm,262144,36,36,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,B-dir,small,one_small,20,3,cold,262144,202409,1222,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,B-dir,small,one_small,20,3,warm,262144,18,18,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,B-prefix,small,whole_path,20,3,cold,8388608,3835440,17058,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,20,3,warm,8388608,151,151,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,3,cold,8388608,3833070,17584,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,3,warm,8388608,130,130,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,20,3,cold,8388608,2016641,8677,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,20,3,warm,8388608,70,69,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,20,3,cold,8388608,201868,1083,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,20,3,warm,8388608,17,17,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,B-prefix,small,whole_path,20,3,cold,262144,3837796,18737,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_path,20,3,warm,262144,150,149,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,3,cold,262144,3838114,19226,38,0,38,38,76,0,173619,344983,38,173619,38,3,173619,38,249856,167377
pager_raw,B-prefix,small,whole_shuffled,20,3,warm,262144,143,143,0,0,0,0,0,0,0,0,0,0,0,41,173619,38,249856,167377
pager_raw,B-prefix,small,directory,20,3,cold,262144,2018619,8726,20,0,20,20,40,0,81342,162684,20,81342,20,1,81342,20,122880,75100
pager_raw,B-prefix,small,directory,20,3,warm,262144,84,84,0,0,0,0,0,0,0,0,0,0,0,21,81342,20,122880,75100
pager_raw,B-prefix,small,one_small,20,3,cold,262144,201723,883,2,0,2,2,4,0,9302,18604,2,9302,2,0,9302,2,12288,3060
pager_raw,B-prefix,small,one_small,20,3,warm,262144,19,19,0,0,0,0,0,0,0,0,0,0,0,2,9302,2,12288,3060
pager_raw,H-dir,small,whole_path,20,3,cold,8388608,303383,1988,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,20,3,warm,8388608,83,82,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,3,cold,8388608,302251,1237,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,3,warm,8388608,60,60,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,20,3,cold,8388608,202203,1205,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,20,3,warm,8388608,34,34,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,20,3,cold,8388608,201797,921,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,20,3,warm,8388608,16,16,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,H-dir,small,whole_path,20,3,cold,262144,303232,1748,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_path,20,3,warm,262144,88,88,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,3,cold,262144,303637,1756,3,0,3,3,6,0,172464,193935,3,172464,3,38,172464,3,180224,167377
pager_raw,H-dir,small,whole_shuffled,20,3,warm,262144,62,62,0,0,0,0,0,0,0,0,0,0,0,41,172464,3,180224,167377
pager_raw,H-dir,small,directory,20,3,cold,262144,202297,1229,2,0,2,2,4,0,80187,93466,2,80187,2,19,80187,2,86016,75100
pager_raw,H-dir,small,directory,20,3,warm,262144,33,33,0,0,0,0,0,0,0,0,0,0,0,21,80187,2,86016,75100
pager_raw,H-dir,small,one_small,20,3,cold,262144,201896,1159,2,0,2,2,4,0,80187,93466,2,80187,2,0,8147,2,86016,3060
pager_raw,H-dir,small,one_small,20,3,warm,262144,16,17,0,0,0,0,0,0,0,0,0,0,0,2,8147,2,86016,3060
pager_raw,P,small,whole_path,20,3,cold,8388608,202747,1433,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,20,3,warm,8388608,89,89,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,3,cold,8388608,202379,1281,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,3,warm,8388608,62,62,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,20,3,cold,8388608,202215,1334,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,20,3,warm,8388608,36,37,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,20,3,cold,8388608,202438,1340,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,20,3,warm,8388608,16,15,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,P,small,whole_path,20,3,cold,262144,202652,1296,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_path,20,3,warm,262144,56,56,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,3,cold,262144,202412,1333,2,0,2,2,4,0,172431,185677,2,172431,2,39,172431,2,176128,167377
pager_raw,P,small,whole_shuffled,20,3,warm,262144,60,60,0,0,0,0,0,0,0,0,0,0,0,41,172431,2,176128,167377
pager_raw,P,small,directory,20,3,cold,262144,202286,1256,2,0,2,2,4,0,172431,185677,2,172431,2,19,80154,2,176128,75100
pager_raw,P,small,directory,20,3,warm,262144,74,74,0,0,0,0,0,0,0,0,0,0,0,21,80154,2,176128,75100
pager_raw,P,small,one_small,20,3,cold,262144,201654,895,2,0,2,2,4,0,172431,185677,2,172431,2,0,8114,2,176128,3060
pager_raw,P,small,one_small,20,3,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,8114,2,176128,3060
pager_raw,A,small,whole_path,20,3,cold,8388608,4139312,18261,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,20,3,warm,8388608,116,116,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,3,cold,8388608,4139925,19052,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,3,warm,8388608,170,170,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,20,3,cold,8388608,2121256,10075,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,20,3,warm,8388608,83,84,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,20,3,cold,8388608,201835,964,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,20,3,warm,8388608,18,18,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,A,small,whole_path,20,3,cold,262144,4142124,22276,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_path,20,3,warm,262144,177,176,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,3,cold,262144,4140470,21372,41,0,41,41,82,0,173718,347436,41,173718,41,0,173718,41,258048,167377
pager_raw,A,small,whole_shuffled,20,3,warm,262144,205,205,0,0,0,0,0,0,0,0,0,0,0,41,173718,41,258048,167377
pager_raw,A,small,directory,20,3,cold,262144,2121814,11943,21,0,21,21,42,0,81441,162882,21,81441,21,0,81441,21,122880,75100
pager_raw,A,small,directory,20,3,warm,262144,96,96,0,0,0,0,0,0,0,0,0,0,0,21,81441,21,122880,75100
pager_raw,A,small,one_small,20,3,cold,262144,201478,635,2,0,2,2,4,0,9401,18802,2,9401,2,0,9401,2,12288,3060
pager_raw,A,small,one_small,20,3,warm,262144,26,27,0,0,0,0,0,0,0,0,0,0,0,2,9401,2,12288,3060
pager_raw,P,mixed,whole_path,0,1,cold,8388608,19285,19380,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,0,1,warm,8388608,4036,4034,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,1,cold,8388608,15814,15898,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,1,warm,8388608,3663,3661,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,0,1,cold,8388608,333,370,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,0,1,warm,8388608,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,1,cold,8388608,278,317,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,1,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,0,1,cold,8388608,16026,16084,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,0,1,warm,8388608,3779,3776,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,0,1,cold,262144,21403,21313,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,0,1,warm,262144,3894,3883,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,1,cold,262144,18542,18890,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,1,warm,262144,3724,3713,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,0,1,cold,262144,271,309,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,0,1,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,1,cold,262144,312,700,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,1,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,0,1,cold,262144,21056,21128,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,0,1,warm,262144,3795,3753,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,0,1,cold,8388608,18963,18733,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,0,1,warm,8388608,3792,3790,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,1,cold,8388608,15675,15793,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,1,warm,8388608,3764,3762,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,0,1,cold,8388608,254,294,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,0,1,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,1,cold,8388608,273,314,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,1,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,0,1,cold,8388608,19711,20086,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,0,1,warm,8388608,3891,3888,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,0,1,cold,262144,18797,18919,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,0,1,warm,262144,3801,3799,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,1,cold,262144,18679,18756,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,1,warm,262144,3768,3766,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,0,1,cold,262144,200,583,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,0,1,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,1,cold,262144,178,215,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,1,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,0,1,cold,262144,18699,18732,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,0,1,warm,262144,3932,3908,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,0,1,cold,8388608,18636,18714,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,0,1,warm,8388608,4290,4287,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,1,cold,8388608,20381,20413,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,1,warm,8388608,4260,4258,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,0,1,cold,8388608,291,330,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,0,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,1,cold,8388608,271,299,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,1,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,0,1,cold,8388608,17972,17814,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,0,1,warm,8388608,4266,4263,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,0,1,cold,262144,18934,18833,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,0,1,warm,262144,3606,3604,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,1,cold,262144,20504,20648,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,1,warm,262144,4519,4516,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,0,1,cold,262144,257,296,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,0,1,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,1,cold,262144,312,353,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,1,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,0,1,cold,262144,22496,22409,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,0,1,warm,262144,4230,4228,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,0,1,cold,8388608,17561,17480,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,0,1,warm,8388608,3977,3975,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,1,cold,8388608,16898,16870,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,1,warm,8388608,3746,3742,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,0,1,cold,8388608,303,342,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,0,1,warm,8388608,7,7,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,1,cold,8388608,221,572,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,1,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,0,1,cold,8388608,17286,17259,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,0,1,warm,8388608,4024,4019,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,0,1,cold,262144,20855,20881,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,0,1,warm,262144,4469,4467,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,1,cold,262144,19232,19247,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,1,warm,262144,3738,3736,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,0,1,cold,262144,270,312,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,0,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,1,cold,262144,306,347,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,0,1,cold,262144,19531,19605,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,0,1,warm,262144,3975,3966,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,0,1,cold,8388608,18533,18627,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,0,1,warm,8388608,4436,4433,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,1,cold,8388608,17515,17241,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,1,warm,8388608,4186,4184,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,0,1,cold,8388608,287,319,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,0,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,1,cold,8388608,292,327,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,0,1,cold,8388608,15841,15875,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,0,1,warm,8388608,3744,3741,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,0,1,cold,262144,18701,18468,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,0,1,warm,262144,3558,3555,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,1,cold,262144,18860,18992,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,1,warm,262144,3766,3764,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,0,1,cold,262144,301,336,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,0,1,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,1,cold,262144,282,322,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,0,1,cold,262144,19750,19792,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,0,1,warm,262144,3823,3780,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,1,1,cold,8388608,38598,17254,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,1,1,warm,8388608,4027,4024,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,1,cold,8388608,38363,16847,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,1,warm,8388608,3798,3796,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,1,1,cold,8388608,10966,405,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,1,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,1,cold,8388608,11230,610,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,1,1,cold,8388608,32663,16607,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,1,1,warm,8388608,3731,3729,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,1,1,cold,262144,84586,20851,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,1,1,warm,262144,4295,4292,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,1,cold,262144,84479,20668,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,1,warm,262144,3911,3909,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,1,1,cold,262144,11214,517,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,1,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,1,cold,262144,11017,466,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,1,1,cold,262144,78562,20049,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,1,1,warm,262144,3715,3713,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,1,1,cold,8388608,53674,20359,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,1,1,warm,8388608,4237,4234,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,1,cold,8388608,51243,17961,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,1,warm,8388608,4011,4009,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,1,1,cold,8388608,10869,326,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,1,1,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,1,cold,8388608,11144,477,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,1,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,1,1,cold,8388608,29619,17891,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,1,1,warm,8388608,3906,3904,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,1,1,cold,262144,95472,19960,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,1,1,warm,262144,3671,3669,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,1,cold,262144,96130,20681,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,1,warm,262144,4239,4237,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,1,1,cold,262144,10952,405,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,1,1,warm,262144,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,1,cold,262144,10929,754,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,1,1,cold,262144,77765,23772,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,1,1,warm,262144,4287,4284,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,1,1,cold,8388608,57079,19001,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,1,1,warm,8388608,3711,3709,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,1,cold,8388608,54648,17311,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,1,warm,8388608,4020,4018,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,1,1,cold,8388608,10946,422,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,1,1,warm,8388608,6,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,1,cold,8388608,10947,402,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,1,1,cold,8388608,32610,16539,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,1,1,warm,8388608,3675,3671,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,1,1,cold,262144,100812,20719,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,1,1,warm,262144,3632,3629,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,1,cold,262144,100501,20371,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,1,warm,262144,3507,3505,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,1,1,cold,262144,11118,453,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,1,1,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,1,cold,262144,11087,463,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,1,1,cold,262144,77767,19383,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,1,1,warm,262144,3657,3655,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,1,1,cold,8388608,54514,16751,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,1,1,warm,8388608,3601,3600,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,1,cold,8388608,54558,16983,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,1,warm,8388608,3802,3800,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,1,1,cold,8388608,10944,392,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,1,1,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,1,cold,8388608,10873,323,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,1,1,cold,8388608,33601,17568,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,1,1,warm,8388608,4092,4088,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,1,1,cold,262144,101883,21862,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,1,1,warm,262144,4043,4042,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,1,cold,262144,100627,20791,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,1,warm,262144,3712,3709,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,1,1,cold,262144,10948,403,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,1,1,warm,262144,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,1,cold,262144,10914,393,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,1,1,cold,262144,78358,19758,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,1,1,warm,262144,3488,3485,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,1,1,cold,8388608,50478,17309,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,1,1,warm,8388608,3588,3586,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,1,cold,8388608,49930,16952,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,1,warm,8388608,4010,4008,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,1,1,cold,8388608,10929,385,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,1,1,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,1,cold,8388608,11036,474,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,1,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,1,1,cold,8388608,27463,15767,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,1,1,warm,8388608,3698,3695,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,1,1,cold,262144,95993,20223,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,1,1,warm,262144,3652,3649,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,1,cold,262144,95019,19658,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,1,warm,262144,4119,4118,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,1,1,cold,262144,10932,370,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,1,1,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,1,cold,262144,11110,401,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,1,warm,262144,11,11,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,1,1,cold,262144,73407,19299,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,1,1,warm,262144,3723,3721,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,20,1,cold,8388608,419731,17976,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,20,1,warm,8388608,4511,4508,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,1,cold,8388608,422742,20722,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,1,warm,8388608,4495,4492,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,20,1,cold,8388608,202229,1057,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,20,1,warm,8388608,14,13,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,1,cold,8388608,202185,874,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,1,warm,8388608,13,12,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,20,1,cold,8388608,320637,19038,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,20,1,warm,8388608,4628,4624,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,20,1,cold,262144,1231531,26217,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,20,1,warm,262144,4618,4616,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,1,cold,262144,1230844,25660,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,1,warm,262144,4442,4439,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,20,1,cold,262144,201914,921,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,20,1,warm,262144,13,14,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,1,cold,262144,202128,1296,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,1,warm,262144,12,12,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,20,1,cold,262144,1131152,26919,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,20,1,warm,262144,5460,5437,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,20,1,cold,8388608,669924,47533,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,20,1,warm,8388608,7053,7049,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,1,cold,8388608,652905,28920,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,1,warm,8388608,5879,5862,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,20,1,cold,8388608,201395,816,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,20,1,warm,8388608,23,23,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,1,cold,8388608,201702,842,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,1,warm,8388608,16,16,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,20,1,cold,8388608,248187,27447,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,20,1,warm,8388608,4775,4772,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,20,1,cold,262144,1452097,26455,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,20,1,warm,262144,5464,5462,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,1,cold,262144,1452643,26719,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,1,warm,262144,5387,5385,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,20,1,cold,262144,201569,861,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,20,1,warm,262144,17,17,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,1,cold,262144,201793,898,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,1,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,20,1,cold,262144,1056227,32398,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,20,1,warm,262144,4712,4709,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,20,1,cold,8388608,725462,21680,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,20,1,warm,8388608,5408,5405,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,1,cold,8388608,726042,22562,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,1,warm,8388608,4798,4796,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,20,1,cold,8388608,201739,959,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,20,1,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,1,cold,8388608,202012,967,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,1,warm,8388608,15,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,20,1,cold,8388608,321949,20408,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,20,1,warm,8388608,4765,4763,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,20,1,cold,262144,1533339,26526,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,20,1,warm,262144,5050,5021,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,1,cold,262144,1535557,29017,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,1,warm,262144,5277,5274,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,20,1,cold,262144,201874,930,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,20,1,warm,262144,15,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,1,cold,262144,201933,941,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,1,warm,262144,14,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,20,1,cold,262144,1130844,26469,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,20,1,warm,262144,5254,5252,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,20,1,cold,8388608,724421,20938,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,20,1,warm,8388608,5478,5475,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,1,cold,8388608,725154,21493,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,1,warm,8388608,4564,4561,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,20,1,cold,8388608,201725,825,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,20,1,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,1,cold,8388608,201643,899,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,1,warm,8388608,12,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,20,1,cold,8388608,321373,19924,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,20,1,warm,8388608,4693,4691,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,20,1,cold,262144,1532473,26587,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,20,1,warm,262144,5943,5941,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,1,cold,262144,1534285,28021,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,1,warm,262144,5582,5579,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,20,1,cold,262144,201859,836,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,20,1,warm,262144,16,16,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,1,cold,262144,201891,944,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,1,warm,262144,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,20,1,cold,262144,1130729,26276,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,20,1,warm,262144,5344,5342,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,20,1,cold,8388608,643946,20938,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,20,1,warm,8388608,4332,4322,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,1,cold,8388608,644275,21247,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,1,warm,8388608,4222,4220,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,20,1,cold,8388608,201883,996,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,20,1,warm,8388608,13,14,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,1,cold,8388608,201727,917,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,1,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,20,1,cold,8388608,241199,20180,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,20,1,warm,8388608,4719,4716,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,20,1,cold,262144,1453928,27715,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,20,1,warm,262144,4936,4934,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,1,cold,262144,1453633,27672,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,1,warm,262144,4935,4932,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,20,1,cold,262144,201765,916,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,20,1,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,1,cold,262144,201619,793,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,1,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,20,1,cold,262144,1049578,25788,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,20,1,warm,262144,4964,4961,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,0,2,cold,262144,19838,19969,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,0,2,warm,262144,4109,4106,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,2,cold,262144,19072,19187,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,2,warm,262144,3758,3740,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,0,2,cold,262144,260,296,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,0,2,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,2,cold,262144,277,312,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,2,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,0,2,cold,262144,26065,26014,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,0,2,warm,262144,3613,3610,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,0,2,cold,8388608,16656,16778,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,0,2,warm,8388608,3877,3875,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,2,cold,8388608,22333,22428,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,2,warm,8388608,3743,3741,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,0,2,cold,8388608,296,336,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,0,2,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,2,cold,8388608,275,315,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,2,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,0,2,cold,8388608,19067,18674,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,0,2,warm,8388608,3695,3692,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,0,2,cold,262144,18844,19006,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,0,2,warm,262144,3645,3643,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,2,cold,262144,18579,18715,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,2,warm,262144,3712,3710,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,0,2,cold,262144,262,295,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,0,2,warm,262144,24,20,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,2,cold,262144,254,290,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,2,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,0,2,cold,262144,18327,18381,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,0,2,warm,262144,3683,3680,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,0,2,cold,8388608,17054,17009,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,0,2,warm,8388608,3865,3863,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,2,cold,8388608,15766,15885,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,2,warm,8388608,3653,3651,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,0,2,cold,8388608,282,318,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,0,2,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,2,cold,8388608,274,313,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,2,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,0,2,cold,8388608,15547,15497,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,0,2,warm,8388608,3613,3610,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,0,2,cold,262144,19031,18916,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,0,2,warm,262144,3641,3639,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,2,cold,262144,19428,19560,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,2,warm,262144,3867,3866,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,0,2,cold,262144,289,319,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,0,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,2,cold,262144,262,296,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,2,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,0,2,cold,262144,19267,19287,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,0,2,warm,262144,3846,3842,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,0,2,cold,8388608,16179,16329,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,0,2,warm,8388608,3719,3718,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,2,cold,8388608,16513,16648,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,2,warm,8388608,3942,3934,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,0,2,cold,8388608,295,322,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,0,2,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,2,cold,8388608,271,301,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,2,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,0,2,cold,8388608,16552,16606,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,0,2,warm,8388608,3812,3770,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,0,2,cold,262144,19352,19419,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,0,2,warm,262144,3754,3752,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,2,cold,262144,19162,19294,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,2,warm,262144,3714,3710,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,0,2,cold,262144,300,340,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,0,2,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,2,cold,262144,264,304,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,2,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,0,2,cold,262144,19070,19101,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,0,2,warm,262144,3862,3859,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,0,2,cold,8388608,16764,16888,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,0,2,warm,8388608,3748,3745,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,2,cold,8388608,16076,16201,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,2,warm,8388608,3737,3725,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,0,2,cold,8388608,279,296,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,0,2,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,2,cold,8388608,251,284,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,2,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,0,2,cold,8388608,16163,16205,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,0,2,warm,8388608,3875,3843,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,0,2,cold,262144,18892,18965,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,0,2,warm,262144,3772,3770,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,2,cold,262144,18512,18575,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,2,warm,262144,3717,3715,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,0,2,cold,262144,275,310,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,0,2,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,2,cold,262144,325,334,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,2,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,0,2,cold,262144,19114,19073,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,0,2,warm,262144,3684,3682,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,0,2,cold,8388608,15410,15481,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,0,2,warm,8388608,3613,3606,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,2,cold,8388608,15277,15337,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,2,warm,8388608,3602,3600,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,0,2,cold,8388608,296,336,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,0,2,warm,8388608,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,2,cold,8388608,299,333,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,2,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,0,2,cold,8388608,15903,15969,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,0,2,warm,8388608,3700,3682,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,1,2,cold,262144,95890,20185,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,1,2,warm,262144,3589,3587,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,2,cold,262144,96152,20636,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,2,warm,262144,3591,3590,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,1,2,cold,262144,10846,619,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,1,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,2,cold,262144,10883,362,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,1,2,cold,262144,73550,19449,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,1,2,warm,262144,3737,3734,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,1,2,cold,8388608,49703,16649,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,1,2,warm,8388608,3463,3461,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,2,cold,8388608,49742,16475,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,2,warm,8388608,3739,3737,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,1,2,cold,8388608,10860,360,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,1,2,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,2,cold,8388608,10941,379,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,2,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,1,2,cold,8388608,28288,16431,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,1,2,warm,8388608,3873,3871,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,1,2,cold,262144,100412,20493,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,1,2,warm,262144,3788,3785,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,2,cold,262144,100631,20769,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,2,warm,262144,3654,3652,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,1,2,cold,262144,10909,367,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,1,2,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,2,cold,262144,11033,473,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,1,2,cold,262144,79130,20248,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,1,2,warm,262144,3624,3621,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,1,2,cold,8388608,54940,16975,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,1,2,warm,8388608,3538,3536,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,2,cold,8388608,53411,16061,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,2,warm,8388608,3461,3458,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,1,2,cold,8388608,10886,367,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,1,2,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,2,cold,8388608,10963,383,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,2,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,1,2,cold,8388608,31169,15075,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,1,2,warm,8388608,3575,3573,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,1,2,cold,262144,101248,21305,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,1,2,warm,262144,3796,3793,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,2,cold,262144,100156,20302,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,2,warm,262144,3913,3911,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,1,2,cold,262144,10992,449,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,1,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,2,cold,262144,10885,366,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,2,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,1,2,cold,262144,78311,19679,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,1,2,warm,262144,3739,3736,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,1,2,cold,8388608,54526,17063,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,1,2,warm,8388608,3693,3690,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,2,cold,8388608,56442,19314,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,2,warm,8388608,3644,3641,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,1,2,cold,8388608,10880,367,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,1,2,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,2,cold,8388608,11043,471,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,2,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,1,2,cold,8388608,31769,15572,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,1,2,warm,8388608,3642,3639,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,1,2,cold,262144,95368,19753,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,1,2,warm,262144,3530,3527,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,2,cold,262144,97453,21871,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,2,warm,262144,3762,3760,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,1,2,cold,262144,10995,442,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,1,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,2,cold,262144,10916,375,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,2,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,1,2,cold,262144,74006,19668,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,1,2,warm,262144,3725,3722,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,1,2,cold,8388608,50267,17425,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,1,2,warm,8388608,3635,3632,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,2,cold,8388608,49091,16153,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,2,warm,8388608,3828,3826,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,1,2,cold,8388608,10904,373,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,1,2,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,2,cold,8388608,10959,372,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,2,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,1,2,cold,8388608,27806,16073,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,1,2,warm,8388608,3732,3728,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,1,2,cold,262144,84996,20930,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,1,2,warm,262144,3664,3661,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,2,cold,262144,83230,19753,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,2,warm,262144,3689,3686,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,1,2,cold,262144,10956,385,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,1,2,warm,262144,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,2,cold,262144,10931,378,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,2,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,1,2,cold,262144,77441,19101,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,1,2,warm,262144,3599,3597,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,1,2,cold,8388608,37216,15859,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,1,2,warm,8388608,3492,3488,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,2,cold,8388608,36680,15351,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,2,warm,8388608,3579,3577,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,1,2,cold,8388608,10946,405,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,1,2,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,2,cold,8388608,10992,414,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,2,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,1,2,cold,8388608,31723,15592,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,1,2,warm,8388608,3748,3745,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,20,2,cold,262144,1452553,26522,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,20,2,warm,262144,5889,5886,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,2,cold,262144,1450976,25943,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,2,warm,262144,5101,5099,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,20,2,cold,262144,201887,932,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,20,2,warm,262144,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,2,cold,262144,201728,742,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,2,warm,262144,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,20,2,cold,262144,1049653,25692,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,20,2,warm,262144,4534,4530,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,20,2,cold,8388608,642863,19928,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,20,2,warm,8388608,4239,4236,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,2,cold,8388608,645187,22263,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,2,warm,8388608,4824,4815,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,20,2,cold,8388608,202109,940,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,20,2,warm,8388608,16,16,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,2,cold,8388608,201880,863,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,2,warm,8388608,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,20,2,cold,8388608,242064,20802,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,20,2,warm,8388608,4641,4639,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,20,2,cold,262144,1534506,27356,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,20,2,warm,262144,5741,5738,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,2,cold,262144,1533795,27684,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,2,warm,262144,5386,5384,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,20,2,cold,262144,201904,931,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,20,2,warm,262144,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,2,cold,262144,201798,882,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,2,warm,262144,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,20,2,cold,262144,1132933,29169,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,20,2,warm,262144,5567,5565,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,20,2,cold,8388608,725799,22054,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,20,2,warm,8388608,5956,5953,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,2,cold,8388608,724579,21650,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,2,warm,8388608,4931,4930,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,20,2,cold,8388608,201738,860,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,20,2,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,2,cold,8388608,201624,869,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,2,warm,8388608,12,12,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,20,2,cold,8388608,321653,20203,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,20,2,warm,8388608,4474,4471,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,20,2,cold,262144,1533764,27039,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,20,2,warm,262144,5753,5751,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,2,cold,262144,1532647,26700,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,2,warm,262144,4618,4615,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,20,2,cold,262144,201962,926,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,20,2,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,2,cold,262144,201830,854,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,2,warm,262144,12,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,20,2,cold,262144,1130301,25862,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,20,2,warm,262144,4923,4814,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,20,2,cold,8388608,723814,19959,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,20,2,warm,8388608,5209,5208,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,2,cold,8388608,726856,23380,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,2,warm,8388608,5096,5093,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,20,2,cold,8388608,201917,939,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,20,2,warm,8388608,15,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,2,cold,8388608,201837,877,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,2,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,20,2,cold,8388608,321399,20174,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,20,2,warm,8388608,3955,3951,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,20,2,cold,262144,1454413,27926,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,20,2,warm,262144,5958,5945,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,2,cold,262144,1453701,27868,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,2,warm,262144,4822,4819,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,20,2,cold,262144,201943,859,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,20,2,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,2,cold,262144,202044,921,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,2,warm,262144,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,20,2,cold,262144,1050512,26400,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,20,2,warm,262144,4548,4545,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,20,2,cold,8388608,643206,20574,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,20,2,warm,8388608,4127,4124,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,2,cold,8388608,644379,21745,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,2,warm,8388608,4406,4405,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,20,2,cold,8388608,201688,902,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,20,2,warm,8388608,12,12,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,2,cold,8388608,201668,899,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,2,warm,8388608,12,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,20,2,cold,8388608,240368,19393,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,20,2,warm,8388608,4259,4256,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,20,2,cold,262144,1230749,26157,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,20,2,warm,262144,5259,5256,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,2,cold,262144,1231151,26486,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,2,warm,262144,4857,4855,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,20,2,cold,262144,201920,912,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,20,2,warm,262144,13,12,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,2,cold,262144,201873,841,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,2,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,20,2,cold,262144,1130148,26049,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,20,2,warm,262144,4885,4882,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,20,2,cold,8388608,421442,19715,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,20,2,warm,8388608,4165,4162,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,2,cold,8388608,420876,18944,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,2,warm,8388608,3789,3786,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,20,2,cold,8388608,202232,919,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,20,2,warm,8388608,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,2,cold,8388608,201780,892,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,2,warm,8388608,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,20,2,cold,8388608,321418,20038,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,20,2,warm,8388608,3907,3905,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,0,3,cold,8388608,17465,17613,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,0,3,warm,8388608,3863,3860,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,3,cold,8388608,16158,16186,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,3,warm,8388608,3803,3801,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,0,3,cold,8388608,265,301,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,0,3,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,3,cold,8388608,276,317,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,3,warm,8388608,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,0,3,cold,8388608,15776,15844,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,0,3,warm,8388608,3746,3744,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,0,3,cold,262144,19611,19611,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,0,3,warm,262144,3781,3779,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,3,cold,262144,19005,19156,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,0,3,warm,262144,3733,3718,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,0,3,cold,262144,270,308,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,3,cold,262144,256,292,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,0,3,cold,262144,18705,18758,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,0,3,warm,262144,3850,3848,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,0,3,cold,8388608,16781,16913,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,0,3,warm,8388608,3786,3784,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,3,cold,8388608,16213,16351,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,3,warm,8388608,3772,3770,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,0,3,cold,8388608,270,300,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,0,3,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,3,cold,8388608,259,299,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,3,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,0,3,cold,8388608,16657,16689,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,0,3,warm,8388608,3735,3732,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,0,3,cold,262144,18637,18786,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,0,3,warm,262144,3715,3712,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,3,cold,262144,18599,18746,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,0,3,warm,262144,3613,3610,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,0,3,cold,262144,264,298,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,0,3,warm,262144,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,3,cold,262144,274,313,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,0,3,warm,262144,9,9,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,0,3,cold,262144,18758,18702,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,0,3,warm,262144,3641,3638,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,0,3,cold,8388608,17525,17489,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,0,3,warm,8388608,3753,3752,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,3,cold,8388608,16021,16136,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,3,warm,8388608,3782,3767,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,0,3,cold,8388608,290,328,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,0,3,warm,8388608,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,3,cold,8388608,284,319,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,3,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,0,3,cold,8388608,16722,16747,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,0,3,warm,8388608,3637,3635,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,0,3,cold,262144,18835,18957,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,0,3,warm,262144,3819,3817,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,3,cold,262144,18807,18911,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,0,3,warm,262144,3697,3694,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,0,3,cold,262144,201,238,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,0,3,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,3,cold,262144,263,303,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,0,3,cold,262144,18915,18914,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,0,3,warm,262144,3897,3894,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,0,3,cold,8388608,15879,15967,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,0,3,warm,8388608,3827,3824,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,3,cold,8388608,16232,15991,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,3,warm,8388608,3704,3702,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,0,3,cold,8388608,279,313,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,0,3,warm,8388608,4,5,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,3,cold,8388608,278,312,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,3,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,0,3,cold,8388608,16508,16388,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,0,3,warm,8388608,3693,3690,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,0,3,cold,262144,18445,18430,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,0,3,warm,262144,3594,3592,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,3,cold,262144,18402,18489,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,0,3,warm,262144,3767,3765,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,0,3,cold,262144,277,313,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,3,cold,262144,300,340,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,0,3,cold,262144,18807,18845,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,0,3,warm,262144,3588,3585,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,0,3,cold,8388608,15794,15915,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,0,3,warm,8388608,3306,3305,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,3,cold,8388608,15096,15199,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,3,warm,8388608,3437,3435,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,0,3,cold,8388608,274,306,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,0,3,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,3,cold,8388608,254,287,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,3,warm,8388608,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,0,3,cold,8388608,14962,14951,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,0,3,warm,8388608,3448,3445,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,0,3,cold,262144,17802,17884,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,0,3,warm,262144,3501,3499,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,3,cold,262144,18061,18163,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,0,3,warm,262144,3507,3506,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,0,3,cold,262144,274,313,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,0,3,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,3,cold,262144,250,283,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,0,3,warm,262144,4,4,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,0,3,cold,262144,17159,17071,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,0,3,warm,262144,3365,3362,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,1,3,cold,8388608,53755,16193,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,1,3,warm,8388608,3508,3505,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,3,cold,8388608,54063,16521,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,3,warm,8388608,3689,3687,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,1,3,cold,8388608,11057,527,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,1,3,warm,8388608,11,11,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,3,cold,8388608,10895,377,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,3,warm,8388608,6,7,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,1,3,cold,8388608,32315,16370,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,1,3,warm,8388608,3739,3736,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,1,3,cold,262144,100072,20057,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,1,3,warm,262144,3794,3792,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,3,cold,262144,99475,19879,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,1,3,warm,262144,3984,3983,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,1,3,cold,262144,11066,387,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,1,3,warm,262144,12,11,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,3,cold,262144,11094,399,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,1,3,warm,262144,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,1,3,cold,262144,77949,19692,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,1,3,warm,262144,3719,3717,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,1,3,cold,8388608,55584,18012,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,1,3,warm,8388608,3886,3885,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,3,cold,8388608,54295,16860,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,3,warm,8388608,3667,3665,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,1,3,cold,8388608,11116,520,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,1,3,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,3,cold,8388608,10921,387,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,3,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,1,3,cold,8388608,33110,16915,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,1,3,warm,8388608,3685,3682,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,1,3,cold,262144,100057,19953,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,1,3,warm,262144,3639,3638,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,3,cold,262144,100458,20479,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,1,3,warm,262144,3856,3855,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,1,3,cold,262144,10865,362,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,1,3,warm,262144,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,3,cold,262144,10881,368,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,1,3,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,1,3,cold,262144,78616,20250,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,1,3,warm,262144,3854,3851,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,1,3,cold,8388608,50571,17460,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,1,3,warm,8388608,3781,3780,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,3,cold,8388608,49882,16762,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,3,warm,8388608,3886,3884,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,1,3,cold,8388608,10927,400,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,1,3,warm,8388608,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,3,cold,8388608,11108,510,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,3,warm,8388608,11,12,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,1,3,cold,8388608,27174,15371,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,1,3,warm,8388608,3499,3496,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,1,3,cold,262144,96009,20337,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,1,3,warm,262144,3646,3644,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,3,cold,262144,95582,20092,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,1,3,warm,262144,3572,3570,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,1,3,cold,262144,10933,384,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,1,3,warm,262144,11,11,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,3,cold,262144,10995,453,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,1,3,warm,262144,5,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,1,3,cold,262144,73061,18848,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,1,3,warm,262144,3529,3527,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,1,3,cold,8388608,38251,16873,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,1,3,warm,8388608,3876,3874,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,3,cold,8388608,37550,16290,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,3,warm,8388608,3743,3741,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,1,3,cold,8388608,11040,439,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,1,3,warm,8388608,12,12,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,3,cold,8388608,10972,405,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,3,warm,8388608,6,6,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,1,3,cold,8388608,32787,16717,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,1,3,warm,8388608,3727,3724,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,1,3,cold,262144,83213,19427,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,1,3,warm,262144,3855,3833,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,3,cold,262144,83417,19693,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,1,3,warm,262144,3730,3728,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,1,3,cold,262144,10894,387,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,1,3,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,3,cold,262144,11075,405,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,1,3,warm,262144,12,13,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,1,3,cold,262144,78185,19648,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,1,3,warm,262144,3631,3628,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,1,3,cold,8388608,50501,17312,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,1,3,warm,8388608,3711,3709,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,3,cold,8388608,49044,15910,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,3,warm,8388608,3573,3570,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,1,3,cold,8388608,10932,392,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,1,3,warm,8388608,6,5,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,3,cold,8388608,10927,378,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,3,warm,8388608,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,1,3,cold,8388608,26937,15152,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,1,3,warm,8388608,3462,3459,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,1,3,cold,262144,96026,20101,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,1,3,warm,262144,3545,3543,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,3,cold,262144,95300,19958,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,1,3,warm,262144,3822,3819,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,1,3,cold,262144,11028,397,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,1,3,warm,262144,12,12,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,3,cold,262144,10935,389,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,1,3,warm,262144,5,6,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,1,3,cold,262144,74487,20394,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,1,3,warm,262144,3593,3591,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,B-dir,mixed,whole_path,20,3,cold,8388608,723345,20162,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,20,3,warm,8388608,5194,5192,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,3,cold,8388608,724887,21413,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,3,warm,8388608,3999,3989,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,20,3,cold,8388608,202014,924,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,20,3,warm,8388608,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,3,cold,8388608,201869,879,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,3,warm,8388608,14,13,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,20,3,cold,8388608,321380,19817,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,20,3,warm,8388608,3965,3963,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,whole_path,20,3,cold,262144,1533947,27750,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_path,20,3,warm,262144,5545,5542,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,3,cold,262144,1533798,27605,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,whole_shuffled,20,3,warm,262144,5025,5023,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-dir,mixed,directory,20,3,cold,262144,201785,845,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,directory,20,3,warm,262144,13,14,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,3,cold,262144,201722,845,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-dir,mixed,one_small,20,3,warm,262144,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-dir,mixed,one_large,20,3,cold,262144,1130350,26183,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-dir,mixed,one_large,20,3,warm,262144,5207,5204,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,20,3,cold,8388608,723689,19845,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,20,3,warm,8388608,5699,5696,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,3,cold,8388608,723966,20445,7,0,7,7,14,0,10919365,10950337,7,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,3,warm,8388608,4443,4441,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,20,3,cold,8388608,201875,932,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,20,3,warm,8388608,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,3,cold,8388608,201821,891,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,3,warm,8388608,13,12,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,20,3,cold,8388608,321391,19866,3,0,3,3,6,0,10906210,10924027,3,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,20,3,warm,8388608,4036,4032,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,whole_path,20,3,cold,262144,1533483,26804,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_path,20,3,warm,262144,5999,5997,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,3,cold,262144,1533858,27230,7,0,7,7,54,0,10919365,10950337,47,10919365,7,0,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,whole_shuffled,20,3,warm,262144,4531,4529,0,0,0,0,0,0,0,0,0,0,0,7,10919365,7,10932224,10917932
pager_raw,B-prefix,mixed,directory,20,3,cold,262144,201782,851,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,directory,20,3,warm,262144,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,3,cold,262144,201750,908,2,0,2,2,4,0,5254,10508,2,5254,2,0,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_small,20,3,warm,262144,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5254,2,8192,3821
pager_raw,B-prefix,mixed,one_large,20,3,cold,262144,1131521,26624,3,0,3,3,46,0,10906210,10924027,43,10906210,3,0,10906210,3,10911744,10904777
pager_raw,B-prefix,mixed,one_large,20,3,warm,262144,5031,5027,0,0,0,0,0,0,0,0,0,0,0,3,10906210,3,10911744,10904777
pager_raw,H-dir,mixed,whole_path,20,3,cold,8388608,642581,19677,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,20,3,warm,8388608,5448,5446,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,3,cold,8388608,643243,20541,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,3,warm,8388608,3887,3885,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,20,3,cold,8388608,201969,949,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,20,3,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,3,cold,8388608,202140,966,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,3,warm,8388608,18,19,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,20,3,cold,8388608,241262,20369,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,20,3,warm,8388608,4351,4347,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,whole_path,20,3,cold,262144,1454777,28279,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_path,20,3,warm,262144,5948,5945,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,3,cold,262144,1455795,29377,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,whole_shuffled,20,3,warm,262144,5960,5958,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,H-dir,mixed,directory,20,3,cold,262144,202345,1190,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,directory,20,3,warm,262144,45,45,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,3,cold,262144,202085,1154,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,H-dir,mixed,one_small,20,3,warm,262144,21,20,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,H-dir,mixed,one_large,20,3,cold,262144,1051081,27050,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,H-dir,mixed,one_large,20,3,warm,262144,5326,5321,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,mixed,whole_path,20,3,cold,8388608,423751,22065,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,20,3,warm,8388608,5829,5825,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,3,cold,8388608,423875,22184,4,0,4,4,8,0,10919266,10945176,4,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,3,warm,8388608,5376,5374,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,20,3,cold,8388608,202068,992,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,20,3,warm,8388608,18,18,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,3,cold,8388608,201861,945,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,3,warm,8388608,23,22,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,20,3,cold,8388608,322518,21153,3,0,3,3,6,0,10906111,10923829,3,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,20,3,warm,8388608,4812,4808,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,P,mixed,whole_path,20,3,cold,262144,1231960,26539,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_path,20,3,warm,262144,5153,5152,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,3,cold,262144,1230708,25900,4,0,4,4,48,0,10919266,10945176,44,10919266,4,3,10919266,4,10928128,10917932
pager_raw,P,mixed,whole_shuffled,20,3,warm,262144,4734,4724,0,0,0,0,0,0,0,0,0,0,0,7,10919266,4,10928128,10917932
pager_raw,P,mixed,directory,20,3,cold,262144,201873,961,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,directory,20,3,warm,262144,16,16,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,3,cold,262144,201798,906,2,0,2,2,4,0,14489,24015,2,14489,2,0,5155,2,20480,3821
pager_raw,P,mixed,one_small,20,3,warm,262144,15,15,0,0,0,0,0,0,0,0,0,0,0,2,5155,2,20480,3821
pager_raw,P,mixed,one_large,20,3,cold,262144,1130714,26261,3,0,3,3,46,0,10906111,10923829,43,10906111,3,0,10906111,3,10911744,10904777
pager_raw,P,mixed,one_large,20,3,warm,262144,5428,5425,0,0,0,0,0,0,0,0,0,0,0,3,10906111,3,10911744,10904777
pager_raw,A,mixed,whole_path,20,3,cold,8388608,642558,19890,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,20,3,warm,8388608,4041,4015,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,3,cold,8388608,645198,22270,6,0,6,6,13,0,10919308,10942031,7,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,3,warm,8388608,4801,4799,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,20,3,cold,8388608,202055,926,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,20,3,warm,8388608,13,13,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,3,cold,8388608,201895,902,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,3,warm,8388608,14,14,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,20,3,cold,8388608,241938,20807,2,0,2,2,5,0,10906153,10915721,3,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,20,3,warm,8388608,4619,4616,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,A,mixed,whole_path,20,3,cold,262144,1454190,28072,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_path,20,3,warm,262144,5744,5742,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,3,cold,262144,1454826,28548,6,0,6,6,53,0,10919308,10942031,47,10919308,6,0,10919308,6,10932224,10917932
pager_raw,A,mixed,whole_shuffled,20,3,warm,262144,5865,5863,0,0,0,0,0,0,0,0,0,0,0,6,10919308,6,10932224,10917932
pager_raw,A,mixed,directory,20,3,cold,262144,201951,957,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,directory,20,3,warm,262144,18,18,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,3,cold,262144,201733,874,2,0,2,2,4,0,5197,10394,2,5197,2,0,5197,2,8192,3821
pager_raw,A,mixed,one_small,20,3,warm,262144,14,15,0,0,0,0,0,0,0,0,0,0,0,2,5197,2,8192,3821
pager_raw,A,mixed,one_large,20,3,cold,262144,1051543,27195,2,0,2,2,45,0,10906153,10915721,43,10906153,2,0,10906153,2,10911744,10904777
pager_raw,A,mixed,one_large,20,3,warm,262144,4506,4502,0,0,0,0,0,0,0,0,0,0,0,2,10906153,2,10911744,10904777
pager_raw,P,small-full,whole_path,0,1,cold,8388608,137561,136680,11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_path,0,1,warm,8388608,39396,39421,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,1,cold,8388608,152393,151852,11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,1,warm,8388608,53500,53582,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,directory,0,1,cold,8388608,14905,15249,2,0,2,2,4,0,10700640,10717024,2,10700640,2,52,2542618,2,10702848,230039
pager_raw,P,small-full,directory,0,1,warm,8388608,1949,1947,0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,10702848,230039
pager_raw,P,small-full,one_small,0,1,cold,8388608,12987,13031,2,0,2,2,4,0,10700640,10717024,2,10700640,2,0,2315639,2,10702848,3060
pager_raw,P,small-full,one_small,0,1,warm,8388608,1852,1850,0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,10702848,3060
pager_raw,P,small-full,whole_path,0,1,cold,262144,211874,202050,11,0,11,11,333,0,84157812,84247924,322,84157812,315,19687,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_path,0,1,warm,262144,39193,39233,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,1,cold,262144,209960,203553,11,0,11,11,333,0,84157812,84247924,322,84157812,312,19690,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,1,warm,262144,53127,53204,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,directory,0,1,cold,262144,10148,10200,2,0,2,2,12,0,10700640,2591107,10,2574723,3,52,2542618,2,2576384,230039
pager_raw,P,small-full,directory,0,1,warm,262144,1925,1923,0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,2576384,230039
pager_raw,P,small-full,one_small,0,1,cold,262144,9513,9585,2,0,2,2,12,0,10700640,2591107,10,2574723,3,0,2315639,2,2576384,3060
pager_raw,P,small-full,one_small,0,1,warm,262144,1867,1865,0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,2576384,3060
pager_raw,A,small-full,whole_path,0,1,cold,8388608,1809392,2154968,20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_path,0,1,warm,8388608,716173,1130508,0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,1,cold,8388608,1824312,2186975,20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,1,warm,8388608,710350,1123007,0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,directory,0,1,cold,8388608,14201,15254,54,0,54,54,108,0,3202288,3440519,54,3202288,54,0,3202288,54,3317760,230039
pager_raw,A,small-full,directory,0,1,warm,8388608,2452,2450,0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_raw,A,small-full,one_small,0,1,cold,8388608,5694,5738,2,0,2,2,4,0,2975309,2986561,2,2975309,2,0,2975309,2,2977792,3060
pager_raw,A,small-full,one_small,0,1,warm,8388608,2316,2313,0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_raw,A,small-full,whole_path,0,1,cold,262144,1790735,2152595,20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_path,0,1,warm,262144,703379,1118866,0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,1,cold,262144,1810305,2169941,20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,1,warm,262144,647764,1009985,0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,directory,0,1,cold,262144,13443,14200,54,0,54,54,119,0,3202288,3440519,65,3202288,55,0,3202288,54,3317760,230039
pager_raw,A,small-full,directory,0,1,warm,262144,2496,2488,0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_raw,A,small-full,one_small,0,1,cold,262144,7052,7115,2,0,2,2,15,0,2975309,2986561,13,2975309,3,0,2975309,2,2977792,3060
pager_raw,A,small-full,one_small,0,1,warm,262144,2371,2368,0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_raw,B-dir,small-full,whole_path,0,1,cold,8388608,216868,222010,381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_path,0,1,warm,8388608,49955,55839,0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,1,cold,8388608,402477,524318,381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,1,warm,8388608,245087,367079,0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,directory,0,1,cold,8388608,5910,5946,2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_raw,B-dir,small-full,directory,0,1,warm,8388608,2703,2036,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,B-dir,small-full,one_small,0,1,cold,8388608,5361,5278,2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_raw,B-dir,small-full,one_small,0,1,warm,8388608,1807,1806,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,B-dir,small-full,whole_path,0,1,cold,262144,219045,223833,381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_path,0,1,warm,262144,51805,56426,0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,1,cold,262144,402712,525611,381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,1,warm,262144,242353,366740,0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,directory,0,1,cold,262144,6469,6533,2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_raw,B-dir,small-full,directory,0,1,warm,262144,1911,1910,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,B-dir,small-full,one_small,0,1,cold,262144,5844,5919,2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_raw,B-dir,small-full,one_small,0,1,warm,262144,1821,1819,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,B-prefix,small-full,whole_path,0,1,cold,8388608,224039,213959,257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_path,0,1,warm,8388608,50090,48976,0,0,0,0,0,0,0,0,0,0,6,19995,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,1,cold,8388608,240404,228983,257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,1,warm,8388608,59905,59681,0,0,0,0,0,0,0,0,0,0,7,19994,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,directory,0,1,cold,8388608,38871,37248,51,0,51,51,102,0,18558921,18976713,51,18558921,51,3,2550736,51,18657280,230039
pager_raw,B-prefix,small-full,directory,0,1,warm,8388608,2010,2008,0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,18657280,230039
pager_raw,B-prefix,small-full,one_small,0,1,cold,8388608,5223,5264,2,0,2,2,4,0,2628812,2645196,2,2628812,2,0,2323757,2,2633728,3060
pager_raw,B-prefix,small-full,one_small,0,1,warm,8388608,1851,1849,0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2633728,3060
pager_raw,B-prefix,small-full,whole_path,0,1,cold,262144,245557,237849,257,0,257,257,759,0,84165930,86271274,502,84165930,495,19507,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_path,0,1,warm,262144,47869,47701,0,0,0,0,0,0,0,0,0,0,12,19990,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,1,cold,262144,246200,244917,257,0,257,257,759,0,84165930,86271274,502,84165930,489,19513,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,1,warm,262144,59017,58663,0,0,0,0,0,0,0,0,0,0,13,19989,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,directory,0,1,cold,262144,33712,34136,51,0,51,51,110,0,18558921,15844370,59,15426578,52,3,2550736,51,15429632,230039
pager_raw,B-prefix,small-full,directory,0,1,warm,262144,2014,2012,0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,15429632,230039
pager_raw,B-prefix,small-full,one_small,0,1,cold,262144,6093,6155,2,0,2,2,12,0,2628812,2599225,10,2582841,3,0,2323757,2,2584576,3060
pager_raw,B-prefix,small-full,one_small,0,1,warm,262144,1847,1845,0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2584576,3060
pager_raw,H-dir,small-full,whole_path,0,1,cold,8388608,239230,234291,381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_path,0,1,warm,8388608,58506,60383,0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,1,cold,8388608,414690,532702,381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,1,warm,8388608,249252,372097,0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,directory,0,1,cold,8388608,5829,5873,2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_raw,H-dir,small-full,directory,0,1,warm,8388608,1936,1934,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,H-dir,small-full,one_small,0,1,cold,8388608,5214,5074,2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_raw,H-dir,small-full,one_small,0,1,warm,8388608,1818,1816,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,H-dir,small-full,whole_path,0,1,cold,262144,218934,223613,381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_path,0,1,warm,262144,57777,60237,0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,1,cold,262144,410474,530678,381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,1,warm,262144,246342,367804,0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,directory,0,1,cold,262144,6724,6448,2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_raw,H-dir,small-full,directory,0,1,warm,262144,1890,1888,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,H-dir,small-full,one_small,0,1,cold,262144,6006,6071,2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_raw,H-dir,small-full,one_small,0,1,warm,262144,1873,1872,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,A,small-full,whole_path,0,2,cold,262144,1784468,2146632,20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_path,0,2,warm,262144,704359,1117423,0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,2,cold,262144,1746500,2124755,20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,2,warm,262144,731818,1129476,0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,directory,0,2,cold,262144,14138,13407,54,0,54,54,119,0,3202288,3440519,65,3202288,55,0,3202288,54,3317760,230039
pager_raw,A,small-full,directory,0,2,warm,262144,2467,2466,0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_raw,A,small-full,one_small,0,2,cold,262144,7003,7065,2,0,2,2,15,0,2975309,2986561,13,2975309,3,0,2975309,2,2977792,3060
pager_raw,A,small-full,one_small,0,2,warm,262144,2312,2310,0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_raw,A,small-full,whole_path,0,2,cold,8388608,1776836,2139473,20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_path,0,2,warm,8388608,704307,1121363,0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,2,cold,8388608,1805422,2165109,20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,2,warm,8388608,694018,1096969,0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,directory,0,2,cold,8388608,12755,12891,54,0,54,54,108,0,3202288,3440519,54,3202288,54,0,3202288,54,3317760,230039
pager_raw,A,small-full,directory,0,2,warm,8388608,2548,2546,0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_raw,A,small-full,one_small,0,2,cold,8388608,5853,5866,2,0,2,2,4,0,2975309,2986561,2,2975309,2,0,2975309,2,2977792,3060
pager_raw,A,small-full,one_small,0,2,warm,8388608,2526,2404,0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_raw,B-dir,small-full,whole_path,0,2,cold,262144,268255,256641,381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_path,0,2,warm,262144,51813,57728,0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,2,cold,262144,432914,538183,381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,2,warm,262144,244996,367446,0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,directory,0,2,cold,262144,6793,6856,2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_raw,B-dir,small-full,directory,0,2,warm,262144,2106,2104,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,B-dir,small-full,one_small,0,2,cold,262144,6184,6253,2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_raw,B-dir,small-full,one_small,0,2,warm,262144,2105,2103,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,B-dir,small-full,whole_path,0,2,cold,8388608,260645,244596,381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_path,0,2,warm,8388608,52738,58760,0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,2,cold,8388608,410103,529605,381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,2,warm,8388608,246305,368428,0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,directory,0,2,cold,8388608,6212,6249,2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_raw,B-dir,small-full,directory,0,2,warm,8388608,2744,2191,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,B-dir,small-full,one_small,0,2,cold,8388608,5776,5507,2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_raw,B-dir,small-full,one_small,0,2,warm,8388608,1975,1973,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,B-prefix,small-full,whole_path,0,2,cold,262144,245733,237225,257,0,257,257,759,0,84165930,86271274,502,84165930,495,19507,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_path,0,2,warm,262144,48332,48453,0,0,0,0,0,0,0,0,0,0,12,19990,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,2,cold,262144,257322,246951,257,0,257,257,759,0,84165930,86271274,502,84165930,489,19513,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,2,warm,262144,57819,57866,0,0,0,0,0,0,0,0,0,0,13,19989,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,directory,0,2,cold,262144,35127,34793,51,0,51,51,110,0,18558921,15844370,59,15426578,52,3,2550736,51,15429632,230039
pager_raw,B-prefix,small-full,directory,0,2,warm,262144,1993,1991,0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,15429632,230039
pager_raw,B-prefix,small-full,one_small,0,2,cold,262144,6127,6195,2,0,2,2,12,0,2628812,2599225,10,2582841,3,0,2323757,2,2584576,3060
pager_raw,B-prefix,small-full,one_small,0,2,warm,262144,1848,1846,0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2584576,3060
pager_raw,B-prefix,small-full,whole_path,0,2,cold,8388608,222345,211763,257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_path,0,2,warm,8388608,47479,46669,0,0,0,0,0,0,0,0,0,0,6,19995,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,2,cold,8388608,241946,229909,257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,2,warm,8388608,59954,59667,0,0,0,0,0,0,0,0,0,0,7,19994,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,directory,0,2,cold,8388608,39901,37704,51,0,51,51,102,0,18558921,18976713,51,18558921,51,3,2550736,51,18657280,230039
pager_raw,B-prefix,small-full,directory,0,2,warm,8388608,2029,2028,0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,18657280,230039
pager_raw,B-prefix,small-full,one_small,0,2,cold,8388608,5290,5332,2,0,2,2,4,0,2628812,2645196,2,2628812,2,0,2323757,2,2633728,3060
pager_raw,B-prefix,small-full,one_small,0,2,warm,8388608,1853,1851,0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2633728,3060
pager_raw,H-dir,small-full,whole_path,0,2,cold,262144,215783,220639,381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_path,0,2,warm,262144,50428,56498,0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,2,cold,262144,398788,520700,381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,2,warm,262144,240303,365829,0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,directory,0,2,cold,262144,7118,6615,2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_raw,H-dir,small-full,directory,0,2,warm,262144,1945,1943,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,H-dir,small-full,one_small,0,2,cold,262144,6387,6446,2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_raw,H-dir,small-full,one_small,0,2,warm,262144,1810,1807,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,H-dir,small-full,whole_path,0,2,cold,8388608,215079,220098,381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_path,0,2,warm,8388608,61034,61152,0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,2,cold,8388608,402043,521550,381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,2,warm,8388608,241654,364567,0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,directory,0,2,cold,8388608,5796,5834,2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_raw,H-dir,small-full,directory,0,2,warm,8388608,1924,1922,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,H-dir,small-full,one_small,0,2,cold,8388608,5238,5267,2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_raw,H-dir,small-full,one_small,0,2,warm,8388608,2141,1875,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,P,small-full,whole_path,0,2,cold,262144,214243,206143,11,0,11,11,333,0,84157812,84247924,322,84157812,315,19687,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_path,0,2,warm,262144,40969,40979,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,2,cold,262144,213049,206741,11,0,11,11,333,0,84157812,84247924,322,84157812,312,19690,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,2,warm,262144,55110,55206,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,directory,0,2,cold,262144,9931,9987,2,0,2,2,12,0,10700640,2591107,10,2574723,3,52,2542618,2,2576384,230039
pager_raw,P,small-full,directory,0,2,warm,262144,1989,1986,0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,2576384,230039
pager_raw,P,small-full,one_small,0,2,cold,262144,9351,9421,2,0,2,2,12,0,10700640,2591107,10,2574723,3,0,2315639,2,2576384,3060
pager_raw,P,small-full,one_small,0,2,warm,262144,1804,1802,0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,2576384,3060
pager_raw,P,small-full,whole_path,0,2,cold,8388608,140475,139250,11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_path,0,2,warm,8388608,39194,39168,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,2,cold,8388608,150714,150117,11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,2,warm,8388608,52546,52623,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,directory,0,2,cold,8388608,15493,15346,2,0,2,2,4,0,10700640,10717024,2,10700640,2,52,2542618,2,10702848,230039
pager_raw,P,small-full,directory,0,2,warm,8388608,1949,1947,0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,10702848,230039
pager_raw,P,small-full,one_small,0,2,cold,8388608,13806,13852,2,0,2,2,4,0,10700640,10717024,2,10700640,2,0,2315639,2,10702848,3060
pager_raw,P,small-full,one_small,0,2,warm,8388608,1852,1850,0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,10702848,3060
pager_raw,B-dir,small-full,whole_path,0,3,cold,8388608,220707,225631,381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_path,0,3,warm,8388608,52749,58098,0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,3,cold,8388608,422636,531956,381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,3,warm,8388608,243195,364737,0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,directory,0,3,cold,8388608,5914,5961,2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_raw,B-dir,small-full,directory,0,3,warm,8388608,1967,1964,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,B-dir,small-full,one_small,0,3,cold,8388608,5228,5184,2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_raw,B-dir,small-full,one_small,0,3,warm,8388608,1860,1857,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,B-dir,small-full,whole_path,0,3,cold,262144,254541,241844,381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_path,0,3,warm,262144,50697,56578,0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,3,cold,262144,430102,535485,381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,whole_shuffled,0,3,warm,262144,242027,364426,0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_raw,B-dir,small-full,directory,0,3,cold,262144,7463,7064,2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_raw,B-dir,small-full,directory,0,3,warm,262144,1936,1933,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,B-dir,small-full,one_small,0,3,cold,262144,6055,6120,2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_raw,B-dir,small-full,one_small,0,3,warm,262144,1853,1851,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,B-prefix,small-full,whole_path,0,3,cold,8388608,219455,208717,257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_path,0,3,warm,8388608,47801,47040,0,0,0,0,0,0,0,0,0,0,6,19995,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,3,cold,8388608,240386,229793,257,0,257,257,514,0,84165930,86271274,257,84165930,257,19744,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,3,warm,8388608,59698,59514,0,0,0,0,0,0,0,0,0,0,7,19994,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,directory,0,3,cold,8388608,39119,36862,51,0,51,51,102,0,18558921,18976713,51,18558921,51,3,2550736,51,18657280,230039
pager_raw,B-prefix,small-full,directory,0,3,warm,8388608,2030,2028,0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,18657280,230039
pager_raw,B-prefix,small-full,one_small,0,3,cold,8388608,5497,5542,2,0,2,2,4,0,2628812,2645196,2,2628812,2,0,2323757,2,2633728,3060
pager_raw,B-prefix,small-full,one_small,0,3,warm,8388608,1833,1831,0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2633728,3060
pager_raw,B-prefix,small-full,whole_path,0,3,cold,262144,244659,234592,257,0,257,257,759,0,84165930,86271274,502,84165930,495,19507,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_path,0,3,warm,262144,46659,46539,0,0,0,0,0,0,0,0,0,0,12,19990,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,3,cold,262144,264832,250256,257,0,257,257,759,0,84165930,86271274,502,84165930,489,19513,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,whole_shuffled,0,3,warm,262144,58829,58489,0,0,0,0,0,0,0,0,0,0,13,19989,84165930,257,84701184,81845233
pager_raw,B-prefix,small-full,directory,0,3,cold,262144,37570,34891,51,0,51,51,110,0,18558921,15844370,59,15426578,52,3,2550736,51,15429632,230039
pager_raw,B-prefix,small-full,directory,0,3,warm,262144,2015,2012,0,0,0,0,0,0,0,0,0,0,0,54,2550736,51,15429632,230039
pager_raw,B-prefix,small-full,one_small,0,3,cold,262144,5951,6036,2,0,2,2,12,0,2628812,2599225,10,2582841,3,0,2323757,2,2584576,3060
pager_raw,B-prefix,small-full,one_small,0,3,warm,262144,1852,1850,0,0,0,0,0,0,0,0,0,0,0,2,2323757,2,2584576,3060
pager_raw,H-dir,small-full,whole_path,0,3,cold,8388608,223362,224698,381,0,381,381,762,0,84170022,87291174,381,84170022,381,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_path,0,3,warm,8388608,64454,62970,0,0,0,0,0,0,0,0,0,0,381,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,3,cold,8388608,421625,529384,381,0,381,381,762,0,84170022,87291174,381,84170022,6791,13210,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,3,warm,8388608,247681,369785,0,0,0,0,0,0,0,0,0,0,6678,13323,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,directory,0,3,cold,8388608,5956,6006,2,0,2,2,4,0,2554828,2571212,2,2554828,2,52,2554828,2,2560000,230039
pager_raw,H-dir,small-full,directory,0,3,warm,8388608,1940,1937,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,H-dir,small-full,one_small,0,3,cold,8388608,5373,5211,2,0,2,2,4,0,2554828,2571212,2,2554828,2,0,2327849,2,2560000,3060
pager_raw,H-dir,small-full,one_small,0,3,warm,8388608,1806,1804,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,H-dir,small-full,whole_path,0,3,cold,262144,252700,238209,381,0,381,381,770,0,84170022,87291174,389,84170022,382,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_path,0,3,warm,262144,52349,58306,0,0,0,0,0,0,0,0,0,0,382,19620,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,3,cold,262144,459542,555812,381,0,381,381,770,0,84170022,87291174,389,84170022,6792,13210,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,whole_shuffled,0,3,warm,262144,255244,373185,0,0,0,0,0,0,0,0,0,0,6679,13323,84170022,381,84905984,81845233
pager_raw,H-dir,small-full,directory,0,3,cold,262144,6594,6648,2,0,2,2,12,0,2554828,2571212,10,2554828,3,52,2554828,2,2560000,230039
pager_raw,H-dir,small-full,directory,0,3,warm,262144,2031,2029,0,0,0,0,0,0,0,0,0,0,0,54,2554828,2,2560000,230039
pager_raw,H-dir,small-full,one_small,0,3,cold,262144,6033,6102,2,0,2,2,12,0,2554828,2571212,10,2554828,3,0,2327849,2,2560000,3060
pager_raw,H-dir,small-full,one_small,0,3,warm,262144,1908,1907,0,0,0,0,0,0,0,0,0,0,0,2,2327849,2,2560000,3060
pager_raw,P,small-full,whole_path,0,3,cold,8388608,133412,132373,11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_path,0,3,warm,8388608,40876,40914,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,3,cold,8388608,165152,164460,11,0,11,11,22,0,84157812,84247924,11,84157812,11,19990,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,3,warm,8388608,59238,59318,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,directory,0,3,cold,8388608,15154,15197,2,0,2,2,4,0,10700640,10717024,2,10700640,2,52,2542618,2,10702848,230039
pager_raw,P,small-full,directory,0,3,warm,8388608,2110,2049,0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,10702848,230039
pager_raw,P,small-full,one_small,0,3,cold,8388608,13235,13281,2,0,2,2,4,0,10700640,10717024,2,10700640,2,0,2315639,2,10702848,3060
pager_raw,P,small-full,one_small,0,3,warm,8388608,1898,1895,0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,10702848,3060
pager_raw,P,small-full,whole_path,0,3,cold,262144,193470,194422,11,0,11,11,333,0,84157812,84247924,322,84157812,315,19687,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_path,0,3,warm,262144,42165,42202,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,3,cold,262144,215398,209704,11,0,11,11,333,0,84157812,84247924,322,84157812,312,19690,84157812,11,84172800,81845233
pager_raw,P,small-full,whole_shuffled,0,3,warm,262144,58551,58686,0,0,0,0,0,0,0,0,0,0,0,20001,84157812,11,84172800,81845233
pager_raw,P,small-full,directory,0,3,cold,262144,10213,10149,2,0,2,2,12,0,10700640,2591107,10,2574723,3,52,2542618,2,2576384,230039
pager_raw,P,small-full,directory,0,3,warm,262144,1895,1892,0,0,0,0,0,0,0,0,0,0,0,54,2542618,2,2576384,230039
pager_raw,P,small-full,one_small,0,3,cold,262144,9239,9314,2,0,2,2,12,0,10700640,2591107,10,2574723,3,0,2315639,2,2576384,3060
pager_raw,P,small-full,one_small,0,3,warm,262144,1810,1808,0,0,0,0,0,0,0,0,0,0,0,2,2315639,2,2576384,3060
pager_raw,A,small-full,whole_path,0,3,cold,8388608,1828225,2189857,20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_path,0,3,warm,8388608,562239,901690,0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,3,cold,8388608,1863464,2218638,20001,0,20001,20001,40002,0,84817482,166670907,20001,84817482,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,3,warm,8388608,592441,940456,0,0,0,0,0,0,0,0,0,0,20001,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,directory,0,3,cold,8388608,12816,12861,54,0,54,54,108,0,3202288,3440519,54,3202288,54,0,3202288,54,3317760,230039
pager_raw,A,small-full,directory,0,3,warm,8388608,2647,2646,0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_raw,A,small-full,one_small,0,3,cold,8388608,5992,6035,2,0,2,2,4,0,2975309,2986561,2,2975309,2,0,2975309,2,2977792,3060
pager_raw,A,small-full,one_small,0,3,warm,8388608,2386,2384,0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_raw,A,small-full,whole_path,0,3,cold,262144,1847695,2200137,20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_path,0,3,warm,262144,508389,819339,0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,3,cold,262144,1933138,2292033,20001,0,20001,20001,40013,0,84817482,166670907,20012,84817482,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,whole_shuffled,0,3,warm,262144,721396,1130869,0,0,0,0,0,0,0,0,0,0,20002,0,84817482,20001,125562880,81845233
pager_raw,A,small-full,directory,0,3,cold,262144,15590,14627,54,0,54,54,119,0,3202288,3440519,65,3202288,55,0,3202288,54,3317760,230039
pager_raw,A,small-full,directory,0,3,warm,262144,2489,2487,0,0,0,0,0,0,0,0,0,0,0,54,3202288,54,3317760,230039
pager_raw,A,small-full,one_small,0,3,cold,262144,6943,7007,2,0,2,2,15,0,2975309,2986561,13,2975309,3,0,2975309,2,2977792,3060
pager_raw,A,small-full,one_small,0,3,warm,262144,2331,2329,0,0,0,0,0,0,0,0,0,0,0,2,2975309,2,2977792,3060
pager_raw,P,mixed-full,whole_path,0,1,cold,8388608,1879997,1865786,158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_path,0,1,warm,8388608,634546,635653,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,1,cold,8388608,1966820,1956261,158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,1,warm,8388608,606555,607358,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,directory,0,1,cold,8388608,10506,10551,2,0,2,2,4,0,8494986,8511370,2,8494986,2,51,456576,2,8499200,212396
pager_raw,P,mixed-full,directory,0,1,warm,8388608,324,324,0,0,0,0,0,0,0,0,0,0,0,53,456576,2,8499200,212396
pager_raw,P,mixed-full,one_small,0,1,cold,8388608,9128,9162,2,0,2,2,4,0,8494986,8511370,2,8494986,2,0,248001,2,8499200,3821
pager_raw,P,mixed-full,one_small,0,1,warm,8388608,231,231,0,0,0,0,0,0,0,0,0,0,0,2,248001,2,8499200,3821
pager_raw,P,mixed-full,one_large,0,1,cold,8388608,17262,17311,3,0,3,3,6,0,11148957,11173533,3,11148957,3,0,11148957,3,11153408,10904777
pager_raw,P,mixed-full,one_large,0,1,warm,8388608,4222,4219,0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_raw,P,mixed-full,whole_path,0,1,cold,262144,2228157,2214335,158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_path,0,1,warm,262144,618070,619094,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,1,cold,262144,2330486,2317738,158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,1,warm,262144,663093,663981,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,directory,0,1,cold,262144,6926,6964,2,0,2,2,4,0,8494986,522708,2,506324,2,51,456576,2,507904,212396
pager_raw,P,mixed-full,directory,0,1,warm,262144,312,312,0,0,0,0,0,0,0,0,0,0,0,53,456576,2,507904,212396
pager_raw,P,mixed-full,one_small,0,1,cold,262144,4767,4806,2,0,2,2,4,0,8494986,522708,2,506324,2,0,248001,2,507904,3821
pager_raw,P,mixed-full,one_small,0,1,warm,262144,218,218,0,0,0,0,0,0,0,0,0,0,0,2,248001,2,507904,3821
pager_raw,P,mixed-full,one_large,0,1,cold,262144,20995,21042,3,0,3,3,46,0,11148957,11173533,43,11148957,3,0,11148957,3,11153408,10904777
pager_raw,P,mixed-full,one_large,0,1,warm,262144,4317,4314,0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_raw,A,mixed-full,whole_path,0,1,cold,8388608,3339342,3255664,2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_path,0,1,warm,8388608,1145914,1188408,0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,1,cold,8388608,2614588,2645559,2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,1,warm,8388608,992577,1023136,0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,directory,0,1,cold,8388608,6558,7366,53,0,53,53,106,0,515931,736519,53,515931,53,0,515931,53,618496,212396
pager_raw,A,mixed-full,directory,0,1,warm,8388608,444,443,0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_raw,A,mixed-full,one_small,0,1,cold,8388608,1108,1144,2,0,2,2,4,0,307356,319369,2,307356,2,0,307356,2,311296,3821
pager_raw,A,mixed-full,one_small,0,1,warm,8388608,281,281,0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_raw,A,mixed-full,one_large,0,1,cold,8388608,19610,19455,2,0,2,2,5,0,11208312,11224696,3,11208312,2,0,11208312,2,11214848,10904777
pager_raw,A,mixed-full,one_large,0,1,warm,8388608,4116,4113,0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_raw,A,mixed-full,whole_path,0,1,cold,262144,2928662,2958432,2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_path,0,1,warm,262144,918114,958776,0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,1,cold,262144,2984676,3011209,2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,1,warm,262144,950397,982030,0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,directory,0,1,cold,262144,5948,6984,53,0,53,53,107,0,515931,736519,54,515931,54,0,515931,53,618496,212396
pager_raw,A,mixed-full,directory,0,1,warm,262144,434,433,0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_raw,A,mixed-full,one_small,0,1,cold,262144,1236,1557,2,0,2,2,5,0,307356,319369,3,307356,3,0,307356,2,311296,3821
pager_raw,A,mixed-full,one_small,0,1,warm,262144,280,280,0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_raw,A,mixed-full,one_large,0,1,cold,262144,23713,23776,2,0,2,2,46,0,11208312,11224696,44,11208312,3,0,11208312,2,11214848,10904777
pager_raw,A,mixed-full,one_large,0,1,warm,262144,4450,4448,0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_raw,B-dir,mixed-full,whole_path,0,1,cold,8388608,1943490,1931360,196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_path,0,1,warm,8388608,636775,637497,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,1,cold,8388608,2019629,2008469,196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,1,warm,8388608,605654,606656,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,directory,0,1,cold,8388608,1673,1605,2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_raw,B-dir,mixed-full,directory,0,1,warm,8388608,314,314,0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_raw,B-dir,mixed-full,one_small,0,1,cold,8388608,1424,1460,2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_small,0,1,warm,8388608,226,226,0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_large,0,1,cold,8388608,18517,18568,3,0,3,3,6,0,11150211,11174787,3,11150211,3,0,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,one_large,0,1,warm,8388608,4245,4242,0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,whole_path,0,1,cold,262144,2241625,2226319,196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_path,0,1,warm,262144,597784,598712,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,1,cold,262144,2353838,2341339,196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,1,warm,262144,612324,613354,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,directory,0,1,cold,262144,1521,1565,2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_raw,B-dir,mixed-full,directory,0,1,warm,262144,318,317,0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_raw,B-dir,mixed-full,one_small,0,1,cold,262144,1667,1612,2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_small,0,1,warm,262144,233,233,0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_large,0,1,cold,262144,21196,21252,3,0,3,3,46,0,11150211,11174787,43,11150211,3,0,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,one_large,0,1,warm,262144,4159,4157,0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_raw,B-prefix,mixed-full,whole_path,0,1,cold,8388608,2072121,2060173,413,0,413,413,826,0,1158817268,1162191248,413,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_path,0,1,warm,8388608,739057,728450,0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,1,cold,8388608,2115192,2109025,413,0,413,413,826,0,1158817268,1162191248,413,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,1,warm,8388608,665987,647609,0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,directory,0,1,cold,8388608,7148,7883,46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,directory,0,1,warm,8388608,379,377,0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,one_small,0,1,cold,8388608,1007,1045,2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_small,0,1,warm,8388608,227,227,0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_large,0,1,cold,8388608,19300,19351,3,0,3,3,6,0,11157372,11181948,3,11157372,3,0,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,one_large,0,1,warm,8388608,4131,4129,0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,whole_path,0,1,cold,262144,2319415,2304392,413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_path,0,1,warm,262144,661369,650705,0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,1,cold,262144,2428065,2421722,413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,1,warm,262144,695694,678535,0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,directory,0,1,cold,262144,7412,8280,46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,directory,0,1,warm,262144,374,373,0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,one_small,0,1,cold,262144,1075,1111,2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_small,0,1,warm,262144,225,225,0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_large,0,1,cold,262144,22315,22135,3,0,3,3,46,0,11157372,11181948,43,11157372,3,0,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,one_large,0,1,warm,262144,4354,4255,0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_raw,H-dir,mixed-full,whole_path,0,1,cold,8388608,2433735,2430740,80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_path,0,1,warm,8388608,877269,878682,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,1,cold,8388608,2449275,2444672,80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,1,warm,8388608,872971,874393,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,directory,0,1,cold,8388608,1587,1581,2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_raw,H-dir,mixed-full,directory,0,1,warm,8388608,308,307,0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_raw,H-dir,mixed-full,one_small,0,1,cold,8388608,1344,1385,2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_small,0,1,warm,8388608,213,213,0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_large,0,1,cold,8388608,18639,18684,2,0,2,2,5,0,11143599,11159983,3,11143599,2,0,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,one_large,0,1,warm,8388608,4048,4045,0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,whole_path,0,1,cold,262144,2762993,2758711,80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_path,0,1,warm,262144,814073,814914,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,1,cold,262144,2727040,2720858,80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,1,warm,262144,913523,914615,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,directory,0,1,cold,262144,1542,1581,2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_raw,H-dir,mixed-full,directory,0,1,warm,262144,312,312,0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_raw,H-dir,mixed-full,one_small,0,1,cold,262144,1350,1388,2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_small,0,1,warm,262144,219,219,0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_large,0,1,cold,262144,22082,22046,2,0,2,2,45,0,11143599,11159983,43,11143599,2,0,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,one_large,0,1,warm,262144,4301,4299,0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_raw,A,mixed-full,whole_path,0,2,cold,262144,2840237,2875129,2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_path,0,2,warm,262144,974112,1014039,0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,2,cold,262144,3021748,3048380,2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,2,warm,262144,1020352,1051029,0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,directory,0,2,cold,262144,6514,7449,53,0,53,53,107,0,515931,736519,54,515931,54,0,515931,53,618496,212396
pager_raw,A,mixed-full,directory,0,2,warm,262144,438,437,0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_raw,A,mixed-full,one_small,0,2,cold,262144,1434,1583,2,0,2,2,5,0,307356,319369,3,307356,3,0,307356,2,311296,3821
pager_raw,A,mixed-full,one_small,0,2,warm,262144,284,284,0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_raw,A,mixed-full,one_large,0,2,cold,262144,21812,21867,2,0,2,2,46,0,11208312,11224696,44,11208312,3,0,11208312,2,11214848,10904777
pager_raw,A,mixed-full,one_large,0,2,warm,262144,4296,4293,0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_raw,A,mixed-full,whole_path,0,2,cold,8388608,2486170,2517331,2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_path,0,2,warm,8388608,936036,975960,0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,2,cold,8388608,2490630,2520206,2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,2,warm,8388608,953888,979227,0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,directory,0,2,cold,8388608,5975,7019,53,0,53,53,106,0,515931,736519,53,515931,53,0,515931,53,618496,212396
pager_raw,A,mixed-full,directory,0,2,warm,8388608,450,450,0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_raw,A,mixed-full,one_small,0,2,cold,8388608,1151,1189,2,0,2,2,4,0,307356,319369,2,307356,2,0,307356,2,311296,3821
pager_raw,A,mixed-full,one_small,0,2,warm,8388608,281,281,0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_raw,A,mixed-full,one_large,0,2,cold,8388608,21274,21189,2,0,2,2,5,0,11208312,11224696,3,11208312,2,0,11208312,2,11214848,10904777
pager_raw,A,mixed-full,one_large,0,2,warm,8388608,4234,4231,0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_raw,B-dir,mixed-full,whole_path,0,2,cold,262144,2278285,2264388,196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_path,0,2,warm,262144,623987,625059,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,2,cold,262144,2385187,2373551,196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,2,warm,262144,631489,632503,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,directory,0,2,cold,262144,1618,1651,2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_raw,B-dir,mixed-full,directory,0,2,warm,262144,310,310,0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_raw,B-dir,mixed-full,one_small,0,2,cold,262144,1437,1468,2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_small,0,2,warm,262144,229,229,0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_large,0,2,cold,262144,22876,22913,3,0,3,3,46,0,11150211,11174787,43,11150211,3,0,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,one_large,0,2,warm,262144,4889,4886,0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,whole_path,0,2,cold,8388608,1973407,1959139,196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_path,0,2,warm,8388608,685826,686624,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,2,cold,8388608,2186527,2178801,196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,2,warm,8388608,654961,656042,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,directory,0,2,cold,8388608,1829,1663,2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_raw,B-dir,mixed-full,directory,0,2,warm,8388608,345,345,0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_raw,B-dir,mixed-full,one_small,0,2,cold,8388608,1361,1402,2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_small,0,2,warm,8388608,221,221,0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_large,0,2,cold,8388608,20871,20920,3,0,3,3,6,0,11150211,11174787,3,11150211,3,0,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,one_large,0,2,warm,8388608,5575,5220,0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_raw,B-prefix,mixed-full,whole_path,0,2,cold,262144,2342027,2329433,413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_path,0,2,warm,262144,690508,682135,0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,2,cold,262144,2417055,2408907,413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,2,warm,262144,664959,648977,0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,directory,0,2,cold,262144,7311,8088,46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,directory,0,2,warm,262144,367,367,0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,one_small,0,2,cold,262144,1056,1096,2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_small,0,2,warm,262144,246,246,0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_large,0,2,cold,262144,21769,21741,3,0,3,3,46,0,11157372,11181948,43,11157372,3,0,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,one_large,0,2,warm,262144,4245,4242,0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,whole_path,0,2,cold,8388608,1968599,1957929,413,0,413,413,826,0,1158817268,1162191248,413,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_path,0,2,warm,8388608,666503,661462,0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,2,cold,8388608,2107508,2104462,413,0,413,413,826,0,1158817268,1162191248,413,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,2,warm,8388608,690869,679115,0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,directory,0,2,cold,8388608,7947,8378,46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,directory,0,2,warm,8388608,502,501,0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,one_small,0,2,cold,8388608,947,986,2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_small,0,2,warm,8388608,234,233,0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_large,0,2,cold,8388608,19315,19153,3,0,3,3,6,0,11157372,11181948,3,11157372,3,0,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,one_large,0,2,warm,8388608,4138,4127,0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_raw,H-dir,mixed-full,whole_path,0,2,cold,262144,2803022,2800229,80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_path,0,2,warm,262144,891636,892420,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,2,cold,262144,2781608,2778812,80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,2,warm,262144,875861,877057,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,directory,0,2,cold,262144,1582,1635,2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_raw,H-dir,mixed-full,directory,0,2,warm,262144,326,326,0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_raw,H-dir,mixed-full,one_small,0,2,cold,262144,1379,1420,2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_small,0,2,warm,262144,227,227,0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_large,0,2,cold,262144,21251,21284,2,0,2,2,45,0,11143599,11159983,43,11143599,2,0,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,one_large,0,2,warm,262144,4144,4141,0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,whole_path,0,2,cold,8388608,2479896,2475286,80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_path,0,2,warm,8388608,835602,836659,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,2,cold,8388608,2468067,2464996,80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,2,warm,8388608,881757,883189,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,directory,0,2,cold,8388608,1562,1603,2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_raw,H-dir,mixed-full,directory,0,2,warm,8388608,308,307,0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_raw,H-dir,mixed-full,one_small,0,2,cold,8388608,1363,1402,2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_small,0,2,warm,8388608,227,228,0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_large,0,2,cold,8388608,18815,18723,2,0,2,2,5,0,11143599,11159983,3,11143599,2,0,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,one_large,0,2,warm,8388608,4234,4231,0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_raw,P,mixed-full,whole_path,0,2,cold,262144,2289614,2276224,158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_path,0,2,warm,262144,636491,637153,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,2,cold,262144,2357149,2346021,158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,2,warm,262144,611694,612636,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,directory,0,2,cold,262144,5547,5586,2,0,2,2,4,0,8494986,522708,2,506324,2,51,456576,2,507904,212396
pager_raw,P,mixed-full,directory,0,2,warm,262144,324,324,0,0,0,0,0,0,0,0,0,0,0,53,456576,2,507904,212396
pager_raw,P,mixed-full,one_small,0,2,cold,262144,5085,5127,2,0,2,2,4,0,8494986,522708,2,506324,2,0,248001,2,507904,3821
pager_raw,P,mixed-full,one_small,0,2,warm,262144,231,231,0,0,0,0,0,0,0,0,0,0,0,2,248001,2,507904,3821
pager_raw,P,mixed-full,one_large,0,2,cold,262144,21768,21652,3,0,3,3,46,0,11148957,11173533,43,11148957,3,0,11148957,3,11153408,10904777
pager_raw,P,mixed-full,one_large,0,2,warm,262144,4385,4198,0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_raw,P,mixed-full,whole_path,0,2,cold,8388608,1907021,1892163,158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_path,0,2,warm,8388608,635579,636448,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,2,cold,8388608,2012100,1998753,158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,2,warm,8388608,663383,664198,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,directory,0,2,cold,8388608,11111,11153,2,0,2,2,4,0,8494986,8511370,2,8494986,2,51,456576,2,8499200,212396
pager_raw,P,mixed-full,directory,0,2,warm,8388608,351,350,0,0,0,0,0,0,0,0,0,0,0,53,456576,2,8499200,212396
pager_raw,P,mixed-full,one_small,0,2,cold,8388608,9510,9545,2,0,2,2,4,0,8494986,8511370,2,8494986,2,0,248001,2,8499200,3821
pager_raw,P,mixed-full,one_small,0,2,warm,8388608,242,241,0,0,0,0,0,0,0,0,0,0,0,2,248001,2,8499200,3821
pager_raw,P,mixed-full,one_large,0,2,cold,8388608,18554,18624,3,0,3,3,6,0,11148957,11173533,3,11148957,3,0,11148957,3,11153408,10904777
pager_raw,P,mixed-full,one_large,0,2,warm,8388608,4106,4103,0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_raw,B-dir,mixed-full,whole_path,0,3,cold,8388608,1946807,1934389,196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_path,0,3,warm,8388608,644384,645352,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,3,cold,8388608,2022997,2008824,196,0,196,196,392,0,1158810107,1160415739,196,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,3,warm,8388608,610773,604475,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,directory,0,3,cold,8388608,1553,1590,2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_raw,B-dir,mixed-full,directory,0,3,warm,8388608,317,316,0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_raw,B-dir,mixed-full,one_small,0,3,cold,8388608,1371,1409,2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_small,0,3,warm,8388608,232,232,0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_large,0,3,cold,8388608,18957,19015,3,0,3,3,6,0,11150211,11174787,3,11150211,3,0,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,one_large,0,3,warm,8388608,4150,4147,0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,whole_path,0,3,cold,262144,2257310,2259323,196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_path,0,3,warm,262144,602448,603235,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,3,cold,262144,2466144,2465475,196,0,196,196,4643,0,1158810107,1160415739,4447,1158810107,196,1961,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,whole_shuffled,0,3,warm,262144,690339,691370,0,0,0,0,0,0,0,0,0,0,0,2157,1158810107,196,1158975488,1158564673
pager_raw,B-dir,mixed-full,directory,0,3,cold,262144,1663,1700,2,0,2,2,4,0,457830,474214,2,457830,2,51,457830,2,458752,212396
pager_raw,B-dir,mixed-full,directory,0,3,warm,262144,342,342,0,0,0,0,0,0,0,0,0,0,0,53,457830,2,458752,212396
pager_raw,B-dir,mixed-full,one_small,0,3,cold,262144,1514,1551,2,0,2,2,4,0,457830,474214,2,457830,2,0,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_small,0,3,warm,262144,235,235,0,0,0,0,0,0,0,0,0,0,0,2,249255,2,458752,3821
pager_raw,B-dir,mixed-full,one_large,0,3,cold,262144,26779,26810,3,0,3,3,46,0,11150211,11174787,43,11150211,3,0,11150211,3,11153408,10904777
pager_raw,B-dir,mixed-full,one_large,0,3,warm,262144,5795,5790,0,0,0,0,0,0,0,0,0,0,0,3,11150211,3,11153408,10904777
pager_raw,B-prefix,mixed-full,whole_path,0,3,cold,8388608,2145145,2111372,413,0,413,413,826,0,1158817268,1162191248,413,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_path,0,3,warm,8388608,742230,747843,0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,3,cold,8388608,2058009,2056563,413,0,413,413,826,0,1158817268,1162191248,413,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,3,warm,8388608,660298,642533,0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,directory,0,3,cold,8388608,7594,8248,46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,directory,0,3,warm,8388608,390,389,0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,one_small,0,3,cold,8388608,1014,1044,2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_small,0,3,warm,8388608,225,226,0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_large,0,3,cold,8388608,22241,23198,3,0,3,3,6,0,11157372,11181948,3,11157372,3,0,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,one_large,0,3,warm,8388608,4156,4153,0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,whole_path,0,3,cold,262144,2435967,2430399,413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,413,1744,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_path,0,3,warm,262144,727105,725283,0,0,0,0,0,0,0,0,0,0,388,1769,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,3,cold,262144,2464371,2451256,413,0,413,413,5077,0,1158817268,1162191248,4664,1158817268,615,1542,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,whole_shuffled,0,3,warm,262144,670511,660088,0,0,0,0,0,0,0,0,0,0,445,1712,1158817268,413,1159479296,1158564673
pager_raw,B-prefix,mixed-full,directory,0,3,cold,262144,7484,8291,46,0,46,46,92,0,1872742,2249574,46,1872742,46,7,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,directory,0,3,warm,262144,429,429,0,0,0,0,0,0,0,0,0,0,0,53,464991,46,1966080,212396
pager_raw,B-prefix,mixed-full,one_small,0,3,cold,262144,1016,1054,2,0,2,2,4,0,266674,283058,2,266674,2,0,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_small,0,3,warm,262144,228,227,0,0,0,0,0,0,0,0,0,0,0,2,256416,2,270336,3821
pager_raw,B-prefix,mixed-full,one_large,0,3,cold,262144,21365,21421,3,0,3,3,46,0,11157372,11181948,43,11157372,3,0,11157372,3,11161600,10904777
pager_raw,B-prefix,mixed-full,one_large,0,3,warm,262144,4456,4453,0,0,0,0,0,0,0,0,0,0,0,3,11157372,3,11161600,10904777
pager_raw,H-dir,mixed-full,whole_path,0,3,cold,8388608,2464187,2460127,80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_path,0,3,warm,8388608,824617,825762,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,3,cold,8388608,2422912,2420296,80,0,80,80,276,0,1158803495,1159458855,196,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,3,warm,8388608,873850,874701,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,directory,0,3,cold,8388608,1535,1571,2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_raw,H-dir,mixed-full,directory,0,3,warm,8388608,304,304,0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_raw,H-dir,mixed-full,one_small,0,3,cold,8388608,1449,1813,2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_small,0,3,warm,8388608,221,221,0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_large,0,3,cold,8388608,23475,23518,2,0,2,2,5,0,11143599,11159983,3,11143599,2,0,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,one_large,0,3,warm,8388608,4035,4033,0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,whole_path,0,3,cold,262144,2861604,2852852,80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_path,0,3,warm,262144,956339,957314,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,3,cold,262144,2882671,2873313,80,0,80,80,4527,0,1158803495,1159458855,4447,1158803495,80,1961,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,whole_shuffled,0,3,warm,262144,949023,950036,0,0,0,0,0,0,0,0,0,0,0,2041,1158803495,80,1158971392,1158564673
pager_raw,H-dir,mixed-full,directory,0,3,cold,262144,1614,1654,2,0,2,2,4,0,451218,467602,2,451218,2,51,451218,2,454656,212396
pager_raw,H-dir,mixed-full,directory,0,3,warm,262144,301,302,0,0,0,0,0,0,0,0,0,0,0,53,451218,2,454656,212396
pager_raw,H-dir,mixed-full,one_small,0,3,cold,262144,1444,1431,2,0,2,2,4,0,451218,467602,2,451218,2,0,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_small,0,3,warm,262144,221,221,0,0,0,0,0,0,0,0,0,0,0,2,242643,2,454656,3821
pager_raw,H-dir,mixed-full,one_large,0,3,cold,262144,21297,21339,2,0,2,2,45,0,11143599,11159983,43,11143599,2,0,11143599,2,11149312,10904777
pager_raw,H-dir,mixed-full,one_large,0,3,warm,262144,4337,4335,0,0,0,0,0,0,0,0,0,0,0,2,11143599,2,11149312,10904777
pager_raw,P,mixed-full,whole_path,0,3,cold,8388608,2102560,2095034,158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_path,0,3,warm,8388608,678792,679660,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,3,cold,8388608,2166742,2157113,158,0,158,158,316,0,1158808853,1160103189,158,1158808853,158,1999,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,3,warm,8388608,707256,708127,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,directory,0,3,cold,8388608,12671,11320,2,0,2,2,4,0,8494986,8511370,2,8494986,2,51,456576,2,8499200,212396
pager_raw,P,mixed-full,directory,0,3,warm,8388608,377,376,0,0,0,0,0,0,0,0,0,0,0,53,456576,2,8499200,212396
pager_raw,P,mixed-full,one_small,0,3,cold,8388608,9519,9562,2,0,2,2,4,0,8494986,8511370,2,8494986,2,0,248001,2,8499200,3821
pager_raw,P,mixed-full,one_small,0,3,warm,8388608,268,268,0,0,0,0,0,0,0,0,0,0,0,2,248001,2,8499200,3821
pager_raw,P,mixed-full,one_large,0,3,cold,8388608,20594,20546,3,0,3,3,6,0,11148957,11173533,3,11148957,3,0,11148957,3,11153408,10904777
pager_raw,P,mixed-full,one_large,0,3,warm,8388608,4213,4209,0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_raw,P,mixed-full,whole_path,0,3,cold,262144,2428384,2383722,158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_path,0,3,warm,262144,661005,661850,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,3,cold,262144,2534446,2491855,158,0,158,158,4598,0,1158808853,1160103189,4440,1158808853,189,1968,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,whole_shuffled,0,3,warm,262144,782673,779543,0,0,0,0,0,0,0,0,0,0,0,2157,1158808853,158,1158905856,1158564673
pager_raw,P,mixed-full,directory,0,3,cold,262144,7146,7175,2,0,2,2,4,0,8494986,522708,2,506324,2,51,456576,2,507904,212396
pager_raw,P,mixed-full,directory,0,3,warm,262144,338,337,0,0,0,0,0,0,0,0,0,0,0,53,456576,2,507904,212396
pager_raw,P,mixed-full,one_small,0,3,cold,262144,4983,5025,2,0,2,2,4,0,8494986,522708,2,506324,2,0,248001,2,507904,3821
pager_raw,P,mixed-full,one_small,0,3,warm,262144,224,223,0,0,0,0,0,0,0,0,0,0,0,2,248001,2,507904,3821
pager_raw,P,mixed-full,one_large,0,3,cold,262144,22314,22382,3,0,3,3,46,0,11148957,11173533,43,11148957,3,0,11148957,3,11153408,10904777
pager_raw,P,mixed-full,one_large,0,3,warm,262144,4223,4220,0,0,0,0,0,0,0,0,0,0,0,3,11148957,3,11153408,10904777
pager_raw,A,mixed-full,whole_path,0,3,cold,8388608,2705809,2651665,2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_path,0,3,warm,8388608,902510,945468,0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,3,cold,8388608,2606150,2640669,2041,0,2041,2041,4198,0,1158868208,1167454886,2157,1158868208,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,3,warm,8388608,1040113,1081929,0,0,0,0,0,0,0,0,0,0,2041,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,directory,0,3,cold,8388608,6097,7180,53,0,53,53,106,0,515931,736519,53,515931,53,0,515931,53,618496,212396
pager_raw,A,mixed-full,directory,0,3,warm,8388608,434,433,0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_raw,A,mixed-full,one_small,0,3,cold,8388608,8051,1486,2,0,2,2,4,0,307356,319369,2,307356,2,0,307356,2,311296,3821
pager_raw,A,mixed-full,one_small,0,3,warm,8388608,288,288,0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_raw,A,mixed-full,one_large,0,3,cold,8388608,27519,24100,2,0,2,2,5,0,11208312,11224696,3,11208312,2,0,11208312,2,11214848,10904777
pager_raw,A,mixed-full,one_large,0,3,warm,8388608,4381,4377,0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
pager_raw,A,mixed-full,whole_path,0,3,cold,262144,3083397,3112288,2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_path,0,3,warm,262144,980951,1023087,0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,3,cold,262144,2943233,2976069,2041,0,2041,2041,8450,0,1158868208,1167454886,6409,1158868208,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,whole_shuffled,0,3,warm,262144,1131983,1168525,0,0,0,0,0,0,0,0,0,0,2042,0,1158868208,2041,1163005952,1158564673
pager_raw,A,mixed-full,directory,0,3,cold,262144,6102,7073,53,0,53,53,107,0,515931,736519,54,515931,54,0,515931,53,618496,212396
pager_raw,A,mixed-full,directory,0,3,warm,262144,711,709,0,0,0,0,0,0,0,0,0,0,0,53,515931,53,618496,212396
pager_raw,A,mixed-full,one_small,0,3,cold,262144,1291,1342,2,0,2,2,5,0,307356,319369,3,307356,3,0,307356,2,311296,3821
pager_raw,A,mixed-full,one_small,0,3,warm,262144,272,272,0,0,0,0,0,0,0,0,0,0,0,2,307356,2,311296,3821
pager_raw,A,mixed-full,one_large,0,3,cold,262144,25020,25083,2,0,2,2,46,0,11208312,11224696,44,11208312,3,0,11208312,2,11214848,10904777
pager_raw,A,mixed-full,one_large,0,3,warm,262144,4411,4408,0,0,0,0,0,0,0,0,0,0,0,2,11208312,2,11214848,10904777
```

</details>

<details>
<summary>Complete summary table, all 320 combinations</summary>

Times are in microseconds. Each cell is median[min..max], or one number if all three counts or times agree. The rep column is the sample count. The seven fields after commit_cpu_us cover the whole operation, followed by the seven for commit alone. GET and range bytes are separate. HEAD has no counted payload. The read rows have zero in the commit fields.

```csv
record,layout,tree,op,latency_ms,rep,wall_us,cpu_us,commit_wall_us,commit_cpu_us,head,get,range,put,get_B,range_B,put_B,commit_head,commit_get,commit_range,commit_put,commit_get_B,commit_range_B,commit_put_B
median,A,mixed,cold,0,3,10284[10014..11103],10283[10014..11102],63[62..64],63[62..64],21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
median,A,mixed,cold,1,3,39146[39088..39987],10661[10574..11430],12812[12779..12823],136[119..143],21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
median,A,mixed,cold,20,3,556419[554210..563442],14184[12162..21181],241598[241472..241851],590[550..825],21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
median,A,mixed,list,0,3,20[20..21],20[20..21],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,A,mixed,list,1,3,1083[1075..1114],29[26..52],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,A,mixed,list,20,3,20157[20128..20197],62[61..137],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,A,mixed,middle_edit,0,3,10797[10414..11302],10795[10414..11300],58[58..59],57[56..58],17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
median,A,mixed,middle_edit,1,3,31615[31168..31980],11541[11146..11703],12792[12776..12890],142[136..213],17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
median,A,mixed,middle_edit,20,3,395453[395344..395568],13871[13844..13872],241526[241284..241745],583[508..589],17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
median,A,mixed,mtimes,0,3,4110[3980..4131],4109[3979..4130],88[72..94],87[71..93],16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
median,A,mixed,mtimes,1,3,22248[22137..22379],4233[4143..4318],12887[12771..13178],205[155..207],16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
median,A,mixed,mtimes,20,3,346618[346189..346639],5463[4919..5508],241392[241136..241478],584[397..592],16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
median,A,mixed,one_large,0,3,2433[2409..2851],2430[2407..2819],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,A,mixed,one_large,1,3,4695[4552..5065],2584[2440..2949],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,A,mixed,one_large,20,3,43196[43151..72748],3074[2989..32456],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,A,mixed,one_small,0,3,23[22..47],23[22..47],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,A,mixed,one_small,1,3,2157[2150..2218],38[34..106],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,A,mixed,one_small,20,3,40269[40253..40298],101[95..130],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,A,mixed,small_edit,0,3,4138[4025..4169],4137[4024..4167],55[53..56],55[53..55],17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
median,A,mixed,small_edit,1,3,24448[24301..24659],4353[4182..4397],12839[12832..12893],139[138..216],17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
median,A,mixed,small_edit,20,3,387277[386677..387463],5696[5236..5772],241493[241326..241597],545[438..607],17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
median,A,mixed,unchanged,0,3,4166[4108..4333],4164[4107..4332],50[49..66],49[48..65],16,0,0,0,0,0,0,11,0,0,0,0,0,0
median,A,mixed,unchanged,1,3,21210[21133..21377],4341[4235..4475],11727[11721..11731],110[101..115],16,0,0,0,0,0,0,11,0,0,0,0,0,0
median,A,mixed,unchanged,20,3,326850[326778..326872],5592[5536..5664],221325[221304..221431],476[450..536],16,0,0,0,0,0,0,11,0,0,0,0,0,0
median,A,mixed,whole,0,3,2476[2455..3003],2474[2453..3000],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,A,mixed,whole,1,3,9018[8791..9539],2658[2477..3190],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,A,mixed,whole,20,3,125066[124368..127590],4679[3832..7137],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,A,mixed-full,cold,0,3,1882659[1857978..1917558],1878773[1856632..1915611],8754[8068..8787],8751[8041..8784],8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
median,A,mixed-full,list,0,3,361[348..362],361[347..361],0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
median,A,mixed-full,middle_edit,0,3,585144[578597..588376],584957[578391..588341],7992[7865..8126],7990[7863..8123],6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
median,A,mixed-full,mtimes,0,3,578825[566954..584460],578796[566827..584273],7278[7179..7444],7275[7177..7441],6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
median,A,mixed-full,one_large,0,3,3586[3249..3637],3585[3248..3634],0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
median,A,mixed-full,one_small,0,3,383[381..394],383[381..394],0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
median,A,mixed-full,small_edit,0,3,570728[560863..576260],570684[560755..576246],7319[7261..7354],7316[7259..7352],6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
median,A,mixed-full,unchanged,0,3,571699[559223..623543],571501[559177..623516],7572[7477..7643],7570[7474..7640],6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
median,A,mixed-full,whole,0,3,741924[727898..749891],741909[727607..749847],0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
median,A,small,cold,0,3,1191[1129..1202],1154[1129..1202],146[144..185],145[145..185],161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
median,A,small,cold,1,3,216753[216080..217712],2825[2376..3298],87564[87272..87584],694[587..871],161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
median,A,small,cold,20,3,4067271[4065006..4069560],10113[9268..11713],1651184[1650250..1651287],3600[3525..3979],161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
median,A,small,list,0,3,9,9[9..10],0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
median,A,small,list,1,3,1079[1076..1079],17[17..20],0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
median,A,small,list,20,3,20178[20174..20195],70[69..76],0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
median,A,small,mtimes,0,3,367[337..537],368[337..414],138[128..328],138[128..204],121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
median,A,small,mtimes,1,3,130457[129914..130472],1239[1000..1543],87627[87241..87717],772[581..1005],121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
median,A,small,mtimes,20,3,2456202[2455763..2457144],5958[5538..6333],1650801[1650596..1651517],3903[3705..4092],121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
median,A,small,one_small,0,3,11[10..11],11,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
median,A,small,one_small,1,3,2143[2105..2154],31[23..32],0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
median,A,small,one_small,20,3,40249[40242..40269],108[105..120],0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
median,A,small,small_edit,0,3,399[392..421],399[392..421],142[133..142],142[134..142],122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
median,A,small,small_edit,1,3,132571[132128..132854],1303[1045..1710],87540[87250..87570],741[563..898],122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
median,A,small,small_edit,20,3,2496564[2494175..2497861],6098[4793..6731],1650988[1648688..1651630],3902[2717..4342],122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
median,A,small,unchanged,0,3,376[374..381],376[374..381],144[132..150],144[133..150],121,0,0,0,0,0,0,81,0,0,0,0,0,0
median,A,small,unchanged,1,3,129415[128883..129783],1174[1005..1780],86486[86160..86849],646[572..1140],121,0,0,0,0,0,0,81,0,0,0,0,0,0
median,A,small,unchanged,20,3,2435549[2432663..2436044],5626[4632..5670],1630328[1627778..1630351],3580[2897..3710],121,0,0,0,0,0,0,81,0,0,0,0,0,0
median,A,small,whole,0,3,118[113..131],119[113..131],0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
median,A,small,whole,1,3,43933[43784..44004],460[371..656],0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
median,A,small,whole,20,3,826036[825814..826305],2418[2287..2641],0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
median,A,small-full,cold,0,3,597629[583459..616758],597589[583294..616694],80809[73470..83906],80805[73393..83902],80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
median,A,small-full,list,0,3,2260[2259..2263],2259[2258..2262],0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
median,A,small-full,mtimes,0,3,217707[207608..219947],217705[207267..219740],69566[62357..70564],69562[62353..70469],60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
median,A,small-full,one_small,0,3,2336[2296..2473],2335[2296..2472],0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
median,A,small-full,small_edit,0,3,222593[219060..225263],222476[218931..225223],71462[70399..72967],71441[70396..72934],60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
median,A,small-full,unchanged,0,3,233660[226946..242195],233658[226944..242192],80949[74172..83054],80944[74167..83051],60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
median,A,small-full,whole,0,3,85462[80295..87174],85460[80200..87171],0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
median,B-dir,mixed,cold,0,3,16462[16167..19062],16462[16150..19062],6221[6142..7718],6219[6141..7716],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-dir,mixed,cold,1,3,61512[61331..62545],16922[16694..17977],35394[35332..35996],6627[6540..7447],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-dir,mixed,cold,20,3,864572[862701..865758],21332[19469..22869],550729[550215..551351],8718[8201..9437],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-dir,mixed,list,0,3,20[20..21],21[20..21],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-dir,mixed,list,1,3,1093[1084..1119],35[26..57],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-dir,mixed,list,20,3,20125[20124..20164],60[60..61],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-dir,mixed,middle_edit,0,3,17375[16823..18013],17374[16821..18011],6523[6285..6985],6521[6283..6983],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-dir,mixed,middle_edit,1,3,52793[52289..52928],17915[17381..18142],34070[34042..34531],6555[6544..7146],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-dir,mixed,middle_edit,20,3,684538[684093..685378],21855[21655..22430],531024[530063..531464],8797[8220..9023],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-dir,mixed,mtimes,0,3,8881[8367..9218],8879[8367..9216],4844[4484..5168],4843[4483..5167],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,mtimes,1,3,41190[40833..41356],9477[9008..9544],31770[31616..32032],5358[5071..5444],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,mtimes,20,3,613486[613253..613831],11078[10571..11738],508570[508351..508582],6295[6218..6834],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,one_large,0,3,2539[2427..2917],2537[2425..2915],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_large,1,3,5701[5590..6231],2530[2415..2992],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_large,20,3,63396[63265..63632],3076[3074..3383],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_small,0,3,25[21..52],25[22..53],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_small,1,3,2152[2150..2157],35[35..39],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed,one_small,20,3,40307[40214..40349],96[86..112],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed,small_edit,0,3,8935[8447..9395],8934[8447..9389],4845[4458..5247],4843[4456..5247],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,small_edit,1,3,43204[43014..43803],9385[9140..9737],31631[31409..32213],5211[4992..5544],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,small_edit,20,3,653965[653873..654033],11545[11165..11623],508539[508314..508888],6612[6593..6774],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-dir,mixed,unchanged,0,3,4080[4010..4102],4078[4009..4100],32[31..32],31[30..31],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-dir,mixed,unchanged,1,3,18023[17894..18192],4251[4186..4424],8605[8481..8611],121[71..126],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-dir,mixed,unchanged,20,3,266432[266222..266613],5404[5302..5468],160910[160894..161253],360[355..376],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-dir,mixed,whole,0,3,2606[2484..3201],2604[2483..3159],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-dir,mixed,whole,1,3,10060[9859..10389],2667[2464..3004],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-dir,mixed,whole,20,3,145106[144780..145340],4496[4297..4780],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,cold,0,3,2600778[2563246..2695112],2597901[2561595..2694196],827250[825266..834367],827235[824544..834276],6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
median,B-dir,mixed-full,list,0,3,302[286..315],302[286..314],0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,middle_edit,0,3,1211793[1197540..1267224],1211645[1197341..1267062],551595[534163..568676],551551[533984..568538],4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
median,B-dir,mixed-full,mtimes,0,3,1192852[1184533..1254048],1192796[1184348..1253909],541781[531648..566873],541728[531643..566747],4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
median,B-dir,mixed-full,one_large,0,3,3268[3226..3537],3266[3224..3536],0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,one_small,0,3,315[301..326],315[301..326],0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
median,B-dir,mixed-full,small_edit,0,3,1231905[1188581..1244915],1231823[1188350..1244797],543811[533069..559892],543768[533064..559831],4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
median,B-dir,mixed-full,unchanged,0,3,702572[656733..706343],702553[656708..706288],4453[4311..4615],4450[4309..4612],4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
median,B-dir,mixed-full,whole,0,3,438144[432917..480733],438131[432906..480671],0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
median,B-dir,small,cold,0,3,1443[1428..1508],1443[1428..1508],445[420..469],445[420..469],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,B-dir,small,cold,1,3,223685[222371..225392],3244[2496..4218],94527[93912..94841],1191[867..1576],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,B-dir,small,cold,20,3,4187557[4185820..4191399],11196[10172..13589],1771897[1771566..1772460],4747[4597..5188],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,B-dir,small,list,0,3,8,8[8..9],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,B-dir,small,list,1,3,1074[1073..1079],15[15..20],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,B-dir,small,list,20,3,20191[20115..20260],72[55..93],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,B-dir,small,mtimes,0,3,563[538..576],563[538..577],346[323..358],346[323..358],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,B-dir,small,mtimes,1,3,134828[134800..136166],1320[1282..2421],92007[92002..93225],900[840..1786],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,B-dir,small,mtimes,20,3,2536957[2536131..2537464],6285[6233..6746],1731744[1731186..1732142],4462[4351..4799],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,B-dir,small,one_small,0,3,9,9[9..10],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,B-dir,small,one_small,1,3,2156[2137..2156],38[20..44],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,B-dir,small,one_small,20,3,40265[40171..40367],114[51..117],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,B-dir,small,small_edit,0,3,687[659..703],688[660..704],430[405..440],430[404..440],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,B-dir,small,small_edit,1,3,138157[137861..138628],1380[1372..2028],93160[92922..93536],896[892..1380],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,B-dir,small,small_edit,20,3,2596810[2596441..2598680],6475[6260..7266],1751814[1751322..1752749],4543[4455..5062],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,B-dir,small,unchanged,0,3,320[314..324],321[314..324],68[66..78],67[66..79],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,B-dir,small,unchanged,1,3,88777[88565..88980],787[759..1160],45930[45757..45987],341[294..541],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,B-dir,small,unchanged,20,3,1670346[1669851..1671234],3536[3454..3980],865158[864836..865944],1720[1713..2002],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,B-dir,small,whole,0,3,61[58..62],61[59..63],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,B-dir,small,whole,1,3,43714[43596..44169],302[248..621],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,B-dir,small,whole,20,3,825402[824620..825471],1778[1324..1821],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,B-dir,small-full,cold,0,3,714777[707717..747484],714635[707539..746779],204281[196412..210044],204224[196408..209825],60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
median,B-dir,small-full,list,0,3,1815[1801..1901],1813[1800..1899],0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
median,B-dir,small-full,mtimes,0,3,316291[306017..318337],315887[305909..318215],169482[161855..169613],169101[161852..169488],40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
median,B-dir,small-full,one_small,0,3,1813[1806..1910],1811[1805..1909],0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
median,B-dir,small-full,small_edit,0,3,316589[297114..320149],316503[297111..320080],170581[162239..171381],170519[162237..171292],40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
median,B-dir,small-full,unchanged,0,3,190571[186742..193228],190359[186571..193065],40080[39845..41638],39991[39842..41635],40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
median,B-dir,small-full,whole,0,3,79198[78960..83210],79195[78875..83208],0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
median,B-prefix,mixed,cold,0,3,16729[16301..17218],16728[16262..17167],6283[6207..6496],6282[6167..6444],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-prefix,mixed,cold,1,3,62620[61215..62978],18174[16878..18590],35863[35061..35930],7255[6543..7411],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-prefix,mixed,cold,20,3,865109[864504..865997],22052[21338..22514],551260[551238..551685],9221[9095..9525],28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
median,B-prefix,mixed,list,0,3,20[19..20],20[19..20],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed,list,1,3,1092[1079..1096],35[29..37],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed,list,20,3,20144[20140..20168],61[60..63],0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed,middle_edit,0,3,17129[16984..17322],17119[16983..17320],6314[6288..6525],6312[6286..6523],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-prefix,mixed,middle_edit,1,3,53454[52488..54371],18540[17578..19435],34724[34221..34830],7210[6705..7316],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-prefix,mixed,middle_edit,20,3,684618[684116..684842],21675[21672..22183],530911[530244..530967],8712[8342..8761],24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
median,B-prefix,mixed,mtimes,0,3,9040[8395..9120],9040[8394..9119],5004[4491..5088],5002[4490..5086],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,mtimes,1,3,41442[40921..41511],9646[9009..9680],32019[31597..32139],5562[4995..5574],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,mtimes,20,3,612992[612894..614337],10630[10409..11736],508242[508083..508980],6299[6132..6779],23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,one_large,0,3,2477[2401..2515],2467[2399..2476],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_large,1,3,5739[5692..5893],2564[2464..2723],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_large,20,3,63393[63339..63674],3083[3052..3489],0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_small,0,3,24[22..46],24[22..46],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_small,1,3,2153[2150..2156],38[38..40],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed,one_small,20,3,40232[40206..40282],96[84..112],0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed,small_edit,0,3,9239[8571..9297],9233[8565..9290],5131[4546..5153],5126[4544..5152],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,small_edit,1,3,43486[43318..43644],9663[9270..9821],31944[31895..32074],5515[5245..5621],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,small_edit,20,3,653737[653536..654766],11241[11021..11910],508636[508545..508909],6716[6601..6758],24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
median,B-prefix,mixed,unchanged,0,3,4093[4072..4100],4092[4072..4098],32[31..32],31[31..32],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-prefix,mixed,unchanged,1,3,17925[17903..18144],4202[4190..4466],8543[8509..8560],100[72..177],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-prefix,mixed,unchanged,20,3,266500[266407..266504],5379[5333..5481],161008[160965..161078],335[332..357],12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
median,B-prefix,mixed,whole,0,3,2466[2444..2530],2464[2442..2528],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-prefix,mixed,whole,1,3,10112[9829..10375],2703[2446..2957],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-prefix,mixed,whole,20,3,144964[144820..145518],4385[4337..4870],0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,cold,0,3,2682621[2640698..2831164],2680889[2638099..2827365],846894[819697..852779],846295[819597..852678],6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
median,B-prefix,mixed-full,list,0,3,301[293..313],300[292..312],0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,middle_edit,0,3,1250666[1212841..1301545],1250504[1212790..1301496],558767[546747..567075],558741[546700..567035],4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
median,B-prefix,mixed-full,mtimes,0,3,1213808[1211984..1240538],1213766[1211937..1240425],547860[547804..561495],547840[547782..561408],4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
median,B-prefix,mixed-full,one_large,0,3,3678[3577..3751],3676[3575..3749],0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,one_small,0,3,316[310..329],316[310..329],0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
median,B-prefix,mixed-full,small_edit,0,3,1217772[1204189..1234235],1217590[1204172..1234128],548627[547566..559421],548622[547388..559329],4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
median,B-prefix,mixed-full,unchanged,0,3,677128[656959..694332],676976[656943..694315],4880[4794..4978],4877[4791..4975],4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
median,B-prefix,mixed-full,whole,0,3,500023[479607..514253],499913[479602..514240],0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
median,B-prefix,small,cold,0,3,1435[1434..1442],1436[1435..1442],449[448..458],449[447..458],195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
median,B-prefix,small,cold,1,3,298777[298318..300236],3058[2869..4797],169864[169674..171103],1338[1236..2623],195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
median,B-prefix,small,cold,20,3,5615603[5615516..5620890],13624[13273..16625],3201269[3200038..3201924],7850[7244..8319],195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
median,B-prefix,small,list,0,3,9,9[9..10],0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
median,B-prefix,small,list,1,3,1075[1070..1080],16[16..17],0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
median,B-prefix,small,list,20,3,20189[20129..20227],70[57..74],0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
median,B-prefix,small,mtimes,0,3,591[583..601],591[583..601],376[375..392],376[376..391],155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
median,B-prefix,small,mtimes,1,3,209498[209329..210848],1681[1664..3646],166652[166525..167764],1263[1239..2802],155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
median,B-prefix,small,mtimes,20,3,3947008[3946405..3947777],9873[9748..10154],3141747[3141546..3142166],7897[7816..8162],155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
median,B-prefix,small,one_small,0,3,12[10..15],12[11..15],0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
median,B-prefix,small,one_small,1,3,2142[2140..2144],22[21..31],0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
median,B-prefix,small,one_small,20,3,40235[40200..40237],110[91..114],0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
median,B-prefix,small,small_edit,0,3,653[644..816],653[645..706],403[389..569],403[389..458],156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
median,B-prefix,small,small_edit,1,3,211791[211303..215308],1763[1733..6131],166763[166396..169061],1282[1270..4746],156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
median,B-prefix,small,small_edit,20,3,3987962[3987551..3988190],9919[9906..10682],3141906[3141865..3142190],7833[7756..8379],156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
median,B-prefix,small,unchanged,0,3,301[294..320],301[294..320],67[66..68],66[66..67],83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
median,B-prefix,small,unchanged,1,3,89767[89693..90330],748[710..1720],46932[46881..47464],308[283..1132],83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
median,B-prefix,small,unchanged,20,3,1691662[1691229..1691700],4056[3934..4212],886338[885643..886484],2061[2016..2218],83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
median,B-prefix,small,whole,0,3,109[106..113],109[106..114],0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
median,B-prefix,small,whole,1,3,43768[43766..43895],339[332..576],0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
median,B-prefix,small,whole,20,3,825724[825588..825904],2274[2236..2478],0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
median,B-prefix,small-full,cold,0,3,716490[713843..728594],716147[712368..728419],207226[204788..208476],207140[204532..208302],60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
median,B-prefix,small-full,list,0,3,1823[1798..1829],1822[1797..1827],0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
median,B-prefix,small-full,mtimes,0,3,310803[308283..326294],310728[308280..326291],166429[165983..178547],166352[165978..178543],40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
median,B-prefix,small-full,one_small,0,3,1870[1806..1873],1869[1805..1872],0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
median,B-prefix,small-full,small_edit,0,3,319740[318590..324072],319737[318588..324026],173576[172184..175092],173572[172181..175045],40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
median,B-prefix,small-full,unchanged,0,3,190668[190632..194051],190666[190630..194023],40880[40786..42542],40878[40783..42513],40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
median,B-prefix,small-full,whole,0,3,69862[68312..70177],69861[68215..70174],0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
median,H-dir,mixed,cold,0,3,10669[10103..10674],10634[10102..10674],93[82..120],92[82..119],25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
median,H-dir,mixed,cold,1,3,48351[48344..48575],11296[11200..11572],21478[21395..21582],321[212..341],25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
median,H-dir,mixed,cold,20,3,716453[715814..716752],13785[13226..14203],402508[402371..402590],989[940..995],25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
median,H-dir,mixed,list,0,3,19[18..21],19[18..22],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,H-dir,mixed,list,1,3,1085[1084..1085],26[26..31],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,H-dir,mixed,list,20,3,20121[20121..20126],60[59..62],0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
median,H-dir,mixed,middle_edit,0,3,10849[10712..11351],10847[10711..11349],89[84..92],88[83..91],21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
median,H-dir,mixed,middle_edit,1,3,39646[39632..40285],11136[11063..11593],21487[21482..21692],343[315..425],21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
median,H-dir,mixed,middle_edit,20,3,556198[556193..560192],14290[14096..17868],402526[402405..403000],978[918..1064],21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
median,H-dir,mixed,mtimes,0,3,4134[4118..4180],4133[4116..4180],108[104..112],108[104..111],20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
median,H-dir,mixed,mtimes,1,3,30907[30816..31139],4490[4417..4504],21549[21464..21595],408[343..431],20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
median,H-dir,mixed,mtimes,20,3,507713[507236..508474],5619[5195..7008],402484[402283..402779],1026[942..1122],20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
median,H-dir,mixed,one_large,0,3,2576[2489..2725],2574[2487..2723],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_large,1,3,4926[4870..5024],2806[2742..2905],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_large,20,3,43268[43203..43878],3131[3077..3742],0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_small,0,3,23[22..24],23[22..24],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_small,1,3,2161[2113..2248],39[38..56],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed,one_small,20,3,40295[40216..40357],94[92..99],0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed,small_edit,0,3,4185[4132..4205],4184[4131..4204],89[89..90],89,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
median,H-dir,mixed,small_edit,1,3,33042[33004..33107],4463[4425..4497],21470[21374..21562],284[236..323],21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
median,H-dir,mixed,small_edit,20,3,547819[547629..549165],5415[5404..7587],402633[402520..402819],982[893..1338],21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
median,H-dir,mixed,unchanged,0,3,4087[4082..4287],4085[4080..4285],29[28..29],28[27..29],10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
median,H-dir,mixed,unchanged,1,3,15841[15829..16091],4229[4173..4425],6424[6389..6516],64[57..157],10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
median,H-dir,mixed,unchanged,20,3,226183[226080..226852],5329[5302..6239],120685[120630..120704],269[268..301],10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
median,H-dir,mixed,whole,0,3,2705[2520..2766],2704[2518..2764],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,H-dir,mixed,whole,1,3,9253[9176..9397],2862[2812..3058],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,H-dir,mixed,whole,20,3,125563[125110..125678],4888[4719..5053],0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,cold,0,3,1929817[1857168..1930683],1928396[1855423..1928774],20716[19601..21167],20713[19272..21163],6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
median,H-dir,mixed-full,list,0,3,308[291..315],308[291..315],0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,middle_edit,0,3,591661[582444..602894],591645[582404..602825],18363[17919..18769],18361[17917..18765],4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
median,H-dir,mixed-full,mtimes,0,3,583520[574366..593945],583495[574352..593747],17503[17369..18193],17501[17367..18190],4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
median,H-dir,mixed-full,one_large,0,3,3514[3360..3652],3512[3358..3650],0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,one_small,0,3,331[302..336],331[302..336],0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
median,H-dir,mixed-full,small_edit,0,3,581722[580565..592238],581716[580550..592046],17928[17891..17980],17926[17889..17978],4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
median,H-dir,mixed-full,unchanged,0,3,566379[559836..575611],566372[559810..575424],4221[4159..4237],4218[4156..4234],4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
median,H-dir,mixed-full,whole,0,3,713832[688643..735040],713750[688394..734933],0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
median,H-dir,small,cold,0,3,1407[1394..1408],1407[1395..1408],417[400..465],416[395..465],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,H-dir,small,cold,1,3,223144[222901..224863],2864[2503..4177],94203[94190..95439],1074[868..1924],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,H-dir,small,cold,20,3,4191335[4189934..4191710],12963[12814..13709],1773164[1772781..1773392],5392[5008..5425],125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
median,H-dir,small,list,0,3,8,9[8..9],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,H-dir,small,list,1,3,1074[1068..1075],14[14..17],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,H-dir,small,list,20,3,20149[20147..20155],81[73..88],0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
median,H-dir,small,mtimes,0,3,572[536..587],572[536..588],357[326..366],358[326..365],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,H-dir,small,mtimes,1,3,134788[134639..136027],1279[1213..2296],91975[91906..92852],845[801..1674],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,H-dir,small,mtimes,20,3,2538180[2536490..2538768],6670[6397..7352],1732584[1730799..1733038],4721[4431..5314],85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
median,H-dir,small,one_small,0,3,9,9[9..10],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,H-dir,small,one_small,1,3,2142[2142..2154],24[19..44],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,H-dir,small,one_small,20,3,40291[40226..40348],114[95..164],0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
median,H-dir,small,small_edit,0,3,674[663..839],674[663..725],410[395..593],410[395..478],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,H-dir,small,small_edit,1,3,138120[137855..139003],1372[1296..2350],93135[92918..93791],887[845..1589],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,H-dir,small,small_edit,20,3,2598523[2598273..2599994],7345[6980..7585],1752755[1752679..1753569],5120[4930..5354],86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
median,H-dir,small,unchanged,0,3,302[301..317],302[301..317],65[61..65],65[62..66],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,H-dir,small,unchanged,1,3,88729[88610..88751],748[715..1004],45888[45822..45927],290[284..453],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,H-dir,small,unchanged,20,3,1671715[1670627..1672522],3884[3849..4034],865773[864978..866192],1920[1760..2033],82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
median,H-dir,small,whole,0,3,59[57..64],59[57..64],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,H-dir,small,whole,1,3,43751[43618..43923],272[254..425],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,H-dir,small,whole,20,3,825450[825331..825702],1803[1803..1904],0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
median,H-dir,small-full,cold,0,3,719420[718578..726573],718561[716678..726055],202283[199980..203847],202082[199976..203643],60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
median,H-dir,small-full,list,0,3,1820[1776..1823],1818[1774..1822],0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
median,H-dir,small-full,mtimes,0,3,319276[314978..326654],319266[314897..326227],171334[168070..175340],171331[168066..174911],40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
median,H-dir,small-full,one_small,0,3,1830[1777..1851],1830[1776..1850],0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
median,H-dir,small-full,small_edit,0,3,317659[315397..322108],317534[314960..322105],170193[168096..170804],170189[167945..170802],40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
median,H-dir,small-full,unchanged,0,3,190928[189054..193094],190926[189052..193092],40384[40130..40582],40380[40127..40578],40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
median,H-dir,small-full,whole,0,3,78877[78537..80085],78875[78535..79992],0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
median,P,mixed,cold,0,3,16591[16455..27579],16591[16455..27578],6379[6292..7187],6377[6290..7186],22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
median,P,mixed,cold,1,3,56225[55906..56354],17014[16831..17221],29834[29807..29905],6569[6549..6637],22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
median,P,mixed,cold,20,3,764201[761765..767699],21498[18818..24928],450549[449529..451775],8882[7815..10180],22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
median,P,mixed,list,0,3,20,21[20..21],0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
median,P,mixed,list,1,3,1093[1085..1142],35[28..53],0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
median,P,mixed,list,20,3,20118[20109..20161],54[47..101],0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
median,P,mixed,middle_edit,0,3,16757[16482..18251],16756[16482..18249],6204[6053..6247],6202[6052..6246],18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
median,P,mixed,middle_edit,1,3,46557[46102..47558],18070[17538..19042],28076[27889..28325],6963[6739..7220],18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
median,P,mixed,middle_edit,20,3,564582[563773..573511],22244[21399..29540],410294[409782..414219],8398[7914..12801],18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
median,P,mixed,mtimes,0,3,8526[8472..8632],8525[8469..8632],4568[4474..4599],4566[4472..4597],17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
median,P,mixed,mtimes,1,3,34344[33971..34391],9008[8650..9032],24961[24760..25034],4903[4704..4957],17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
median,P,mixed,mtimes,20,3,492859[492238..493886],11345[10141..12028],387630[387402..388239],6200[5879..6688],17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
median,P,mixed,one_large,0,3,2623[2525..2876],2621[2522..2875],0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
median,P,mixed,one_large,1,3,5735[5711..5740],2562[2532..2571],0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
median,P,mixed,one_large,20,3,63423[63115..66108],3134[2937..5929],0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
median,P,mixed,one_small,0,3,24[21..27],24[21..27],0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
median,P,mixed,one_small,1,3,2153[2153..2367],36[35..55],0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
median,P,mixed,one_small,20,3,40255[40184..40286],112[60..143],0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
median,P,mixed,small_edit,0,3,9014[8904..9021],9007[8903..9015],4887[4795..4966],4885[4794..4965],18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
median,P,mixed,small_edit,1,3,37896[37790..38246],9241[9120..9628],26280[26134..26576],5118[4913..5445],18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
median,P,mixed,small_edit,20,3,553862[552825..553930],11682[10754..11695],408244[407610..408350],6561[6060..6647],18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
median,P,mixed,unchanged,0,3,8970[8899..9236],8961[8897..9235],4928[4799..5000],4918[4797..4999],17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
median,P,mixed,unchanged,1,3,33631[33468..33683],9304[9060..9394],24293[23888..24296],5208[4787..5286],17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
median,P,mixed,unchanged,20,3,473122[473004..473173],11139[10944..11617],367552[367348..367651],5966[5867..6464],17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
median,P,mixed,whole,0,3,2716[2608..4878],2698[2607..4877],0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
median,P,mixed,whole,1,3,10179[10109..10189],2761[2695..2762],0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
median,P,mixed,whole,20,3,144602[143547..146070],4129[3089..5516],0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
median,P,mixed-full,cold,0,3,2598408[2595946..2695164],2597091[2594589..2692622],807011[783104..833803],806971[782763..833382],6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
median,P,mixed-full,list,0,3,297[292..298],296[292..298],0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
median,P,mixed-full,middle_edit,0,3,1211881[1170148..1222355],1211776[1170110..1222317],535983[503552..546543],535958[503537..546450],4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
median,P,mixed-full,mtimes,0,3,1201047[1171893..1203336],1200928[1171384..1203307],531755[503652..546166],531749[503565..546059],4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
median,P,mixed-full,one_large,0,3,3324[3065..3514],3322[3062..3513],0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
median,P,mixed-full,one_small,0,3,296[296..336],296[296..336],0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
median,P,mixed-full,small_edit,0,3,1201775[1172972..1206022],1201589[1172603..1205990],532626[506627..549326],532598[506487..549164],4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
median,P,mixed-full,unchanged,0,3,1196975[1177706..1217685],1196882[1177408..1217526],533366[505356..546527],533234[505173..546437],4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
median,P,mixed-full,whole,0,3,447704[436012..459285],447700[436008..458956],0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
median,P,small,cold,0,3,1417[1342..1534],1418[1342..1531],440[406..502],439[405..502],123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
median,P,small,cold,1,3,220486[220227..220818],3281[2966..3868],91186[91016..91448],1077[1036..1610],123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
median,P,small,cold,20,3,4128752[4128317..4129552],11807[11271..13014],1712190[1711808..1712312],4809[4552..5092],123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
median,P,small,list,0,3,8[8..9],9[8..10],0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
median,P,small,list,1,3,1086[1074..1087],28[14..35],0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
median,P,small,list,20,3,20165[20132..20174],70[66..76],0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
median,P,small,mtimes,0,3,611[553..697],611[554..662],389[331..396],388[331..396],83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
median,P,small,mtimes,1,3,132812[132563..133676],1454[1297..2201],89964[89781..90538],1004[870..1561],83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
median,P,small,mtimes,20,3,2497946[2496317..2498015],6626[6243..7328],1692535[1691244..1692865],4682[4390..5267],83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
median,P,small,one_small,0,3,9,9,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
median,P,small,one_small,1,3,2168[2148..2175],49[23..56],0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
median,P,small,one_small,20,3,40288[40249..40289],117[112..126],0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
median,P,small,small_edit,0,3,695[671..699],695[671..699],440[393..444],440[393..443],84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
median,P,small,small_edit,1,3,135924[135884..136960],1504[1380..2486],90966[90933..91728],968[907..1801],84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
median,P,small,small_edit,20,3,2558277[2557677..2558805],6902[6643..7129],1712618[1711891..1712708],4828[4643..5073],84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
median,P,small,unchanged,0,3,641[613..653],641[613..653],394[367..404],394[367..404],83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
median,P,small,unchanged,1,3,131787[131678..133287],1488[1463..2697],88969[88861..90203],998[983..2044],83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
median,P,small,unchanged,20,3,2477201[2476208..2478332],6452[6134..7225],1671777[1671304..1672945],4536[4451..5274],83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
median,P,small,whole,0,3,53[50..58],53[50..58],0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
median,P,small,whole,1,3,43763[43716..43950],378[265..427],0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
median,P,small,whole,20,3,825110[824841..825378],1684[1549..1778],0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
median,P,small-full,cold,0,3,700185[682229..727956],700052[682200..727716],180757[173945..185441],180721[173942..185437],60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
median,P,small-full,list,0,3,1808[1800..1863],1807[1799..1861],0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
median,P,small-full,mtimes,0,3,290982[275471..313367],290704[275468..313364],143341[135333..159107],143337[135331..159103],40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
median,P,small-full,one_small,0,3,1867[1779..2006],1866[1770..2005],0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
median,P,small-full,small_edit,0,3,288205[284066..312373],287918[284063..312321],141891[141276..157443],141888[141273..157389],40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
median,P,small-full,unchanged,0,3,300168[296367..312391],300166[296365..312379],148472[147599..157285],148470[147596..157280],40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
median,P,small-full,whole,0,3,37128[36833..39328],37125[36832..39325],0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
```

</details>

<details>
<summary>Raw output from all 960 measured repetitions</summary>

```text
start scale=0.002 full_zero=true load1=37.75
record,layout,tree,op,latency_ms,rep,wall_us,cpu_us,commit_wall_us,commit_cpu_us,head,get,range,put,get_B,range_B,put_B,commit_head,commit_get,commit_range,commit_put,commit_get_B,commit_range_B,commit_put_B
raw,P,small,cold,0,1,1534,1531,502,502,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,0,1,58,58,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,0,1,9,9,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,0,1,9,10,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,0,1,613,613,367,367,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,0,1,671,671,393,393,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,0,1,553,554,331,331,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,0,1,1129,1129,144,145,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,0,1,118,119,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,0,1,11,11,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,0,1,9,9,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,0,1,374,374,144,144,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,0,1,421,421,142,142,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,0,1,337,337,128,128,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,0,1,1428,1428,420,420,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,0,1,58,59,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,0,1,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,0,1,8,9,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,0,1,314,314,68,67,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,0,1,659,660,405,404,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,0,1,538,538,323,323,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,0,1,1435,1436,458,458,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,0,1,113,114,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,0,1,12,12,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,0,1,9,9,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,0,1,301,301,67,66,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,0,1,653,653,403,403,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,0,1,583,583,375,376,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,0,1,1407,1407,400,395,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,0,1,64,64,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,0,1,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,0,1,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,0,1,302,302,61,62,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,0,1,674,674,410,410,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,0,1,536,536,326,326,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,1,1,220486,3281,91186,1077,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,1,1,43763,378,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,1,1,2175,56,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,1,1,1087,28,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,1,1,131787,1488,88969,983,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,1,1,135924,1504,90966,968,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,1,1,132812,1454,89964,1004,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,1,1,216753,2825,87584,694,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,1,1,43933,460,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,1,1,2154,31,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,1,1,1079,17,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,1,1,129415,1174,86486,646,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,1,1,132571,1303,87540,741,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,1,1,130457,1239,87627,772,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,1,1,223685,3244,94527,1191,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,1,1,43714,302,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,1,1,2156,38,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,1,1,1074,15,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,1,1,88777,787,45930,341,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,1,1,138157,1380,93160,896,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,1,1,134828,1282,92007,840,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,1,1,298777,2869,169864,1236,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,1,1,43766,332,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,1,1,2144,21,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,1,1,1080,16,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,1,1,89767,710,46932,283,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,1,1,211791,1733,166763,1282,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,1,1,209498,1664,166652,1239,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,1,1,223144,2503,94203,868,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,1,1,43751,254,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,1,1,2142,19,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,1,1,1075,14,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,1,1,88729,715,45888,284,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,1,1,138120,1296,93135,845,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,1,1,134788,1213,91975,801,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,20,1,4128317,11271,1711808,4552,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,20,1,824841,1549,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,20,1,40249,126,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,20,1,20132,66,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,20,1,2476208,6134,1671304,4451,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,20,1,2557677,6643,1711891,4643,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,20,1,2496317,6243,1691244,4390,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,20,1,4065006,9268,1650250,3525,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,20,1,825814,2287,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,20,1,40269,105,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,20,1,20174,69,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,20,1,2436044,5626,1630328,3580,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,20,1,2497861,6731,1651630,4342,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,20,1,2457144,6333,1651517,4092,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,20,1,4187557,11196,1771897,4747,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,20,1,825402,1778,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,20,1,40367,114,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,20,1,20115,55,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,20,1,1669851,3454,864836,1713,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,20,1,2596810,6260,1751814,4455,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,20,1,2536131,6233,1731186,4351,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,20,1,5615603,13273,3201269,7850,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,20,1,825588,2274,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,20,1,40235,110,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,20,1,20129,70,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,20,1,1691700,4212,886484,2218,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,20,1,3987551,10682,3141865,8379,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,20,1,3946405,10154,3141546,8162,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,20,1,4189934,12814,1772781,5008,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,20,1,825331,1803,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,20,1,40291,114,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,20,1,20147,73,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,20,1,1670627,3884,864978,1760,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,20,1,2598523,7345,1752755,5120,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,20,1,2536490,6397,1730799,4431,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,A,small,cold,0,2,1202,1202,185,185,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,0,2,131,131,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,0,2,11,11,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,0,2,9,10,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,0,2,381,381,132,133,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,0,2,399,399,142,142,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,0,2,367,368,138,138,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,0,2,1443,1443,445,445,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,0,2,61,61,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,0,2,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,0,2,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,0,2,320,321,66,66,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,0,2,687,688,440,440,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,0,2,563,563,346,346,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,0,2,1434,1435,448,447,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,0,2,106,106,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,0,2,15,15,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,0,2,9,9,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,0,2,320,320,68,67,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,0,2,644,645,389,389,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,0,2,591,591,376,376,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,0,2,1394,1395,417,416,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,0,2,59,59,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,0,2,9,10,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,0,2,8,9,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,0,2,317,317,65,65,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,0,2,839,725,593,478,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,0,2,587,588,366,365,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,0,2,1342,1342,406,405,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,0,2,53,53,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,0,2,9,9,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,0,2,8,8,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,0,2,641,641,404,404,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,0,2,699,699,440,440,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,0,2,697,662,389,388,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,1,2,216080,2376,87272,587,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,1,2,43784,371,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,1,2,2105,23,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,1,2,1076,17,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,1,2,128883,1005,86160,572,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,1,2,132128,1045,87250,563,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,1,2,129914,1000,87241,581,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,1,2,222371,2496,93912,867,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,1,2,43596,248,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,1,2,2137,20,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,1,2,1073,15,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,1,2,88565,759,45757,294,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,1,2,137861,1372,92922,892,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,1,2,134800,1320,92002,900,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,1,2,298318,3058,169674,1338,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,1,2,43768,339,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,1,2,2140,22,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,1,2,1075,16,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,1,2,89693,748,46881,308,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,1,2,211303,1763,166396,1270,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,1,2,209329,1681,166525,1263,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,1,2,222901,2864,94190,1074,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,1,2,43618,272,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,1,2,2142,24,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,1,2,1074,14,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,1,2,88610,748,45822,290,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,1,2,137855,1372,92918,887,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,1,2,134639,1279,91906,845,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,1,2,220227,2966,91016,1036,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,1,2,43716,265,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,1,2,2148,23,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,1,2,1074,14,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,1,2,131678,1463,88861,998,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,1,2,135884,1380,90933,907,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,1,2,132563,1297,89781,870,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,20,2,4069560,11713,1651287,3979,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,20,2,826305,2641,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,20,2,40249,120,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,20,2,20195,76,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,20,2,2435549,5670,1630351,3710,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,20,2,2496564,6098,1650988,3902,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,20,2,2456202,5958,1650801,3903,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,20,2,4191399,13589,1772460,5188,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,20,2,825471,1821,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,20,2,40265,117,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,20,2,20191,72,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,20,2,1671234,3980,865944,2002,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,20,2,2598680,7266,1752749,5062,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,20,2,2537464,6746,1732142,4799,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,20,2,5620890,16625,3201924,8319,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,20,2,825904,2478,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,20,2,40237,114,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,20,2,20189,74,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,20,2,1691662,4056,886338,2061,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,20,2,3987962,9919,3142190,7833,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,20,2,3947008,9873,3141747,7897,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,20,2,4191710,13709,1773164,5392,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,20,2,825702,1904,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,20,2,40348,164,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,20,2,20155,88,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,20,2,1672522,4034,866192,2033,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,20,2,2599994,7585,1753569,5354,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,20,2,2538768,7352,1733038,5314,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,20,2,4129552,13014,1712190,5092,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,20,2,825110,1778,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,20,2,40288,117,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,20,2,20174,76,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,20,2,2478332,7225,1672945,5274,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,20,2,2558277,7129,1712618,5073,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,20,2,2497946,7328,1692865,5267,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,B-dir,small,cold,0,3,1508,1508,469,469,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,0,3,62,63,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,0,3,9,10,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,0,3,8,8,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,0,3,324,324,78,79,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,0,3,703,704,430,430,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,0,3,576,577,358,358,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,0,3,1442,1442,449,449,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,0,3,109,109,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,0,3,10,11,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,0,3,9,10,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,0,3,294,294,66,66,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,0,3,816,706,569,458,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,0,3,601,601,392,391,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,0,3,1408,1408,465,465,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,0,3,57,57,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,0,3,9,9,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,0,3,8,9,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,0,3,301,301,65,66,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,0,3,663,663,395,395,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,0,3,572,572,357,358,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,0,3,1417,1418,440,439,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,0,3,50,50,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,0,3,9,9,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,0,3,8,9,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,0,3,653,653,394,394,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,0,3,695,695,444,443,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,0,3,611,611,396,396,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,0,3,1191,1154,146,145,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,0,3,113,113,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,0,3,10,11,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,0,3,9,9,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,0,3,376,376,150,150,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,0,3,392,392,133,134,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,0,3,537,414,328,204,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,1,3,225392,4218,94841,1576,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,1,3,44169,621,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,1,3,2156,44,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,1,3,1079,20,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,1,3,88980,1160,45987,541,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,1,3,138628,2028,93536,1380,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,1,3,136166,2421,93225,1786,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,1,3,300236,4797,171103,2623,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,1,3,43895,576,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,1,3,2142,31,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,1,3,1070,17,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,1,3,90330,1720,47464,1132,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,1,3,215308,6131,169061,4746,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,1,3,210848,3646,167764,2802,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,1,3,224863,4177,95439,1924,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,1,3,43923,425,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,1,3,2154,44,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,1,3,1068,17,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,1,3,88751,1004,45927,453,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,1,3,139003,2350,93791,1589,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,1,3,136027,2296,92852,1674,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,1,3,220818,3868,91448,1610,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,1,3,43950,427,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,1,3,2168,49,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,1,3,1086,35,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,1,3,133287,2697,90203,2044,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,1,3,136960,2486,91728,1801,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,1,3,133676,2201,90538,1561,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,1,3,217712,3298,87564,871,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,1,3,44004,656,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,1,3,2143,32,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,1,3,1079,20,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,1,3,129783,1780,86849,1140,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,1,3,132854,1710,87570,898,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,1,3,130472,1543,87717,1005,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,B-dir,small,cold,20,3,4185820,10172,1771566,4597,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,B-dir,small,whole,20,3,824620,1324,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,B-dir,small,one_small,20,3,40171,51,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,B-dir,small,list,20,3,20260,93,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,B-dir,small,unchanged,20,3,1670346,3536,865158,1720,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,B-dir,small,small_edit,20,3,2596441,6475,1751322,4543,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,B-dir,small,mtimes,20,3,2536957,6285,1731744,4462,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,B-prefix,small,cold,20,3,5615516,13624,3200038,7244,195,40,0,44,167377,0,198319,115,40,0,4,167377,0,30942
raw,B-prefix,small,whole,20,3,825724,2236,0,0,0,1,40,0,6242,167377,0,0,0,0,0,0,0,0
raw,B-prefix,small,one_small,20,3,40200,91,0,0,0,1,1,0,6242,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small,list,20,3,20227,57,0,0,0,1,0,0,6242,0,0,0,0,0,0,0,0,0
raw,B-prefix,small,unchanged,20,3,1691229,3934,885643,2016,83,1,0,0,6242,0,0,43,1,0,0,6242,0,0
raw,B-prefix,small,small_edit,20,3,3988190,9906,3141906,7756,156,40,0,2,167377,0,9302,115,40,0,1,167377,0,6242
raw,B-prefix,small,mtimes,20,3,3947777,9748,3142166,7816,155,40,0,1,167377,0,6242,115,40,0,1,167377,0,6242
raw,H-dir,small,cold,20,3,4191335,12963,1773392,5425,125,40,0,43,167377,0,339841,45,40,0,3,167377,0,172464
raw,H-dir,small,whole,20,3,825450,1803,0,0,0,1,40,0,5087,167377,0,0,0,0,0,0,0,0
raw,H-dir,small,one_small,20,3,40226,95,0,0,0,1,1,0,5087,3060,0,0,0,0,0,0,0,0
raw,H-dir,small,list,20,3,20149,81,0,0,0,1,0,0,5087,0,0,0,0,0,0,0,0,0
raw,H-dir,small,unchanged,20,3,1671715,3849,865773,1920,82,1,0,0,5087,0,0,42,1,0,0,5087,0,0
raw,H-dir,small,small_edit,20,3,2598273,6980,1752679,4930,86,40,0,3,167377,0,83247,45,40,0,2,167377,0,80187
raw,H-dir,small,mtimes,20,3,2538180,6670,1732584,4721,85,40,0,1,167377,0,5087,45,40,0,1,167377,0,5087
raw,P,small,cold,20,3,4128752,11807,1712312,4809,123,40,0,42,167377,0,339808,43,40,0,2,167377,0,172431
raw,P,small,whole,20,3,825378,1684,0,0,0,1,40,0,5054,167377,0,0,0,0,0,0,0,0
raw,P,small,one_small,20,3,40289,112,0,0,0,1,1,0,5054,3060,0,0,0,0,0,0,0,0
raw,P,small,list,20,3,20165,70,0,0,0,1,0,0,5054,0,0,0,0,0,0,0,0,0
raw,P,small,unchanged,20,3,2477201,6452,1671777,4536,83,40,0,0,167377,0,0,43,40,0,0,167377,0,0
raw,P,small,small_edit,20,3,2558805,6902,1712708,4828,84,40,0,3,167377,0,175491,43,40,0,2,167377,0,172431
raw,P,small,mtimes,20,3,2498015,6626,1692535,4682,83,40,0,1,167377,0,5054,43,40,0,1,167377,0,5054
raw,A,small,cold,20,3,4067271,10113,1651184,3600,161,0,0,41,0,0,173718,81,0,0,1,0,0,6341
raw,A,small,whole,20,3,826036,2418,0,0,0,1,40,0,6341,167377,0,0,0,0,0,0,0,0
raw,A,small,one_small,20,3,40242,108,0,0,0,1,1,0,6341,3060,0,0,0,0,0,0,0,0
raw,A,small,list,20,3,20178,70,0,0,0,1,0,0,6341,0,0,0,0,0,0,0,0,0
raw,A,small,unchanged,20,3,2432663,4632,1627778,2897,121,0,0,0,0,0,0,81,0,0,0,0,0,0
raw,A,small,small_edit,20,3,2494175,4793,1648688,2717,122,0,0,2,0,0,9401,81,0,0,1,0,0,6341
raw,A,small,mtimes,20,3,2455763,5538,1650596,3705,121,0,0,1,0,0,6341,81,0,0,1,0,0,6341
raw,P,mixed,cold,0,1,27579,27578,7187,7186,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,0,1,4878,4877,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,0,1,21,21,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,0,1,2876,2875,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,0,1,20,20,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,0,1,9236,9235,5000,4999,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,0,1,9014,9007,4966,4965,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,0,1,8472,8469,4568,4566,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,0,1,18251,18249,6247,6246,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,0,1,10014,10014,63,63,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,0,1,2476,2474,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,0,1,47,47,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,0,1,2433,2430,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,0,1,21,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,0,1,4333,4332,50,49,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,0,1,4025,4024,56,55,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,0,1,3980,3979,94,93,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,0,1,11302,11300,58,57,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,0,1,16167,16150,6221,6219,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,0,1,2606,2604,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,0,1,52,53,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,0,1,2539,2537,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,0,1,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,0,1,4010,4009,31,30,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,0,1,8447,8447,4458,4456,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,0,1,8367,8367,4484,4483,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,0,1,17375,17374,6523,6521,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,0,1,16301,16262,6207,6167,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,0,1,2530,2528,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,0,1,46,46,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,0,1,2477,2476,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,0,1,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,0,1,4072,4072,32,31,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,0,1,8571,8565,4546,4544,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,0,1,8395,8394,4491,4490,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,0,1,17129,17119,6288,6286,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,0,1,10103,10102,120,119,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,0,1,2520,2518,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,0,1,23,23,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,0,1,2489,2487,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,0,1,21,22,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,0,1,4287,4285,29,29,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,0,1,4132,4131,89,89,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,0,1,4118,4116,108,108,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,0,1,11351,11349,84,83,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,1,1,56225,17014,29807,6549,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,1,1,10189,2762,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,1,1,2367,55,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,1,1,5740,2562,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,1,1,1142,53,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,1,1,33468,9060,23888,4787,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,1,1,37896,9120,26134,4913,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,1,1,33971,8650,24760,4704,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,1,1,47558,19042,28325,7220,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,1,1,39146,10661,12779,143,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,1,1,9018,2658,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,1,1,2157,38,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,1,1,4695,2584,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,1,1,1075,29,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,1,1,21377,4475,11731,110,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,1,1,24301,4182,12839,138,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,1,1,22379,4143,13178,205,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,1,1,31980,11703,12792,142,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,1,1,61331,16694,35394,6627,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,1,1,10060,2667,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,1,1,2157,39,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,1,1,5701,2530,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,1,1,1119,57,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,1,1,18192,4424,8611,126,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,1,1,43014,9140,31409,4992,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,1,1,40833,9008,31616,5071,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,1,1,52793,17915,34042,6544,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,1,1,61215,16878,35061,6543,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,1,1,9829,2446,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,1,1,2150,40,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,1,1,5692,2464,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,1,1,1096,37,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,1,1,18144,4466,8560,177,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,1,1,43318,9270,31895,5245,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,1,1,40921,9009,31597,4995,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,1,1,54371,19435,34724,7210,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,1,1,48351,11296,21395,212,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,1,1,9176,2812,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,1,1,2248,56,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,1,1,4870,2742,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,1,1,1085,31,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,1,1,16091,4425,6516,157,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,1,1,33004,4425,21470,284,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,1,1,31139,4490,21595,408,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,1,1,40285,11593,21692,425,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,20,1,761765,18818,449529,7815,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,20,1,143547,3089,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,20,1,40184,60,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,20,1,63115,2937,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,20,1,20109,47,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,20,1,473122,11617,367651,6464,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,20,1,553930,11682,408244,6561,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,20,1,493886,12028,388239,6688,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,20,1,573511,29540,414219,12801,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,20,1,563442,21181,241851,825,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,20,1,127590,7137,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,20,1,40253,130,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,20,1,72748,32456,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,20,1,20197,137,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,20,1,326850,5592,221431,536,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,20,1,386677,5236,241493,607,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,20,1,346189,4919,241478,584,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,20,1,395568,13844,241745,589,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,20,1,864572,21332,550729,8718,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,20,1,145106,4496,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,20,1,40349,96,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,20,1,63632,3383,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,20,1,20164,61,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,20,1,266222,5302,160894,355,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,20,1,653873,11623,508314,6612,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,20,1,613831,11738,508582,6834,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,20,1,684538,21855,531024,8797,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,20,1,865997,22514,551260,9095,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,20,1,145518,4870,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,20,1,40206,84,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,20,1,63674,3489,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,20,1,20144,63,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,20,1,266407,5333,161008,357,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,20,1,654766,11910,508909,6716,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,20,1,614337,11736,508980,6779,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,20,1,684618,21672,530967,8712,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,20,1,716752,14203,402371,940,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,20,1,125563,4888,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,20,1,40295,99,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,20,1,43878,3742,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,20,1,20126,62,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,20,1,226183,5302,120704,268,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,20,1,547629,5415,402633,982,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,20,1,507236,5195,402484,942,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,20,1,556193,14096,402526,918,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,A,mixed,cold,0,2,11103,11102,62,62,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,0,2,3003,3000,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,0,2,23,23,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,0,2,2851,2819,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,0,2,20,20,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,0,2,4166,4164,49,48,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,0,2,4138,4137,53,53,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,0,2,4110,4109,72,71,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,0,2,10797,10795,59,58,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,0,2,16462,16462,6142,6141,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,0,2,2484,2483,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,0,2,21,22,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,0,2,2427,2425,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,0,2,21,21,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,0,2,4102,4100,32,31,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,0,2,8935,8934,4845,4843,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,0,2,8881,8879,4844,4843,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,0,2,16823,16821,6285,6283,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,0,2,16729,16728,6283,6282,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,0,2,2444,2442,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,0,2,24,24,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,0,2,2515,2467,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,0,2,20,20,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,0,2,4093,4092,32,32,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,0,2,9239,9233,5131,5126,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,0,2,9040,9040,5004,5002,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,0,2,17322,17320,6525,6523,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,0,2,10669,10634,82,82,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,0,2,2766,2764,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,0,2,22,22,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,0,2,2576,2574,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,0,2,19,19,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,0,2,4087,4085,28,27,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,0,2,4185,4184,90,89,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,0,2,4134,4133,104,104,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,0,2,10712,10711,92,91,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,0,2,16455,16455,6292,6290,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,0,2,2608,2607,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,0,2,24,24,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,0,2,2525,2522,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,0,2,20,21,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,0,2,8970,8961,4928,4918,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,0,2,9021,9015,4887,4885,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,0,2,8632,8632,4599,4597,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,0,2,16757,16756,6204,6202,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,1,2,39987,11430,12812,119,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,1,2,9539,3190,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,1,2,2218,106,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,1,2,5065,2949,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,1,2,1114,52,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,1,2,21133,4235,11721,101,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,1,2,24448,4353,12832,139,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,1,2,22248,4318,12887,207,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,1,2,31168,11146,12776,136,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,1,2,62545,17977,35996,7447,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,1,2,10389,3004,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,1,2,2152,35,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,1,2,6231,2992,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,1,2,1093,35,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,1,2,18023,4251,8605,121,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,1,2,43204,9385,31631,5211,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,1,2,41190,9477,31770,5358,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,1,2,52289,17381,34070,6555,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,1,2,62620,18174,35863,7255,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,1,2,10112,2703,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,1,2,2153,38,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,1,2,5739,2564,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,1,2,1092,35,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,1,2,17925,4202,8509,72,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,1,2,43486,9663,31944,5515,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,1,2,41511,9646,32139,5574,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,1,2,52488,17578,34221,6705,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,1,2,48344,11200,21582,341,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,1,2,9253,2862,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,1,2,2161,38,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,1,2,4926,2806,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,1,2,1085,26,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,1,2,15841,4229,6389,57,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,1,2,33042,4497,21374,236,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,1,2,30816,4417,21464,343,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,1,2,39632,11063,21487,315,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,1,2,55906,16831,29834,6569,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,1,2,10179,2761,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,1,2,2153,36,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,1,2,5711,2532,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,1,2,1085,28,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,1,2,33631,9304,24293,5208,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,1,2,37790,9241,26280,5118,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,1,2,34391,9032,25034,4957,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,1,2,46557,18070,28076,6963,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,20,2,554210,12162,241472,550,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,20,2,124368,3832,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,20,2,40298,95,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,20,2,43151,2989,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,20,2,20128,61,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,20,2,326778,5536,221325,476,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,20,2,387277,5696,241597,545,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,20,2,346639,5508,241392,592,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,20,2,395344,13872,241284,508,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,20,2,865758,22869,551351,9437,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,20,2,144780,4297,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,20,2,40214,86,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,20,2,63396,3076,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,20,2,20125,60,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,20,2,266613,5404,161253,376,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,20,2,653965,11165,508888,6774,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,20,2,613253,10571,508570,6218,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,20,2,684093,21655,530063,8220,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,20,2,864504,21338,551685,9525,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,20,2,144820,4337,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,20,2,40282,96,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,20,2,63393,3083,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,20,2,20140,61,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,20,2,266500,5379,161078,335,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,20,2,653737,11241,508545,6758,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,20,2,612992,10630,508242,6299,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,20,2,684116,21675,530244,8342,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,20,2,716453,13785,402590,989,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,20,2,125110,4719,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,20,2,40216,92,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,20,2,43203,3077,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,20,2,20121,60,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,20,2,226080,5329,120685,269,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,20,2,547819,5404,402819,893,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,20,2,507713,5619,402779,1026,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,20,2,556198,14290,402405,978,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,20,2,764201,21498,450549,8882,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,20,2,144602,4129,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,20,2,40286,112,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,20,2,63423,3134,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,20,2,20118,54,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,20,2,473004,10944,367552,5867,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,20,2,552825,10754,407610,6060,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,20,2,492238,10141,387630,5879,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,20,2,563773,21399,409782,7914,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,B-dir,mixed,cold,0,3,19062,19062,7718,7716,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,0,3,3201,3159,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,0,3,25,25,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,0,3,2917,2915,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,0,3,20,21,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,0,3,4080,4078,32,31,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,0,3,9395,9389,5247,5247,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,0,3,9218,9216,5168,5167,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,0,3,18013,18011,6985,6983,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,0,3,17218,17167,6496,6444,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,0,3,2466,2464,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,0,3,22,22,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,0,3,2401,2399,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,0,3,19,19,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,0,3,4100,4098,31,31,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,0,3,9297,9290,5153,5152,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,0,3,9120,9119,5088,5086,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,0,3,16984,16983,6314,6312,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,0,3,10674,10674,93,92,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,0,3,2705,2704,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,0,3,24,24,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,0,3,2725,2723,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,0,3,18,18,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,0,3,4082,4080,29,28,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,0,3,4205,4204,89,89,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,0,3,4180,4180,112,111,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,0,3,10849,10847,89,88,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,0,3,16591,16591,6379,6377,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,0,3,2716,2698,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,0,3,27,27,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,0,3,2623,2621,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,0,3,20,21,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,0,3,8899,8897,4799,4797,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,0,3,8904,8903,4795,4794,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,0,3,8526,8525,4474,4472,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,0,3,16482,16482,6053,6052,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,0,3,10284,10283,64,64,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,0,3,2455,2453,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,0,3,22,22,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,0,3,2409,2407,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,0,3,20,21,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,0,3,4108,4107,66,65,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,0,3,4169,4167,55,55,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,0,3,4131,4130,88,87,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,0,3,10414,10414,58,56,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,1,3,61512,16922,35332,6540,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,1,3,9859,2464,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,1,3,2150,35,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,1,3,5590,2415,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,1,3,1084,26,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,1,3,17894,4186,8481,71,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,1,3,43803,9737,32213,5544,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,1,3,41356,9544,32032,5444,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,1,3,52928,18142,34531,7146,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,1,3,62978,18590,35930,7411,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,1,3,10375,2957,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,1,3,2156,38,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,1,3,5893,2723,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,1,3,1079,29,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,1,3,17903,4190,8543,100,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,1,3,43644,9821,32074,5621,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,1,3,41442,9680,32019,5562,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,1,3,53454,18540,34830,7316,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,1,3,48575,11572,21478,321,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,1,3,9397,3058,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,1,3,2113,39,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,1,3,5024,2905,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,1,3,1084,26,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,1,3,15829,4173,6424,64,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,1,3,33107,4463,21562,323,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,1,3,30907,4504,21549,431,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,1,3,39646,11136,21482,343,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,1,3,56354,17221,29905,6637,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,1,3,10109,2695,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,1,3,2153,35,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,1,3,5735,2571,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,1,3,1093,35,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,1,3,33683,9394,24296,5286,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,1,3,38246,9628,26576,5445,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,1,3,34344,9008,24961,4903,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,1,3,46102,17538,27889,6739,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,1,3,39088,10574,12823,136,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,1,3,8791,2477,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,1,3,2150,34,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,1,3,4552,2440,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,1,3,1083,26,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,1,3,21210,4341,11727,115,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,1,3,24659,4397,12893,216,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,1,3,22137,4233,12771,155,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,1,3,31615,11541,12890,213,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,B-dir,mixed,cold,20,3,862701,19469,550215,8201,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-dir,mixed,whole,20,3,145340,4780,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_small,20,3,40307,112,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed,one_large,20,3,63265,3074,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed,list,20,3,20124,60,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed,unchanged,20,3,266432,5468,160910,360,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-dir,mixed,small_edit,20,3,654033,11545,508539,6593,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,mtimes,20,3,613486,11078,508351,6295,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-dir,mixed,middle_edit,20,3,685378,22430,531464,9023,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,B-prefix,mixed,cold,20,3,865109,22052,551238,9221,28,4,2,8,13155,10904777,21824142,18,4,2,3,13155,10904777,10906210
raw,B-prefix,mixed,whole,20,3,144964,4385,0,0,0,1,6,0,1433,10917932,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_small,20,3,40232,112,0,0,0,1,1,0,1433,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,one_large,20,3,63339,3052,0,0,0,1,2,0,1433,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,list,20,3,20168,60,0,0,0,1,0,0,1433,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed,unchanged,20,3,266504,5481,160965,332,12,1,0,0,1433,0,0,7,1,0,0,1433,0,0
raw,B-prefix,mixed,small_edit,20,3,653536,11021,508636,6601,24,4,2,2,13155,10904777,5254,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,mtimes,20,3,612894,10409,508083,6132,23,4,2,1,13155,10904777,1433,18,4,2,1,13155,10904777,1433
raw,B-prefix,mixed,middle_edit,20,3,684842,22183,530911,8761,24,4,2,3,13155,10904777,19294818,18,4,2,2,13155,10904777,8390041
raw,H-dir,mixed,cold,20,3,715814,13226,402508,995,25,4,0,6,13155,0,10919308,15,4,0,1,13155,0,1376
raw,H-dir,mixed,whole,20,3,125678,5053,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_small,20,3,40357,94,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed,one_large,20,3,43268,3131,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed,list,20,3,20121,59,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed,unchanged,20,3,226852,6239,120630,301,10,1,0,0,1376,0,0,5,1,0,0,1376,0,0
raw,H-dir,mixed,small_edit,20,3,549165,7587,402520,1338,21,4,0,2,13155,0,5197,15,4,0,1,13155,0,1376
raw,H-dir,mixed,mtimes,20,3,508474,7008,402283,1122,20,4,0,1,13155,0,1376,15,4,0,1,13155,0,1376
raw,H-dir,mixed,middle_edit,20,3,560192,17868,403000,1064,21,4,0,2,13155,0,10906153,15,4,0,1,13155,0,1376
raw,P,mixed,cold,20,3,767699,24928,451775,10180,22,4,2,9,13155,10904777,21837198,12,4,2,4,13155,10904777,10919266
raw,P,mixed,whole,20,3,146070,5516,0,0,0,1,6,0,1334,10917932,0,0,0,0,0,0,0,0
raw,P,mixed,one_small,20,3,40255,143,0,0,0,1,1,0,1334,3821,0,0,0,0,0,0,0,0
raw,P,mixed,one_large,20,3,66108,5929,0,0,0,1,2,0,1334,10904777,0,0,0,0,0,0,0,0
raw,P,mixed,list,20,3,20161,101,0,0,0,1,0,0,1334,0,0,0,0,0,0,0,0,0
raw,P,mixed,unchanged,20,3,473173,11139,367348,5966,17,4,2,0,13155,10904777,0,12,4,2,0,13155,10904777,0
raw,P,mixed,small_edit,20,3,553862,11695,408350,6647,18,4,2,3,13155,10904777,18310,12,4,2,2,13155,10904777,14489
raw,P,mixed,mtimes,20,3,492859,11345,387402,6200,17,4,2,1,13155,10904777,1334,12,4,2,1,13155,10904777,1334
raw,P,mixed,middle_edit,20,3,564582,22244,410294,8398,18,4,2,3,13155,10904777,19294719,12,4,2,2,13155,10904777,8389942
raw,A,mixed,cold,20,3,556419,14184,241598,590,21,0,0,6,0,0,10919308,11,0,0,1,0,0,1376
raw,A,mixed,whole,20,3,125066,4679,0,0,0,1,5,0,1376,10917932,0,0,0,0,0,0,0,0
raw,A,mixed,one_small,20,3,40269,101,0,0,0,1,1,0,1376,3821,0,0,0,0,0,0,0,0
raw,A,mixed,one_large,20,3,43196,3074,0,0,0,1,1,0,1376,10904777,0,0,0,0,0,0,0,0
raw,A,mixed,list,20,3,20157,62,0,0,0,1,0,0,1376,0,0,0,0,0,0,0,0,0
raw,A,mixed,unchanged,20,3,326872,5664,221304,450,16,0,0,0,0,0,0,11,0,0,0,0,0,0
raw,A,mixed,small_edit,20,3,387463,5772,241326,438,17,0,0,2,0,0,5197,11,0,0,1,0,0,1376
raw,A,mixed,mtimes,20,3,346618,5463,241136,397,16,0,0,1,0,0,1376,11,0,0,1,0,0,1376
raw,A,mixed,middle_edit,20,3,395453,13871,241526,583,17,0,0,2,0,0,10906153,11,0,0,1,0,0,1376
raw,P,small-full,cold,0,1,682229,682200,173945,173942,60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
raw,P,small-full,whole,0,1,36833,36832,0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
raw,P,small-full,one_small,0,1,1779,1770,0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
raw,P,small-full,list,0,1,1800,1799,0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
raw,P,small-full,unchanged,0,1,300168,300166,148472,148470,40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
raw,P,small-full,small_edit,0,1,288205,287918,141276,141273,40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
raw,P,small-full,mtimes,0,1,275471,275468,135333,135331,40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
raw,A,small-full,cold,0,1,583459,583294,73470,73393,80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
raw,A,small-full,whole,0,1,80295,80200,0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
raw,A,small-full,one_small,0,1,2296,2296,0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
raw,A,small-full,list,0,1,2260,2258,0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
raw,A,small-full,unchanged,0,1,226946,226944,74172,74167,60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
raw,A,small-full,small_edit,0,1,219060,218931,70399,70396,60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
raw,A,small-full,mtimes,0,1,219947,219740,70564,70469,60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
raw,B-dir,small-full,cold,0,1,707717,707539,196412,196408,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,B-dir,small-full,whole,0,1,78960,78875,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,B-dir,small-full,one_small,0,1,1806,1805,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,B-dir,small-full,list,0,1,1801,1800,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,B-dir,small-full,unchanged,0,1,186742,186571,39845,39842,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,B-dir,small-full,small_edit,0,1,297114,297111,162239,162237,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,B-dir,small-full,mtimes,0,1,306017,305909,161855,161852,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,B-prefix,small-full,cold,0,1,716490,716147,207226,207140,60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
raw,B-prefix,small-full,whole,0,1,69862,69861,0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,one_small,0,1,1873,1872,0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,list,0,1,1823,1822,0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,unchanged,0,1,190632,190630,40880,40878,40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
raw,B-prefix,small-full,small_edit,0,1,324072,324026,175092,175045,40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
raw,B-prefix,small-full,mtimes,0,1,310803,310728,166429,166352,40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
raw,H-dir,small-full,cold,0,1,718578,718561,199980,199976,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,H-dir,small-full,whole,0,1,78537,78535,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,H-dir,small-full,one_small,0,1,1851,1850,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,H-dir,small-full,list,0,1,1823,1822,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,H-dir,small-full,unchanged,0,1,189054,189052,40130,40127,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,H-dir,small-full,small_edit,0,1,317659,317534,170193,170189,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,H-dir,small-full,mtimes,0,1,319276,319266,171334,171331,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,A,small-full,cold,0,2,597629,597589,80809,80805,80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
raw,A,small-full,whole,0,2,85462,85460,0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
raw,A,small-full,one_small,0,2,2336,2335,0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
raw,A,small-full,list,0,2,2259,2259,0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
raw,A,small-full,unchanged,0,2,242195,242192,83054,83051,60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
raw,A,small-full,small_edit,0,2,222593,222476,71462,71441,60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
raw,A,small-full,mtimes,0,2,217707,217705,69566,69562,60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
raw,B-dir,small-full,cold,0,2,747484,746779,210044,209825,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,B-dir,small-full,whole,0,2,83210,83208,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,B-dir,small-full,one_small,0,2,1910,1909,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,B-dir,small-full,list,0,2,1901,1899,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,B-dir,small-full,unchanged,0,2,193228,193065,41638,41635,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,B-dir,small-full,small_edit,0,2,320149,320080,170581,170519,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,B-dir,small-full,mtimes,0,2,316291,315887,169482,169101,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,B-prefix,small-full,cold,0,2,728594,728419,208476,208302,60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
raw,B-prefix,small-full,whole,0,2,70177,70174,0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,one_small,0,2,1870,1869,0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,list,0,2,1798,1797,0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,unchanged,0,2,190668,190666,40786,40783,40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
raw,B-prefix,small-full,small_edit,0,2,319740,319737,173576,173572,40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
raw,B-prefix,small-full,mtimes,0,2,308283,308280,165983,165978,40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
raw,H-dir,small-full,cold,0,2,726573,726055,202283,202082,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,H-dir,small-full,whole,0,2,78877,78875,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,H-dir,small-full,one_small,0,2,1777,1776,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,H-dir,small-full,list,0,2,1776,1774,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,H-dir,small-full,unchanged,0,2,190928,190926,40582,40578,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,H-dir,small-full,small_edit,0,2,315397,314960,168096,167945,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,H-dir,small-full,mtimes,0,2,314978,314897,168070,168066,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,P,small-full,cold,0,2,700185,700052,180757,180721,60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
raw,P,small-full,whole,0,2,39328,39325,0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
raw,P,small-full,one_small,0,2,1867,1866,0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
raw,P,small-full,list,0,2,1808,1807,0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
raw,P,small-full,unchanged,0,2,296367,296365,147599,147596,40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
raw,P,small-full,small_edit,0,2,284066,284063,141891,141888,40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
raw,P,small-full,mtimes,0,2,290982,290704,143341,143337,40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
raw,B-dir,small-full,cold,0,3,714777,714635,204281,204224,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,B-dir,small-full,whole,0,3,79198,79195,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,B-dir,small-full,one_small,0,3,1813,1811,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,B-dir,small-full,list,0,3,1815,1813,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,B-dir,small-full,unchanged,0,3,190571,190359,40080,39991,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,B-dir,small-full,small_edit,0,3,316589,316503,171381,171292,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,B-dir,small-full,mtimes,0,3,318337,318215,169613,169488,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,B-prefix,small-full,cold,0,3,713843,712368,204788,204532,60513,20000,0,20257,81845233,0,166011163,20513,20000,0,257,81845233,0,84165930
raw,B-prefix,small-full,whole,0,3,68312,68215,0,0,0,1,20000,0,2320697,81845233,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,one_small,0,3,1806,1805,0,0,0,1,1,0,2320697,3060,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,list,0,3,1829,1827,0,0,0,1,0,0,2320697,0,0,0,0,0,0,0,0,0
raw,B-prefix,small-full,unchanged,0,3,194051,194023,42542,42513,40256,1,0,0,2320697,0,0,20256,1,0,0,2320697,0,0
raw,B-prefix,small-full,small_edit,0,3,318590,318588,172184,172181,40514,20000,0,4,81845233,0,2922349,20513,20000,0,3,81845233,0,2919289
raw,B-prefix,small-full,mtimes,0,3,326294,326291,178547,178543,40513,20000,0,1,81845233,0,2320697,20513,20000,0,1,81845233,0,2320697
raw,H-dir,small-full,cold,0,3,719420,716678,203847,203643,60761,20000,0,20381,81845233,0,166015255,20761,20000,0,381,81845233,0,84170022
raw,H-dir,small-full,whole,0,3,80085,79992,0,0,0,1,20000,0,2324789,81845233,0,0,0,0,0,0,0,0
raw,H-dir,small-full,one_small,0,3,1830,1830,0,0,0,1,1,0,2324789,3060,0,0,0,0,0,0,0,0
raw,H-dir,small-full,list,0,3,1820,1818,0,0,0,1,0,0,2324789,0,0,0,0,0,0,0,0,0
raw,H-dir,small-full,unchanged,0,3,193094,193092,40384,40380,40380,1,0,0,2324789,0,0,20380,1,0,0,2324789,0,0
raw,H-dir,small-full,small_edit,0,3,322108,322105,170804,170802,40762,20000,0,3,81845233,0,2557888,20761,20000,0,2,81845233,0,2554828
raw,H-dir,small-full,mtimes,0,3,326654,326227,175340,174911,40761,20000,0,1,81845233,0,2324789,20761,20000,0,1,81845233,0,2324789
raw,P,small-full,cold,0,3,727956,727716,185441,185437,60021,20000,0,20011,81845233,0,166003045,20021,20000,0,11,81845233,0,84157812
raw,P,small-full,whole,0,3,37128,37125,0,0,0,1,20000,0,2312579,81845233,0,0,0,0,0,0,0,0
raw,P,small-full,one_small,0,3,2006,2005,0,0,0,1,1,0,2312579,3060,0,0,0,0,0,0,0,0
raw,P,small-full,list,0,3,1863,1861,0,0,0,1,0,0,2312579,0,0,0,0,0,0,0,0,0
raw,P,small-full,unchanged,0,3,312391,312379,157285,157280,40021,20000,0,0,81845233,0,0,20021,20000,0,0,81845233,0,0
raw,P,small-full,small_edit,0,3,312373,312321,157443,157389,40022,20000,0,3,81845233,0,10703700,20021,20000,0,2,81845233,0,10700640
raw,P,small-full,mtimes,0,3,313367,313364,159107,159103,40021,20000,0,1,81845233,0,2312579,20021,20000,0,1,81845233,0,2312579
raw,A,small-full,cold,0,3,616758,616694,83906,83902,80001,0,0,20001,0,0,84817482,40001,0,0,1,0,0,2972249
raw,A,small-full,whole,0,3,87174,87171,0,0,0,1,20000,0,2972249,81845233,0,0,0,0,0,0,0,0
raw,A,small-full,one_small,0,3,2473,2472,0,0,0,1,1,0,2972249,3060,0,0,0,0,0,0,0,0
raw,A,small-full,list,0,3,2263,2262,0,0,0,1,0,0,2972249,0,0,0,0,0,0,0,0,0
raw,A,small-full,unchanged,0,3,233660,233658,80949,80944,60001,0,0,0,0,0,0,40001,0,0,0,0,0,0
raw,A,small-full,small_edit,0,3,225263,225223,72967,72934,60002,0,0,2,0,0,2975309,40001,0,0,1,0,0,2972249
raw,A,small-full,mtimes,0,3,207608,207267,62357,62353,60001,0,0,1,0,0,2972249,40001,0,0,1,0,0,2972249
raw,P,mixed-full,cold,0,1,2695164,2692622,783104,782763,6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
raw,P,mixed-full,whole,0,1,459285,458956,0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_small,0,1,296,296,0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_large,0,1,3065,3062,0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
raw,P,mixed-full,list,0,1,298,298,0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
raw,P,mixed-full,unchanged,0,1,1177706,1177408,505356,505173,4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
raw,P,mixed-full,small_edit,0,1,1172972,1172603,506627,506487,4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
raw,P,mixed-full,mtimes,0,1,1171893,1171384,503652,503565,4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
raw,P,mixed-full,middle_edit,0,1,1170148,1170110,503552,503537,4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
raw,A,mixed-full,cold,0,1,1882659,1878773,8787,8784,8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
raw,A,mixed-full,whole,0,1,727898,727607,0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_small,0,1,383,383,0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_large,0,1,3586,3585,0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
raw,A,mixed-full,list,0,1,361,361,0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
raw,A,mixed-full,unchanged,0,1,571699,571501,7572,7570,6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
raw,A,mixed-full,small_edit,0,1,570728,570684,7354,7352,6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
raw,A,mixed-full,mtimes,0,1,566954,566827,7179,7177,6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
raw,A,mixed-full,middle_edit,0,1,578597,578391,7992,7990,6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
raw,B-dir,mixed-full,cold,0,1,2600778,2597901,827250,827235,6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
raw,B-dir,mixed-full,whole,0,1,438144,438131,0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_small,0,1,315,315,0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_large,0,1,3268,3266,0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,list,0,1,286,286,0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,unchanged,0,1,656733,656708,4311,4309,4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
raw,B-dir,mixed-full,small_edit,0,1,1188581,1188350,533069,533064,4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
raw,B-dir,mixed-full,mtimes,0,1,1184533,1184348,531648,531643,4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
raw,B-dir,mixed-full,middle_edit,0,1,1197540,1197341,534163,533984,4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
raw,B-prefix,mixed-full,cold,0,1,2640698,2638099,819697,819597,6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
raw,B-prefix,mixed-full,whole,0,1,479607,479602,0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_small,0,1,310,310,0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_large,0,1,3577,3575,0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,list,0,1,293,292,0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,unchanged,0,1,677128,676976,4880,4877,4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
raw,B-prefix,mixed-full,small_edit,0,1,1217772,1217590,547566,547388,4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
raw,B-prefix,mixed-full,mtimes,0,1,1213808,1213766,547804,547782,4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
raw,B-prefix,mixed-full,middle_edit,0,1,1212841,1212790,546747,546700,4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
raw,H-dir,mixed-full,cold,0,1,1929817,1928774,20716,20713,6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
raw,H-dir,mixed-full,whole,0,1,688643,688394,0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_small,0,1,336,336,0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_large,0,1,3360,3358,0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,list,0,1,291,291,0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,unchanged,0,1,575611,575424,4221,4218,4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
raw,H-dir,mixed-full,small_edit,0,1,592238,592046,17980,17978,4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
raw,H-dir,mixed-full,mtimes,0,1,593945,593747,17369,17367,4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
raw,H-dir,mixed-full,middle_edit,0,1,602894,602825,18769,18765,4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
raw,A,mixed-full,cold,0,2,1857978,1856632,8068,8041,8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
raw,A,mixed-full,whole,0,2,749891,749847,0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_small,0,2,394,394,0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_large,0,2,3249,3248,0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
raw,A,mixed-full,list,0,2,348,347,0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
raw,A,mixed-full,unchanged,0,2,559223,559177,7477,7474,6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
raw,A,mixed-full,small_edit,0,2,560863,560755,7319,7316,6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
raw,A,mixed-full,mtimes,0,2,584460,584273,7278,7275,6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
raw,A,mixed-full,middle_edit,0,2,585144,584957,8126,8123,6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
raw,B-dir,mixed-full,cold,0,2,2563246,2561595,825266,824544,6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
raw,B-dir,mixed-full,whole,0,2,432917,432906,0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_small,0,2,301,301,0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_large,0,2,3226,3224,0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,list,0,2,315,314,0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,unchanged,0,2,702572,702553,4453,4450,4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
raw,B-dir,mixed-full,small_edit,0,2,1231905,1231823,543811,543768,4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
raw,B-dir,mixed-full,mtimes,0,2,1192852,1192796,541781,541728,4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
raw,B-dir,mixed-full,middle_edit,0,2,1211793,1211645,551595,551551,4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
raw,B-prefix,mixed-full,cold,0,2,2682621,2680889,846894,846295,6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
raw,B-prefix,mixed-full,whole,0,2,500023,499913,0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_small,0,2,329,329,0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_large,0,2,3678,3676,0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,list,0,2,313,312,0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,unchanged,0,2,656959,656943,4794,4791,4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
raw,B-prefix,mixed-full,small_edit,0,2,1204189,1204172,548627,548622,4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
raw,B-prefix,mixed-full,mtimes,0,2,1211984,1211937,547860,547840,4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
raw,B-prefix,mixed-full,middle_edit,0,2,1301545,1301496,567075,567035,4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
raw,H-dir,mixed-full,cold,0,2,1857168,1855423,19601,19272,6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
raw,H-dir,mixed-full,whole,0,2,713832,713750,0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_small,0,2,302,302,0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_large,0,2,3514,3512,0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,list,0,2,308,308,0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,unchanged,0,2,559836,559810,4237,4234,4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
raw,H-dir,mixed-full,small_edit,0,2,581722,581716,17891,17889,4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
raw,H-dir,mixed-full,mtimes,0,2,574366,574352,17503,17501,4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
raw,H-dir,mixed-full,middle_edit,0,2,582444,582404,17919,17917,4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
raw,P,mixed-full,cold,0,2,2595946,2594589,833803,833382,6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
raw,P,mixed-full,whole,0,2,447704,447700,0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_small,0,2,296,296,0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_large,0,2,3514,3513,0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
raw,P,mixed-full,list,0,2,292,292,0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
raw,P,mixed-full,unchanged,0,2,1196975,1196882,546527,546437,4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
raw,P,mixed-full,small_edit,0,2,1201775,1201589,549326,549164,4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
raw,P,mixed-full,mtimes,0,2,1201047,1200928,546166,546059,4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
raw,P,mixed-full,middle_edit,0,2,1211881,1211776,546543,546450,4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
raw,B-dir,mixed-full,cold,0,3,2695112,2694196,834367,834276,6509,2000,154,2234,8250806,1137169364,2304230277,2429,2000,154,194,8250806,1137169364,1145665604
raw,B-dir,mixed-full,whole,0,3,480733,480671,0,0,0,1,2156,0,245434,1158564673,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_small,0,3,326,326,0,0,0,1,1,0,245434,3821,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,one_large,0,3,3537,3536,0,0,0,1,2,0,245434,10904777,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,list,0,3,302,302,0,0,0,1,0,0,245434,0,0,0,0,0,0,0,0,0
raw,B-dir,mixed-full,unchanged,0,3,706343,706288,4615,4612,4273,1,0,0,245434,0,0,2233,1,0,0,245434,0,0
raw,B-dir,mixed-full,small_edit,0,3,1244915,1244797,559892,559831,4470,2000,154,3,8250806,1137169364,461651,2429,2000,154,2,8250806,1137169364,457830
raw,B-dir,mixed-full,mtimes,0,3,1254048,1253909,566873,566747,4469,2000,154,1,8250806,1137169364,245434,2429,2000,154,1,8250806,1137169364,245434
raw,B-dir,mixed-full,middle_edit,0,3,1267224,1267062,568676,568538,4470,2000,154,3,8250806,1137169364,19538819,2429,2000,154,2,8250806,1137169364,8634042
raw,B-prefix,mixed-full,cold,0,3,2831164,2827365,852779,852678,6943,2000,154,2451,8250806,1137169364,2304237438,2863,2000,154,411,8250806,1137169364,1145672765
raw,B-prefix,mixed-full,whole,0,3,514253,514240,0,0,0,1,2156,0,252595,1158564673,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_small,0,3,316,316,0,0,0,1,1,0,252595,3821,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,one_large,0,3,3751,3749,0,0,0,1,2,0,252595,10904777,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,list,0,3,301,300,0,0,0,1,0,0,252595,0,0,0,0,0,0,0,0,0
raw,B-prefix,mixed-full,unchanged,0,3,694332,694315,4978,4975,4490,1,0,0,252595,0,0,2450,1,0,0,252595,0,0
raw,B-prefix,mixed-full,small_edit,0,3,1234235,1234128,559421,559329,4904,2000,154,4,8250806,1137169364,298164,2863,2000,154,3,8250806,1137169364,294343
raw,B-prefix,mixed-full,mtimes,0,3,1240538,1240425,561495,561408,4903,2000,154,1,8250806,1137169364,252595,2863,2000,154,1,8250806,1137169364,252595
raw,B-prefix,mixed-full,middle_edit,0,3,1250666,1250504,558767,558741,4904,2000,154,3,8250806,1137169364,19545980,2863,2000,154,2,8250806,1137169364,8641203
raw,H-dir,mixed-full,cold,0,3,1930683,1928396,21167,21163,6239,2000,0,2080,8250806,0,1167054301,2159,2000,0,40,8250806,0,8489628
raw,H-dir,mixed-full,whole,0,3,735040,734933,0,0,0,1,2040,0,238822,1158564673,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_small,0,3,331,331,0,0,0,1,1,0,238822,3821,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,one_large,0,3,3652,3650,0,0,0,1,1,0,238822,10904777,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,list,0,3,315,315,0,0,0,1,0,0,238822,0,0,0,0,0,0,0,0,0
raw,H-dir,mixed-full,unchanged,0,3,566379,566372,4159,4156,4119,1,0,0,238822,0,0,2079,1,0,0,238822,0,0
raw,H-dir,mixed-full,small_edit,0,3,580565,580550,17928,17926,4200,2000,0,3,8250806,0,455039,2159,2000,0,2,8250806,0,451218
raw,H-dir,mixed-full,mtimes,0,3,583520,583495,18193,18190,4199,2000,0,1,8250806,0,238822,2159,2000,0,1,8250806,0,238822
raw,H-dir,mixed-full,middle_edit,0,3,591661,591645,18363,18361,4200,2000,0,2,8250806,0,11143599,2159,2000,0,1,8250806,0,238822
raw,P,mixed-full,cold,0,3,2598408,2597091,807011,806971,6433,2000,154,2196,8250806,1137169364,2304229023,2353,2000,154,156,8250806,1137169364,1145664350
raw,P,mixed-full,whole,0,3,436012,436008,0,0,0,1,2156,0,244180,1158564673,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_small,0,3,336,336,0,0,0,1,1,0,244180,3821,0,0,0,0,0,0,0,0
raw,P,mixed-full,one_large,0,3,3324,3322,0,0,0,1,2,0,244180,10904777,0,0,0,0,0,0,0,0
raw,P,mixed-full,list,0,3,297,296,0,0,0,1,0,0,244180,0,0,0,0,0,0,0,0,0
raw,P,mixed-full,unchanged,0,3,1217685,1217526,533366,533234,4393,2000,154,0,8250806,1137169364,0,2353,2000,154,0,8250806,1137169364,0
raw,P,mixed-full,small_edit,0,3,1206022,1205990,532626,532598,4394,2000,154,3,8250806,1137169364,8498807,2353,2000,154,2,8250806,1137169364,8494986
raw,P,mixed-full,mtimes,0,3,1203336,1203307,531755,531749,4393,2000,154,1,8250806,1137169364,244180,2353,2000,154,1,8250806,1137169364,244180
raw,P,mixed-full,middle_edit,0,3,1222355,1222317,535983,535958,4394,2000,154,3,8250806,1137169364,19537565,2353,2000,154,2,8250806,1137169364,8632788
raw,A,mixed-full,cold,0,3,1917558,1915611,8754,8751,8161,0,0,2041,0,0,1158868208,4081,0,0,1,0,0,303535
raw,A,mixed-full,whole,0,3,741924,741909,0,0,0,1,2040,0,303535,1158564673,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_small,0,3,381,381,0,0,0,1,1,0,303535,3821,0,0,0,0,0,0,0,0
raw,A,mixed-full,one_large,0,3,3637,3634,0,0,0,1,1,0,303535,10904777,0,0,0,0,0,0,0,0
raw,A,mixed-full,list,0,3,362,361,0,0,0,1,0,0,303535,0,0,0,0,0,0,0,0,0
raw,A,mixed-full,unchanged,0,3,623543,623516,7643,7640,6121,0,0,0,0,0,0,4081,0,0,0,0,0,0
raw,A,mixed-full,small_edit,0,3,576260,576246,7261,7259,6122,0,0,2,0,0,307356,4081,0,0,1,0,0,303535
raw,A,mixed-full,mtimes,0,3,578825,578796,7444,7441,6121,0,0,1,0,0,303535,4081,0,0,1,0,0,303535
raw,A,mixed-full,middle_edit,0,3,588376,588341,7865,7863,6122,0,0,2,0,0,11208312,4081,0,0,1,0,0,303535
end elapsed_s=977.431 load1=32.28
```

</details>
