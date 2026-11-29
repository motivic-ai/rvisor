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
- **`rvisor`:** `rvisor-warden --platform systrap --image <image_id> --blob-dir <store> -- /bin/storage_workload ...`. The fixture image holds the workload binary, `/fixture` (the tree) and an empty `/rw`; the warden serves it as the guest's `/` through `ExtentFs` over the `LocalDirStore` data blobs with an in-memory copy-up overlay, and loads the binary from it. `rootfs` reads come from the image and its writes go to the overlay (`/rw`, memory: `fsync` reaches no disk); `volume` runs on the warden's tmpfs `/tmp`, because the warden has no shared-volume mount yet; `coldstart` reads `/fixture/usr/lib/payload.bin` from the image.
- **Cold vs warm** (`coldstart`): before each cold iteration the host page cache of the payload's backing file is dropped with `POSIX_FADV_DONTNEED` (native and `runsc`: the host file; `rvisor`: the payload's data blob file in the store); before each warm one it is read on the host. Every `rvisor` boot is a new warden process, so the guest page cache starts empty in both cases.

---

## Three columns, the warden booting the `RVIM` image (2026-11-29) — `rvisor` column interim

**Interim:** the `rvisor` column uses a warden built from PR #273, which is not merged yet (`main`'s warden has no `--image`). Re-run with a warden built from `main` once #273 merges.

- **Command:** `RVISOR_WARDEN_BIN=<warden> timeout 3000 cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1`, four invocations, all exit `0` (`1 passed; 0 failed`). Each invocation runs 3 interleaved rounds (native, `runsc`, `rvisor`). Invocations 1–3 ran back to back at a 1-minute load average of 91 to 133 and are pooled (9 samples per cell). Invocation 4 ran 30 minutes later at a 1-minute load average of 34 to 36 (3 samples per cell).
- **Bench commit:** invocations 1–3 at `ab987646`; invocation 4 at `709d5cb4`. The diff between them is output labelling and timeouts on the compiler and `runsc --version` calls; the workload and the measured paths are unchanged.
- **Warden:** built from PR #273 at `6331db27` with `git checkout 6331db27 && cargo build --release -p rvisor-warden`, run with `--platform systrap` (KVM on this host is nested).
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
