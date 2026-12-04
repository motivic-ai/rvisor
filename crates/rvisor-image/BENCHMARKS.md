# `rvisor-image` Storage Guest Workload Benchmarks (`native | runsc | rvisor`)

Reproducible three-column (`native | runsc | rvisor`) storage guest workload benchmarks comparing native Linux, gVisor's `runsc` (`--platform=systrap`) and `rvisor-warden`, per `AGENTS.md` ("gVisor is the comparison point"). Runs the exact same static musl x86-64 ELF workload binary interleaved across columns in one invocation on the same host.

## Command

```sh
RVISOR_WARDEN_BIN=<path to rvisor-warden> \
  cargo bench -p rvisor-image --bench storage_runsc_bench
```

Benchmark source: [`benches/storage_runsc_bench.rs`](benches/storage_runsc_bench.rs). Without `RVISOR_WARDEN_BIN` the `rvisor` column is empty with the reason. `RVISOR_WARDEN_PLATFORM` picks the warden's `--platform` (default `systrap`); `RVISOR_RUNSC_PLATFORM` does the same for `runsc`.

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

_Raw per-run output omitted (139 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

_Raw per-run output omitted (208 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

_Raw per-run output omitted (42 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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
timeout 1800 cargo bench -p rvisor-image --bench overlay_executor_bench
```

Run three times back to back. Each invocation runs 3 trials and prints its own median `[min .. max]`.

Benchmark source: [`benches/overlay_executor_bench.rs`](benches/overlay_executor_bench.rs).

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

_Raw per-run output omitted (101 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

_Raw per-run output omitted (24 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

## `ExtentFs` Overlay Export: In-Place `commit_image_delta` vs Path-Replay `apply_overlay_to_image`

Measures exporting a single-file 4 KiB write from a mounted `ExtentFs` overlay into a new `RVIM` image across synthetic base images of 5,051 / 50,501 / 500,501 inodes (index sizes `554 KB` / `5.54 MB` / `55.04 MB`), comparing `ExtentFs::overlay_changes` + inode-addressed `commit_image_delta` against path-replaying `apply_overlay_to_image` in the same invocation.

- **Command:** `cargo test --release -p rvisor-warden --test rootfs_overlay_export -- --ignored --nocapture --test-threads=1` (3 back-to-back invocations)
- **Commit:** `storage-overlay-export` (`39f67609` merged with `main` `681a1881`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), shared host (1-min load average ~5.25 at end)
- **Exit status:** `0` across all 3 runs

_Raw per-run output omitted (25 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

### Decision

Ship inode-addressed `ImageDelta` + `commit_image_delta` for `ExtentFs` rootfs export:
- `ExtentFs::overlay_changes` scan + delta construction is **0.01–0.03 ms** independent of base image size (O(dirty), not O(image)).
- `commit_image_delta` is **2.8x–4.2x faster** than path-replay `apply_overlay_to_image` across every image size (`0.54–1.06 ms` vs `1.79–3.27 ms` at 5k inodes; `5.15–7.67 ms` vs `18.35–32.50 ms` at 50k; `98.35–114.83 ms` vs `312.60–412.65 ms` at 500k), writes only **1 data blob** for the changed extent, and preserves all base inode IDs and untouched extents directly without path ordering.
- Not measured: `arm64` Linux or live S3 store upload latency.

## Vivid Root Disk: Image to ext4 with e2fsprogs (`vivid_disk`, `measure_synthetic_large_images`)

What it costs to turn a stored image into the ext4 root disk a Vivid job boots from (#1918), with the first mechanism (#1936): the image's tree is staged in a work directory, `mke2fs -d` builds the file system from it, and `debugfs` sets owners, modes, times, special files and extended attributes per inode. Two synthetic images: about 300 MiB in 20,000 files and about 1 GiB in 100,000 files, read from a local store.

### Command

```sh
cargo bench -p rvisor-image --bench vivid_disk_measure
```

Benchmark source: [`benches/vivid_disk_measure.rs`](benches/vivid_disk_measure.rs).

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

_Raw per-run output omitted (17 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

_Raw per-run output omitted (261 lines across 5 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

_Raw per-run output omitted (340 lines across 17 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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
- **Not run:** `files-2000000` on the volume. That run keeps about 66 GB in its work directory and the shared host's disk had less than that to spare. Run since on another host's 800 GiB volume: "The Two-Million-File Corpus with Every File on One Network Volume" below.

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

- `files-2000000` on the volume (see "Not run"). Run since on another host's 800 GiB volume: "The Two-Million-File Corpus with Every File on One Network Volume" below.
- A lower built by a tool to set beside this writer's: `mkfs.erofs --tar` of erofs-utils 1.7.1 refuses the corpus tar, which GNU tar reads. The next section has that row, with erofs-utils 1.9.4.
- Anything in a guest, capture and restore of an upper that a job has written to, arm64, macOS.

_Raw per-run output omitted (442 lines across 17 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

- `payload` and `files-2000000` on a volume or a local disk (disk space on the shared host): of the two small corpora, `files-50000` on a volume decides nothing. `files-2000000` was run since on another host's 800 GiB volume: "The Two-Million-File Corpus with Every File on One Network Volume" below.
- A tar to a lower by this crate with nothing between the two phases.
- The branches for a host where `/usr/bin/time -f %M -o` does not run (`tool_peak_rss_kib=unavailable`) and without `fsck.erofs` in this option's phases; a fresh process that fails.
- The tool with other options (`--sort=none`, which its source says writes file data once; its default, which inlines file tails; compression), and a guest mounting the tool's lower.
- arm64, macOS.

_Raw per-run output omitted (464 lines across 16 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

_Raw per-run output omitted (280 lines across 14 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

## The Two-Million-File Corpus with Every File on One Network Volume, Two Runs (`root_disk_control --mkfs-erofs`, #1971)

The sections on the shared lower and on `mkfs.erofs` above list `files-2000000` on a volume as not run, for lack of free space on the shared host; before them the control row's section ran it there three times and the native writer's once, without a lower. The orchestrator ran the whole benchmark for it twice on another host, on an 800 GiB volume, and posted the command, the environment and the raw output of both invocations on #1971 (<https://github.com/motivic-ai/rvisor/issues/1971#issuecomment-7360456690>), and in a follow-up the host's size, the tools' version, the times and the load (<https://github.com/motivic-ai/rvisor/issues/1971#issuecomment-7365832538>). This section carries that post into the record. The storage lead did not make or repeat the runs: the environment below is as the two posts state it, the raw output is the post's, and every figure in the tables and the reading is taken or computed from that raw output. The benchmark is the committed one, unchanged.

### Command

```sh
cargo bench --locked -p rvisor-image --bench root_disk_control -- files-2000000 --seed 1971 --jobs 2 --work "$EBS_WORK" --spool "$EBS_WORK" --mkfs-erofs "$MKFS_EROFS"
```

As posted: `$EBS_WORK` is a directory on the volume and `$MKFS_EROFS` the path of `mkfs.erofs`.

### Environment

- **Commit:** `6c00284e` (`main`), both runs. The benchmark's file differs on the `main` this section is added to in two calls that pass a base file's size to `BaseDiskCache::path_for`.
- **Toolchain & profile:** Rust 1.100.0, `bench` profile (optimized), `CARGO_BUILD_JOBS=4`
- **Tools:** `mkfs.erofs` of erofs-utils 1.9.4 (the runs print `mkfs.erofs_(erofs-utils)_1.9.4`); `fsck.erofs` 1.9.4 first on `PATH`; `mke2fs` and `debugfs` from `/usr/sbin`, e2fsprogs 1.47.0 by the follow-up.
- **Machine:** `x86_64`, Intel Xeon 6975P-C, shared host. By the follow-up: 96 online CPUs, one thread a core (96 more possible CPUs offline), and 743.8 GiB of RAM visible to Linux (779,947,432 KiB). It is not the host of the earlier sections.
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws`)
- **Storage (#2097):** every file of a run on one ext4 file system on one network block volume (gp3: 800 GiB, 16,000 provisioned IOPS, 1,000 MiB/s): the tar, the store, the spool, both ext4 disks, both lowers, the cache directory, the jobs' copies and their uppers. The checkout, the build directory and erofs-utils were on the instance's local NVMe. The post says the runs used normal kernel page-cache residency, and the follow-up calls them warm page-cache runs: a phase that reads what an earlier phase wrote can be served from memory, and no run was made deliberately cold. Which pages of the store were resident when a phase began was not sampled. The "bytes read from the device" rows are what the benchmark's process and the children it waited for were accounted during the phase, across all files and devices. The bytes written are `write_bytes` of the same accounting, charged when a page is dirtied; what reached the volume, and when, was not measured.
- **Order and load:** two invocations of the command, each from the corpus's generation on, one straight after the other on 2026-12-02: by the follow-up 21:46:09 to 22:00:41 UTC and 22:00:41 to 22:15:29 UTC. The post's supervisor, which polled every 8 seconds, saw them end after 872.0 and 888.0 seconds. The host was shared. The follow-up has its 1-minute load average from the host's archived `sar` data, sampled every ten minutes and host-wide (the benchmark and other work): 60.77 at 21:50 and 13.01 at 22:00, in run 1, and 10.72 at 22:10, the one sample in run 2.

### Summary (seconds unless a unit is given, both runs)

| | run 1 | run 2 |
|---|---|---|
| corpus tar, wall | 13.756 | 13.952 |
| **ingest, wall** | 18.774 | 18.199 |
| ingest, CPU | 17.41 | 17.16 |
| **ingest, peak memory (KiB)** | 2,370,616 | 2,373,428 |
| ingest, peak memory (MiB) | 2,315.1 | 2,317.8 |
| ingest, write bytes accounted | 12,035,457,024 | 12,035,457,024 |
| **image to ext4, native writer, wall** | 7.327 | 6.541 |
| image to ext4, native writer, CPU | 6.47 | 6.11 |
| image to ext4, native writer, bytes read from the device | 94,371,840 | 0 |
| **image to ext4, tools, wall** | 618.974 | 642.756 |
| image to ext4, tools, CPU | 523.44 | 526.46 |
| tools: staging | 43.387 | 49.907 |
| tools: `mke2fs` | 176.006 | 204.642 |
| tools: `debugfs` | 369.263 | 360.885 |
| image to ext4, tools, bytes read from the device | 211,922,944 | 2,121,728 |
| tools' wall over the native writer's | 84.5 | 98.3 |
| `e2fsck -fn` and three files, native disk, wall | 6.624 | 11.963 |
| `e2fsck -fn` and three files, native disk, CPU | 1.49 | 1.69 |
| `e2fsck -fn` and three files, tool-built disk, wall | 1.259 | 1.268 |
| **image to EROFS lower, wall** | 7.455 | 6.227 |
| image to EROFS lower, CPU | 5.91 | 6.13 |
| image to EROFS lower, bytes read from the device | 201,293,824 | 0 |
| **tar to lower, this crate: ingest and the lower** | 26.229 | 24.426 |
| **tar to lower, `mkfs.erofs`, wall** | 28.180 | 29.845 |
| `mkfs.erofs`, CPU | 29.35 | 30.06 |
| `mkfs.erofs`, write bytes accounted | 22,966,325,248 | 22,966,325,248 |
| image to EROFS lower, write bytes accounted | 11,586,859,008 | 11,586,859,008 |
| image to EROFS lower in a fresh process, wall | 18.763 | 6.272 |
| image to EROFS lower in a fresh process, CPU | 6.20 | 6.18 |
| image to EROFS lower in a fresh process, bytes read from the device | 81,793,024 | 0 |
| **peak memory, the writer in a fresh process (KiB)** | 740,096 | 740,164 |
| peak memory, the writer in a fresh process (MiB) | 722.8 | 722.8 |
| **peak memory, `mkfs.erofs` (KiB)** | 1,087,796 | 1,086,216 |
| peak memory, `mkfs.erofs` (MiB) | 1,062.3 | 1,060.8 |
| `fsck.erofs` on this crate's lower | 0.866 | 0.874 |
| `fsck.erofs` on the tool's lower | 0.870 | 0.885 |
| ext4 disk to extent tree, wall | 11.350 | 11.450 |
| lower to extent tree, wall | 10.053 | 9.796 |
| ext4 base file on a worker with an empty cache, wall | 27.089 | 24.022 |
| ext4 base file on a worker with an empty cache, CPU | 5.66 | 4.66 |
| lower's file on a worker with an empty cache, wall | 25.173 | 31.566 |
| lower's file on a worker with an empty cache, CPU | 4.06 | 4.66 |
| **a job's private copy of the ext4 disk, wall (job 0, job 1)** | 10.181, 13.438 | 4.495, 4.619 |
| a job's private copy, CPU (job 0, job 1) | 4.38, 4.02 | 3.99, 3.95 |
| a job's private copy, write bytes accounted, each job | 11,979,878,400 | 11,979,878,400 |
| **a job's empty upper, wall (job 0, job 1)** | 0.003, 0.002 | 0.002, 0.005 |
| a job's empty upper, bytes allocated, each job | 1,220,608 | 1,220,608 |
| 1,024 pages written to one job's copy, wall | 0.089 | 6.128 |
| capture of that copy, wall | 0.306 | 0.112 |
| SHA-256 of the built disk, the base and a job's copy, wall | 34.570 | 35.244 |

In both runs: the tar's SHA-256 `2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708`, the image id `812890bba1c5aa3a97ed839f417f54dbd4b2daabe528b28f8d33558d951274ddb4`, 2,025,337 inodes, 721 data blobs, 6,038,194,938 unique blob bytes, 6,264,419,305 bytes in the store, and `7982564f23eaaec97e3ad87cf459f74b1ca2bdc48de90a2c2a0106227106624e` for the tool-built disk, the base file and a job's copy. Both ext4 disks are 17,112,760,320 bytes long; the native writer's allocates 11,976,114,176 and 11,976,069,120 and the tools' 12,099,055,616 and 12,099,010,560. This crate's lower is 11,588,861,952 bytes long with 11,586,859,008 allocated, 189,530,112 of it metadata, and 2,025,341 inodes: four more than the image, which by reading #2275 and not by these runs are the `dev`, `proc`, `run` and `sys` a lower's root gets where the image lacks them. The tool's lower is 11,568,992,256 bytes long with 11,569,045,504 and 11,569,004,544 allocated. An upper is 17,112,760,320 bytes long.

### Reading

Both invocations printed every phase through the second job's upper, `e2fsck=clean first_middle_last=match` for both ext4 disks and `fsck_erofs=clean` for both lowers; the post says both exited 0.

- **These are warm page-cache runs, and the store's residency was not sampled.** In run 2 the native ext4 writer, the lower's writer and the fresh process were accounted no read from a device, and the tools' phase 2.1 MB. In run 1 they were accounted 94.4 MB, 201.3 MB, 81.8 MB and 211.9 MB; the store is 6.26 GB. The counter says what a phase was accounted, not which pages were resident before it. No run was a deliberate first read of the image from the volume.
- **From the ingested image, this crate's ext4 writer took 7.327 and 6.541 s where the tools took 618.974 and 642.756 s**, 84.5 and 98.3 times as long in the same run. Of the tools' time `debugfs` is 369.3 and 360.9 s, `mke2fs -d` 176.0 and 204.6 s and staging 43.4 and 49.9 s. The gap is two orders of magnitude and the two runs of either side are within 13% of each other.
- **Between the two writers of this crate nothing is decided.** The lower took 7.455 and 6.227 s and the ext4 disk 7.327 and 6.541 s: the lower the slower by 0.128 s in run 1 and the quicker by 0.314 s in run 2.
- **From the tar, this crate's two phases took less than the tool in both runs**: 26.229 and 24.426 s (ingest and then the lower) against 28.180 and 29.845 s, less by 1.951 and 5.419 s. The two runs of this crate's path are 1.803 s apart and the tool's 1.665 s, so the smaller gap is just above the spread, on two runs. The sum is of two phases that are not next to each other in a run, as in the section on `mkfs.erofs` above, and the two paths leave different things behind (that section, first paragraphs). The tool's CPU time is above its wall time in both runs (29.35 s in 28.180 s, 30.06 s in 29.845 s).
- **The write bytes accounted to the tool's phase are again 1.985 times its lower's length**: 22,966,325,248 for 11,568,992,256. This crate's writer was accounted its lower's allocation, 11,586,859,008.
- **Memory.** Ingest peaked at 2,315.1 and 2,317.8 MiB, the writer in a fresh process at 722.8 MiB in both runs, and the tool at 1,062.3 and 1,060.8 MiB. The peak of this crate's path from a tar is ingest's, about 2.2 times the tool's.
- **The fresh process took 18.763 s in run 1 and 6.272 s in run 2**, with 6.20 and 6.18 s of CPU. In run 1 it read 81.8 MB from the device. The output does not say what the 12.6 s beyond its CPU time waited on.
- **Laying a file down on a worker with an empty cache is mostly waiting, and nothing is decided between the two files.** The cache that is empty is the worker's directory of base files, not the page cache. The ext4 base took 27.089 and 24.022 s with 5.66 and 4.66 s of CPU; the lower took 25.173 and 31.566 s with 4.06 and 4.66 s. The lower is the quicker by 1.916 s in run 1 and the slower by 7.544 s in run 2.
- **Per job: a copy of the disk took 4.5 to 13.4 s, an empty upper 2 to 5 ms.** The four copies took 10.181 and 13.438 s in run 1 and 4.495 and 4.619 s in run 2, each accounted 11,979,878,400 bytes written (`reflinked=false`: ext4 has no reflink), with 3.95 to 4.38 s of CPU; the output does not say why run 1's took two to three times as long. The four uppers took 0.003, 0.002, 0.002 and 0.005 s and allocate 1,220,608 bytes each. The smallest ratio between the two is about 900 (4.495 s against 0.005 s), far outside the spread of either.
- **Two phases waited for something the output does not name.** Checking the native disk, straight after it was written, took 6.624 and 11.963 s with 1.49 and 1.69 s of CPU, where checking the tool-built disk took 1.259 and 1.268 s. Writing 1,024 pages to one job's copy took 0.089 s in run 1 and 6.128 s in run 2.

### What was decided

Nothing is switched by these runs. They are the rows of the largest corpus on a volume that the sections on the shared lower and on `mkfs.erofs` did not have, for the comparison of #1971. The earlier volume runs of this corpus, in the two sections before those, were other invocations at earlier commits on another host and are not compared with these. On this volume, in warm page-cache runs: the native ext4 writer in place of the tools is settled for this corpus as in the earlier records (two orders of magnitude, both runs); a job's part with a shared lower is an upper of 1.22 MB allocated written in milliseconds, in place of a copy of 11.98 GB that took seconds; between the two writers of this crate, and between laying down the base and laying down the lower, two runs decide nothing. From a tar this crate's path was the quicker in both runs by a gap just above the spread; a third run or a quieter host would be needed to call it settled, and it is not compared here with the memory-file-system runs, which were made at an earlier commit, before ingest changed (#2078), on another host.

### Not measured

- Which pages of the store were resident before a phase; a phase run deliberately cold: a first read from the volume, or a host under memory pressure.
- What reached the volume and when; the host's load between the three ten-minute samples; a third run.
- `payload` on this volume; a file system with reflink, where a job's copy could share the base's blocks.
- Anything in a guest (the post says guest boot is measured separately on #1971); arm64; macOS.

_Raw per-run output omitted (58 lines across 2 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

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

A one-file edit in full small wrote 10.21 MiB with P, 2.84 MiB with A, 2.44 MiB with directory packing (B-dir and H-dir), and 2.79 MiB with B-prefix. A wrote the uploaded change and a larger index containing one reference per distinct nonempty file. Both grouping schemes reduced the new pack bytes for this edit. B-dir and H-dir wrote one pack and the index. With B-prefix the edited file left one digest group and joined another, so that commit wrote two packs and the index. The edit is a memo miss: both B layouts and H read all 81,845,233 B of small files again to rebuild their groups, as P did, and A read none. Since the group memo they read only the small uploads of the edited file's group, for B-prefix up to two nonempty prefix groups ([the record of that change](#a-changed-manifest-reuses-the-packs-of-unchanged-groups-the-context_layout-commit-rows-before-and-after-1804)).

Cold storage on full mixed was 2.15 GiB with P and both B layouts, 1.08 GiB with A, and 1.09 GiB with H-dir. The middle edit wrote 18.63–18.64 MiB with P and B, 10.69 MiB with A, and 10.63 MiB with H-dir. A and H referenced the new upload directly.

At 20 ms on scaled small, every direct ImageReader whole read made 41 requests (one index GET and 40 ranges). On scaled mixed, P and both B layouts used seven requests. A and H used six because the selected binary fit in one direct extent. Listing fetched one index for every layout. Its byte size depended on the number of distinct references.

Every unchanged upload wrote zero bytes. P read 1,145,420,170 of the 1,158,564,673 file bytes on full mixed. The other 13,144,503 B are two binaries between the pack threshold and the 8 MiB cap: P and both B layouts reference those uploads as they are, on the cold commit as well, so the data blobs they store cold are that much short of twice the file bytes. Each layout's index comes on top: P's cold total is 12,900,323 B short of twice the file bytes, its index being 244,180 B. A read zero store payload bytes. Both B layouts and H fetched only their index on the memo hit. Their serial HEADs to validate inputs and derived blobs still contributed to elapsed time at positive latency.

An mtime-only change updates inode records in the RVIM payload. Its new hash addresses a new complete index. All layouts issued exactly one PUT for that scenario and reused all data blobs. The “Mtimes B” column gives the exact index size for each layout. On full small it ranged from 2,312,579 B (P) to 2,972,249 B (A). On full mixed it ranged from 238,822 B (H-dir) to 303,535 B (A). The context needs the source times under the approved COPY/ADD semantics. A cache miss copies the incoming timestamps and a hit reuses the timestamps of the cached layer. The lookup key ignores source mtimes in both cases. [Build key implementation](src/build.rs) · [#1661](https://github.com/motivic-ai/rvisor/issues/1661) · [#1755](https://github.com/motivic-ai/rvisor/pull/1755)

**What was decided.** H-dir is the default for digest-transport commits. In the full mixed upload rows, referencing large uploads directly reduces cold storage and the bytes a middle edit writes. In the full small pager rows, directory packs keep the cold request count below A’s for a directory and for a whole-tree read. P still uses the fewest requests for a whole small tree. At the time of this run a changed manifest made B-dir, B-prefix and H-dir fetch every small upload again; with the group memo they fetch the small uploads of the changed groups only (the record at the end of this file). The range reads of large files that the two B layouts make on such a commit are unchanged. Which unreferenced uploads survive collection remains open. [Upload rows](#upload-and-unchanged-commit-at-zero-added-latency) · [Pager rows](#what-the-pager-rows-show) · [Decision on #1804](https://github.com/motivic-ai/rvisor/issues/1804)

### Worker pager reads of the committed context

For each cold commit, this arm connects the warden’s `PagerClientBlobStore` to a `PagerDaemon` over a temporary Unix socket. It uses the worker’s ring protocol, verified cache file descriptors and client-side span cache. Both ends run in the benchmark process, so process CPU includes both ends. Daemon startup and connection setup finish before the timer starts. The daemon uses `PagerConfig::new` with its default 8 MiB fill unit (one default-cap blob, clipped at the tail) and eager verification. A second configuration sets the fill unit to 256 KiB. The order of the two configurations reverses on the middle repetition. Both use an 8 GiB cache budget that also covers the per-job rounded charges for 20,000 small files. Every pass checks the daemon’s eviction count. [Client adapter](../rvisor-worker-pager/src/store_adapter.rs) · [daemon configuration](../rvisor-worker-pager/src/daemon.rs) · [cache and accounting](../rvisor-worker-pager/src/cache.rs)

Each operation starts with a fresh cache directory, daemon and client. **Cold** loads the index and reads the selected complete files. **Warm** reloads the index and repeats the same file sequence on that client and daemon with the previously filled units present. The client retains at most 256 open blob descriptors and their verified spans. A warm read can still issue a ring resolve when a descriptor has left the client cache. Generated sources, the upstream store and pager cache were on tmpfs. Host page residency was not sampled.

The two whole reads use lexical path order and a fixed Fisher–Yates permutation of that order (xorshift64, seed 1). The directory contains the first text file in lexical order. It is `d00/s00` on small and `src/pkg00` on mixed. The single-file cases use that text file and the lexically first binary, where present. Timing includes loading and verifying the index, resolving paths, reading the files and comparing every returned byte against an in-memory copy of the generated input. Cache statistics and upstream counters are sampled outside the timer.

At positive injected latency the upstream wrapper sleeps once per sidecar lookup, HEAD, GET or range GET. It forwards sidecar lookups to the actual store left by the commit. Every lookup missed on every cold whole-context scan, including the scans of A’s uploads, the P/B/H packs and all five layouts’ indexes. On first touch of each raw blob, the pager looked for a sidecar, issued a HEAD, read a prefix of up to 8,192 B by range, and fetched the whole blob to derive and verify a manifest. It then fetched and verified the required units by range. Since the change for #2426 the resolves that share that whole GET write the units they asked for from it and make no fill for them; the rows before and after are under "The Pager Writes the Requested Units from Its Verified Whole GET" at the end of this file. The derived manifest lives in the pager cache. The raw rows distinguish whole GETs from fills and include probe bytes in range traffic. In the store implementation used here, writing a leaf-manifest sidecar takes a separate call from the ordinary blob PUT used for uploads, packs and indexes. [Local store](../rvisor-blob/src/store.rs) · [digest upload](src/context_upload.rs)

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

_Raw output dump omitted (728 lines); see summary tables above or re-run the benchmark command to reproduce._

_Raw output dump omitted (2168 lines); see summary tables above or re-run the benchmark command to reproduce._

_Raw output dump omitted (330 lines); see summary tables above or re-run the benchmark command to reproduce._

_Raw output dump omitted (970 lines); see summary tables above or re-run the benchmark command to reproduce._

## A Changed Manifest Reuses the Packs of Unchanged Groups: the `context_layout` Commit Rows Before and After (#1804)

A digest commit whose manifest the receiver has not seen (an edit, or changed timestamps) rebuilt every small-file pack: the B layouts and H-dir read every small upload again, as the record above says. The receiver now also remembers, for each group of small files it has packed, where each file landed. The key is the SHA-256 of the group's files in path order, each as its upload digest and length; names, modes and times are not in it. On a later commit a group with the same key takes its slices from the memo after a HEAD of each pack (a pack that is one upload was checked with the uploads), and a group that is new or whose pack is gone is packed as before. The memo holds at most 400,000 file slices (twice the entry limit of one context), oldest group out first, and is lost at restart. The 64-manifest memo stays in front of it. A commit through the free `commit` function uses no memo. This section is the upload arm of `context_layout` at `main` and at the change, one invocation after the other.

### Command

```sh
nice -n 19 timeout 40m cargo bench -p rvisor-image --bench context_layout -- --scale 0.002 --full-zero
```

### Environment

- **Commits:** before `4d6e88c04` (`main`); after `a83b15bba` (`storage/context-group-memo`), which differs from it in `src/context_upload.rs`, `src/context_upload/layout.rs` and `tests/context_layout.rs` of this crate. This record was added in the commit after it. `benches/context_layout.rs` is the same file in both. They cannot share a binary: one build directory, the "after" invocation first, then the three files replaced by `main`'s, the crate rebuilt, and the "before" invocation.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws x86_64`)
- **Storage (#2097):** as for the record above: generated sources and the `LocalDirStore` on tmpfs. Host page residency was not sampled.
- **Order and load:** "after" first (952.200 s, one-minute load 14.08 at its start and 7.46 at its end), then "before" (955.413 s, one-minute load 7.01 at its start and 12.74 at its end). The host was shared and other builds ran on it during both. **No wall or CPU time is taken from these runs.** The raw rows carry those columns and they are not compared; what follows is request and byte counters only.

### Summary: commit of an edited manifest, the full trees, zero added latency

Whole-blob GETs made by the commit alone (`commit_get`, `commit_get_B`) under the three layouts that pack small files by group, as defined in the record above. Range reads are a separate column and are not in this table. An arrow gives before → after. The scenarios follow each other on one store: the small edit flips one byte of one text file, the mtimes scenario then changes every timestamp, the middle edit then flips one byte of one binary.

| Full tree | Layout | Small edit GET | Small edit GET B | Mtimes GET | Mtimes GET B | Middle edit GET | Middle edit GET B |
|---|---|---:|---:|---:|---:|---:|---:|
| small | B-dir | 20,000 → 53 | 81,845,233 → 230,039 | 20,000 → 0 | 81,845,233 → 0 | — | — |
| small | B-prefix | 20,000 → 148 | 81,845,233 → 598,592 | 20,000 → 0 | 81,845,233 → 0 | — | — |
| small | H-dir | 20,000 → 53 | 81,845,233 → 230,039 | 20,000 → 0 | 81,845,233 → 0 | — | — |
| mixed | B-dir | 2,000 → 52 | 8,250,806 → 212,396 | 2,000 → 0 | 8,250,806 → 0 | 2,000 → 0 | 8,250,806 → 0 |
| mixed | B-prefix | 2,000 → 10 | 8,250,806 → 41,748 | 2,000 → 0 | 8,250,806 → 0 | 2,000 → 0 | 8,250,806 → 0 |
| mixed | H-dir | 2,000 → 52 | 8,250,806 → 212,396 | 2,000 → 0 | 8,250,806 → 0 | 2,000 → 0 | 8,250,806 → 0 |

`commit_head`, `commit_put`, `commit_put_B`, `commit_range` and `commit_range_B` are the same before and after in each of these cells: the commit writes the same packs and index, makes the same number of HEAD calls and the same range reads. The range reads are of files above the cap, which B-dir and B-prefix read to cut into chunks on every commit that misses the manifest memo: 154 range reads and 1,137,169,364 B on full mixed for each of the three edited commits, before and after. H-dir references those uploads and makes none.

### All 320 upload cells and all 720 pager cells

Five layouts, four trees, the delays each tree runs at and up to nine operations: 320 upload and reader cells and 720 pager cells in each invocation, three repetitions each. In every cell of both invocations the three repetitions agree in every counter column.

- **60 cells differ, all of them commits of an edited manifest** (`small_edit`, `mtimes`, `middle_edit`) under B-dir, B-prefix and H-dir: every such cell of those three layouts, at every tree and delay. In each, `commit_get` and `commit_get_B` fall, and `get` and `get_B` of the whole upload fall by the same amounts.
- **No counter rises in any cell.** `put`, `put_B`, `range` and `range_B` are the same in all 320.
- **HEAD falls in 33 of the 60 cells and is the same in the rest.** These are the scaled mixed tree under all three layouts and the scaled small tree under B-prefix, where some groups hold one file. The pack of such a group is the upload itself. Packing it again made one HEAD for it (the commit's store wrapper asks before it writes), and a memo hit makes none, the commit having checked every upload already. Scaled mixed, H-dir, mtimes: 15 → 11 HEAD calls in the commit.
- **P and A, the cold and unchanged commits and the four reader operations** are the same in every counter, as are all 720 pager cells.
- **Under B-dir, B-prefix and H-dir the mtimes and middle-edit commits make no whole-blob GET after the change**, in any of their cells: every group is unchanged. P is not changed and still fetches every packable file on each commit (on full mixed 2,000 GETs and 8,250,806 B on each of those two commits, before and after). **Under the three grouped layouts a small edit reads the small uploads of the edited file's group**, which for the directory layouts is its directory (53 GETs on full small, 52 on full mixed) and for B-prefix up to two digest groups, the one the file left and the one it joined (on the scaled trees the one it left is then empty and only the other is read).

### Reading

- **Under the grouped layouts an edit no longer fetches every small upload again.** On full small under H-dir, the commit after a one-byte edit read 81,845,233 B in 20,000 GETs and now reads 230,039 B in 53; a timestamp-only change read the same 81,845,233 B and now makes no GET. What remains is one directory, the unit H-dir packs by. The B layouts' range reads of large files are not touched by this change.
- **The index and the HEAD calls are unchanged on the full trees.** The commit still builds and writes the whole index and makes as many HEAD calls as before: on the timestamp-only commit of full small, an index of 2,324,789 B and 20,761 HEAD calls under B-dir and H-dir, and 2,320,697 B and 20,513 under B-prefix, in both invocations. The full trees were run at zero latency only, so what those calls cost at a delay is not measured here.
- **The memo is in the receiver's memory.** It is bounded by slice count, not measured in bytes here, and a restarted receiver packs every group once more.

### What was decided

The group memo is taken for the three grouped layouts, H-dir (the digest default) among them: in all 60 of their edited-manifest cells the commit's GETs of small uploads fall, and no counter rises in any of the 1,040 cells. The counters are deterministic for this benchmark (three repetitions agree in every cell of both invocations), so the decision does not rest on a spread. Nothing is concluded about time.

### Not measured

- Wall and CPU time. They are recorded in the raw rows and excluded from the comparison: the host was shared and not quiet.
- The receiver's memory with a full memo.
- The full trees at 1 and 20 ms; a real object store; content edits in many directories at once (the mtimes scenario changes the timestamps of every directory, and no content); concurrent commits to one receiver; arm64; macOS.
- A group whose pack was removed from the store: covered by a test of this crate, not by this benchmark.

_Raw output dump omitted (970 lines); see summary tables above or re-run the benchmark command to reproduce._

_Raw output dump omitted (970 lines); see summary tables above or re-run the benchmark command to reproduce._

The 2,160 raw pager rows of each invocation are not reproduced: they equal each other in every counter column, and the pager is not changed here.

## The Pager Writes the Requested Units from Its Verified Whole GET: the `context_layout` Pager Rows Before and After (#2426)

On first touch of a raw blob that has no leaf-manifest sidecar, the pager fetches the whole blob to derive and verify its manifest. Before this change it then dropped those bytes and fetched the units it had been asked for again by range (#2426, and the record of the pager rows above). Now the resolves that share that GET write the units they were asked for from the bytes they have, one unit at a time through the commit a range-filled unit goes through. Nothing that was not asked for is written: the cache's files, presence bits, accounting and charges after a resolve are what they were before the change. The bytes are held only while the resolves that share the GET run; once the last of them has returned, a resolve that asks for a unit still missing fills it by range, as before. A blob with a sidecar, a framed blob and the trusted mode are filled as before. This section is the pager arm of `context_layout` at `main` and at the change, one invocation after the other.

### Command

```sh
nice -n 19 timeout 40m cargo bench -p rvisor-image --bench context_layout -- --scale 0.002 --full-zero
```

### Environment

- **Commits:** before `93791cf58` (`main`); after `1244f0a43` (`storage/pager-keep-whole-get`), whose `rvisor-worker-pager` differs from that of `93791cf58` in three files; its tree also holds an earlier version of this record. After the measurement the branch recorded this pair, changed tests only (the pager's production code is the measured one), reworded this record and merged `main`. They cannot share a binary: one build directory, the "after" invocation first on the tree of `1244f0a43`, then the three pager files replaced by those of `93791cf58`, the crate rebuilt, and the "before" invocation. Both exited 0.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04.5 (`Linux 7.0.0-1017-aws x86_64`)
- **Storage (#2097):** as for the pager rows above: generated sources, the upstream store and the pager cache on tmpfs. Host page residency was not sampled.
- **Order and load:** "after" from 05:34:26 to 05:48:29 UTC and "before" from 05:48:36 to 06:04:39 UTC on 2026-12-03. The benchmark printed a 1-minute load average of 8.83 and 9.91 at its two starts. Builds and tests of the author's swath ran on the host in other directories during both invocations. The host was shared. **No wall or CPU time is taken from these runs.** The raw rows carry those columns and they are not compared; what follows is request and byte counters only.

### Summary: the full trees, cold whole read in path order, zero added latency, 8 MiB unit

Counters as defined above ("Worker pager reads of the committed context"): requests are `sidecar + head + get + range` and bytes are `sidecar_B + get_B + range_B`. An arrow gives before → after; a single figure is the same in both.

| Full tree | Layout | `get` (both) | `get_B` (both) | `range` | `fill` | `fill_B` | Whole cold requests | Whole cold B |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| small | P | 11 | 84,157,812 | 22 → 11 | 11 → 0 | 84,157,812 → 0 | 55 → 44 | 168,405,736 → 84,247,924 |
| small | A | 20,001 | 84,817,482 | 40,002 → 20,001 | 20,001 → 0 | 84,817,482 → 0 | 100,005 → 80,004 | 251,488,389 → 166,670,907 |
| small | B-dir | 381 | 84,170,022 | 762 → 381 | 381 → 0 | 84,170,022 → 0 | 1,905 → 1,524 | 171,461,196 → 87,291,174 |
| small | B-prefix | 257 | 84,165,930 | 514 → 257 | 257 → 0 | 84,165,930 → 0 | 1,285 → 1,028 | 170,437,204 → 86,271,274 |
| small | H-dir | 381 | 84,170,022 | 762 → 381 | 381 → 0 | 84,170,022 → 0 | 1,905 → 1,524 | 171,461,196 → 87,291,174 |
| mixed | P | 158 | 1,158,808,853 | 316 → 158 | 158 → 0 | 1,158,808,853 → 0 | 790 → 632 | 2,318,912,042 → 1,160,103,189 |
| mixed | A | 2,041 | 1,158,868,208 | 4,198 → 2,041 | 2,157 → 0 | 1,158,868,208 → 0 | 10,321 → 8,164 | 2,326,323,094 → 1,167,454,886 |
| mixed | B-dir | 196 | 1,158,810,107 | 392 → 196 | 196 → 0 | 1,158,810,107 → 0 | 980 → 784 | 2,319,225,846 → 1,160,415,739 |
| mixed | B-prefix | 413 | 1,158,817,268 | 826 → 413 | 413 → 0 | 1,158,817,268 → 0 | 2,065 → 1,652 | 2,321,008,516 → 1,162,191,248 |
| mixed | H-dir | 80 | 1,158,803,495 | 276 → 80 | 196 → 0 | 1,158,803,495 → 0 | 516 → 320 | 2,318,262,350 → 1,159,458,855 |

The ten "before" cells are the figures of the table above, measured at an earlier commit.

### The same read with the 256 KiB unit

| Full tree | Layout | `get` (both) | `fill` | `fill_B` | Whole cold requests | Whole cold B |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| small | P | 11 | 322 → 311 | 84,157,812 → 81,274,228 | 366 → 355 | 168,405,736 → 165,522,152 |
| small | A | 20,001 | 20,012 → 11 | 84,817,482 → 2,710,105 | 100,016 → 80,015 | 251,488,389 → 169,381,012 |
| small | B-dir | 381 | 389 → 8 | 84,170,022 → 2,062,645 | 1,913 → 1,532 | 171,461,196 → 89,353,819 |
| small | B-prefix | 257 | 502 → 245 | 84,165,930 → 17,062,412 | 1,530 → 1,273 | 170,437,204 → 103,333,686 |
| small | H-dir | 381 | 389 → 8 | 84,170,022 → 2,062,645 | 1,913 → 1,532 | 171,461,196 → 89,353,819 |
| mixed | P | 158 | 4,440 → 31 | 1,158,808,853 → 7,988,662 | 5,072 → 663 | 2,318,912,042 → 1,168,091,851 |
| mixed | A | 2,041 | 6,409 → 1 | 1,158,868,208 → 41,391 | 14,573 → 8,165 | 2,326,323,094 → 1,167,496,277 |
| mixed | B-dir | 196 | 4,447 → 0 | 1,158,810,107 → 0 | 5,231 → 784 | 2,319,225,846 → 1,160,415,739 |
| mixed | B-prefix | 413 | 4,664 → 0 | 1,158,817,268 → 0 | 6,316 → 1,652 | 2,321,008,516 → 1,162,191,248 |
| mixed | H-dir | 80 | 4,447 → 0 | 1,158,803,495 → 0 | 4,767 → 320 | 2,318,262,350 → 1,159,458,855 |

### All 720 cells

Five layouts, four trees, up to five operations, the delays each tree runs at, two unit sizes, cold and warm: 720 cells in each invocation, three repetitions each. In every cell of both invocations the three repetitions agree in every counter column.

- **Cold, 360 cells.** `fill` and `fill_B` are lower after the change in every cell, and `range` and `range_B` fall by exactly the fills that are gone. `sidecar`, `head`, `get` and `get_B` are the same.
- **Cold with the 8 MiB unit, 180 cells.** `fill` is zero in every cell after the change. `range` equals `get` and no range read is longer than 8,192 bytes: what is left is the prefix read the pager makes before the whole GET.
- **Cold with the 256 KiB unit, 180 cells.** `fill` is zero after the change in 153 cells and not in 27, all 27 on a full tree. Besides the fills, the range reads left are again one prefix read per whole GET.
- **Warm, 360 cells.** No upstream request and no upstream byte, before and after.
- **The client's columns** (`resolves`, `local_span_hits`, `pager_read_B`), `cache_blob_files`, `cache_accounted_B` and `file_requested_B` are the same in all 720 cells: the cache holds the same files and accounts the same bytes.
- **No counter is higher after the change in any cell.**

### Reading

- **With this benchmark's serial reader a whole GET serves the resolve that caused it, and nothing after it.** The units that resolve asks for are written from the GET's bytes. When it returns the bytes are dropped; a later resolve finds the units already written in the cache and fills by range only those still missing, as before. Resolves that overlap the first can use the same bytes; this benchmark has none. So a cold read here costs, for each such blob, the prefix read, the whole GET and the later misses.
- **With the 8 MiB unit every fill is gone.** A blob up to the 8 MiB cap is one unit, so any read of it asks for all of it. The larger blobs of this benchmark (the binaries of mixed, which A and H-dir store as one upload each) are read whole in one request, which asks for all their units. For the cold whole-tree read of the full trees, upstream bytes fall to between 50.0% (full mixed, H-dir) and 66.3% (full small, A) of before, and requests to between 62.0% and 80.0%. The byte ratio is highest for A on full small, whose 20,000 uploads are mostly shorter than the 8,192-byte prefix read: that read still fetches such a blob whole, so it is downloaded twice where before it was downloaded three times (81,853,425 of the 166,670,907 bytes after the change are prefix reads).
- **With the 256 KiB unit the fills go where a blob is read in one request, and stay where it is read in pieces.** Full mixed under H-dir, whose large files are read whole: 4,447 fills before, 0 after, and 4,767 requests become 320. Full small under P, whose 8 MiB packs are read one small file at a time: 322 fills before and 311 after. Each pack is fetched whole once and the unit its first read asked for is taken from that; the other units are fetched again by range, so that read still downloads 98.3% of the bytes it did. The fills left in the 27 cells are of two kinds: later units of a pack read a file at a time, and the tail of an index of several units, which the client reads in two resolves, the first unit to learn the length and then the rest (8 of the 311 here, the fills of the one-file read of the same tree).
- **So #2426 is answered in part.** A blob without a sidecar that spans several units and is not asked for in one resolve still costs the whole GET, and then a range fill for each unit that is still missing when a later resolve asks for it: up to about two copies of the blob when those later misses cover nearly all of it. With the default 8 MiB unit that is a direct upload above the cap of which a reader asks for a part, as a guest paging a large file in would, and an index above 8 MiB even when it is read whole, because of the client's two resolves. This benchmark has neither.
- **One range read per whole GET remains**, the prefix read of up to 8,192 bytes that decides whether the blob is framed. For a blob of 8 to 8,192 bytes it is a second copy of the blob (a shorter one has no prefix read). It could be answered from the whole GET; that is not done here.

### What was decided

The change is taken as a step: fills fall in all 360 cold cells and reach zero in 333 of them, and no counter in any of the 720 cells is higher than before. The counters are deterministic for this benchmark (three repetitions agree in every cell of both invocations), so the decision does not rest on a spread. Nothing is concluded about time. #2426 stays open for the blob of several units that is not read in one resolve.

Keeping the whole blob in the cache when a read asks for part of it would have removed those fills too. It was tried on two earlier heads of this change and dropped: the units nobody asked for changed what later presence queries, other jobs' reads and the presence record's own write could afford, and the review reproduced reads that pass on `main` and failed there.

### Not measured

- Wall and CPU time. They are recorded in the raw rows and excluded from the comparison: the host was shared and not quiet.
- The pager's memory. The whole GET's buffer is now held until the resolves that share it return, where before it was dropped once the manifest was derived; resident memory was not measured.
- A cache under pressure, the present-units accounting mode, and a read that races a quarantine: covered by tests of `rvisor-worker-pager`, not by this benchmark.
- A reader that asks for part of a blob larger than one 8 MiB unit, and an index larger than one (see "Reading").
- A blob with a sidecar and the lazy and trusted verification modes (the benchmark's daemon verifies eagerly and its store writes no sidecar for these blobs).
- A real object store; arm64; macOS.

_Raw output dump omitted (2169 lines); see summary tables above or re-run the benchmark command to reproduce._

_Raw output dump omitted (2169 lines); see summary tables above or re-run the benchmark command to reproduce._

---

## Subtree Byte Floors for Small-File Context Groups: `H-dir` vs `H-256K` / `H-1M` / `H-4M` (#1804)

Item 4 of #1804 measures whether rolling small directories up to a minimum byte floor (`ContextLayout::HybridFloor { floor }`, implemented with `FloorGroups` in `src/context_upload/layout.rs`) improves on the default `H-dir` (`ContextLayout::HybridDirectory`) layout. Under `FloorGroups`, any directory whose small-file bytes are below `floor` folds into its parent until the accumulated subtree reaches `floor` or reaches the root. This section records the group distributions (`--groups`) and the full upload, reader, and pager counter matrix (`--scale 0.002 --full-zero`) across all eight layouts (`P`, `A`, `B-dir`, `B-prefix`, `H-dir`, `H-256K`, `H-1M`, `H-4M`) in one invocation on the same host.

### Commands

```sh
cargo bench -p rvisor-image --bench context_layout -- --scale 0.002 --full-zero --groups
cargo bench -p rvisor-image --bench context_layout -- --scale 0.002 --full-zero
```

### Environment

- **Commit:** `e095d6861` (`storage/context-group-floor`, cherry-picked cleanly onto `origin/main` `2256b4771`). This record is added in the follow-up commit on the same branch; neither `src/context_upload/layout.rs` nor `benches/context_layout.rs` changed between the benchmark run and the record commit.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (32 logical CPUs), 78 GiB RAM
- **OS / Kernel:** Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`)
- **Storage (#2097):** generated trees, `LocalDirStore`, and pager caches under `/dev/shm` (`tmpfs`, selected by `benches/context_layout.rs` whenever `/dev/shm` is a directory). Host page residency was not sampled.
- **Load & runtime:** full run completed in `1,375.467 s` (`22m 55s`), exit `0`; 1-minute load average `43.51` at start and `8.08` at end (shared build host with concurrent compilation). **No wall or CPU time is taken from this run.** The raw rows carry those columns and they are excluded from the comparison; what follows is deterministic request and byte counters only (all 3 repetitions agreed in every counter column across all `512` upload/reader cells and all `1,152` pager cells, `0` disagreements).

### Group Distribution (`--groups`, full trees)

| Full tree | Layout | Groups | Min B | Median B | Max B | Min files | Median files | Max files |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `small-full` | `H-dir` | 380 | 179,807 | 215,082 | 251,052 | 52 | 53 | 53 |
| `small-full` | `H-256K` | 20 | 3,979,073 | 4,090,721 | 4,224,958 | 988 | 1,007 | 1,007 |
| `small-full` | `H-1M` | 20 | 3,979,073 | 4,090,721 | 4,224,958 | 988 | 1,007 | 1,007 |
| `small-full` | `H-4M` | 2 | 4,224,958 | 40,922,616.5 | 77,620,275 | 1,007 | 10,000 | 18,993 |
| `mixed-full` | `H-dir` | 39 | 186,914 | 214,922 | 241,920 | 51 | 51 | 52 |
| `mixed-full` | `H-256K` | 1 | 8,250,806 | 8,250,806 | 8,250,806 | 2,000 | 2,000 | 2,000 |
| `mixed-full` | `H-1M` | 1 | 8,250,806 | 8,250,806 | 8,250,806 | 2,000 | 2,000 | 2,000 |
| `mixed-full` | `H-4M` | 1 | 8,250,806 | 8,250,806 | 8,250,806 | 2,000 | 2,000 | 2,000 |

### Upload and Edit Commit Counters (full trees, zero added latency)

| Full tree | Layout | Cold `commit_put` | Cold `commit_put_B` | `small_edit` `commit_get` | `small_edit` `commit_get_B` | `small_edit` `commit_put_B` | `mtimes` `commit_get` |
|---|---|---:|---:|---:|---:|---:|---:|
| `small-full` | `H-dir` | 381 | 84,170,022 | 53 | 230,039 | 2,554,828 | 0 |
| `small-full` | `H-256K` | 21 | 84,158,142 | 1,007 | 4,111,259 | 6,424,168 | 0 |
| `small-full` | `H-1M` | 21 | 84,158,142 | 1,007 | 4,111,259 | 6,424,168 | 0 |
| `small-full` | `H-4M` | 12 | 84,157,845 | 18,993 | 77,620,275 | 10,700,673 | 0 |
| `small-full` | `P` | 11 | 84,157,812 | 20,000 | 81,845,233 | 10,700,640 | 20,000 |
| `small-full` | `A` | 1 | 2,972,249 | 0 | 0 | 2,972,249 | 0 |
| `mixed-full` | `H-dir` | 40 | 8,489,628 | 52 | 212,396 | 451,218 | 0 |
| `mixed-full` | `H-256K` | 2 | 8,488,374 | 2,000 | 8,250,806 | 8,488,374 | 0 |
| `mixed-full` | `H-1M` | 2 | 8,488,374 | 2,000 | 8,250,806 | 8,488,374 | 0 |
| `mixed-full` | `H-4M` | 2 | 8,488,374 | 2,000 | 8,250,806 | 8,488,374 | 0 |
| `mixed-full` | `P` | 156 | 1,145,664,350 | 2,000 | 8,250,806 | 8,494,986 | 2,000 |
| `mixed-full` | `A` | 1 | 303,535 | 0 | 0 | 303,535 | 0 |

### Cold Pager Read Counters (full trees, zero added latency, default 8 MiB fill unit + 256 KiB fill count)

Store: `LocalDirStore` without leaf-manifest sidecars (so cold reads of raw blobs derive the manifest via one whole GET and write requested units from it, per #2503).

| Full tree | Layout | `whole_path` GET | `whole_path` GET B | `directory` GET | `directory` GET B | `one_small` GET | `one_small` GET B | `whole_path` (256 KiB) fills |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `small-full` | `H-dir` | 381 | 84,170,022 | 2 | 2,554,828 | 2 | 2,554,828 | 8 |
| `small-full` | `H-256K` | 21 | 84,158,142 | 2 | 6,424,168 | 2 | 6,424,168 | 309 |
| `small-full` | `H-1M` | 21 | 84,158,142 | 2 | 6,424,168 | 2 | 6,424,168 | 309 |
| `small-full` | `H-4M` | 12 | 84,157,845 | 2 | 10,700,673 | 2 | 10,700,673 | 311 |
| `small-full` | `P` | 11 | 84,157,812 | 2 | 10,700,640 | 2 | 10,700,640 | 311 |
| `small-full` | `A` | 20,001 | 84,817,482 | 54 | 3,202,288 | 2 | 2,975,309 | 11 |
| `mixed-full` | `H-dir` | 80 | 1,158,803,495 | 2 | 451,218 | 2 | 451,218 | 0 |
| `mixed-full` | `H-256K` | 42 | 1,158,802,241 | 2 | 8,488,374 | 2 | 8,488,374 | 31 |
| `mixed-full` | `H-1M` | 42 | 1,158,802,241 | 2 | 8,488,374 | 2 | 8,488,374 | 31 |
| `mixed-full` | `H-4M` | 42 | 1,158,802,241 | 2 | 8,488,374 | 2 | 8,488,374 | 31 |
| `mixed-full` | `P` | 158 | 1,158,808,853 | 2 | 8,494,986 | 2 | 8,494,986 | 31 |
| `mixed-full` | `A` | 2,041 | 1,158,868,208 | 53 | 515,931 | 2 | 307,356 | 1 |

### Reading

- **On the benchmark's regular trees, the roll-up rule collapses into discrete regimes rather than smoothly tuning pack size:**
  - On `small-full` (380 leaf directories averaging ~215 KB under 20 parent directories averaging ~4.09 MB), `H-256K` and `H-1M` produce the exact same 20 groups (3.98–4.22 MB, 988–1,007 files each). Cold `commit_put` and cold whole-tree pager GETs (8 MiB unit) both drop `18.1x` (`381 -> 21`), but a one-byte edit (`small_edit`) re-reads `1,007` uploads (`4,111,259 B`) instead of `53` (`230,039 B`, `17.9x` more bytes) and cold `directory`/`one_small` pager reads pull `6,424,168 B` instead of `2,554,828 B` (`2.51x`).
  - `H-4M` exhibits a sharp threshold cliff on `small-full`: 19 of the 20 parent directories sit just below `4 MiB` (`4,194,304 B`) and fold all the way into the root, leaving 2 groups (one `4.22 MB` / `1,007` files and one `77.62 MB` / `18,993` files). A single-byte edit in the root group re-reads `18,993` uploads (`77,620,275 B`, `337x` more bytes than `H-dir` and `94.8%` of `P`).
  - On `mixed-full` (39 leaf directories averaging ~215 KB, total `8,250,806 B` of small files), all three floors (`256 KiB`, `1 MiB`, `4 MiB`) fold every small file into a single `2,000`-file (`8.25 MB`) group. Cold whole-tree pager GETs fall from `80` to `42` (`1.90x`), but `small_edit` re-reads all `2,000` uploads (`8,250,806 B` vs `52` / `212,396 B` under `H-dir`, `38.8x`) and cold `directory`/`one_small` reads pull `8,488,374 B` instead of `451,218 B` (`18.8x`).
- **At the 256 KiB pager fill unit without sidecars**, larger small-file packs increase secondary fills on cold whole-tree reads (`8 -> 309`/`311` fills on `small-full`, `0 -> 31` fills on `mixed-full`).

### What was decided

**Keep `H-dir` (`ContextLayout::HybridDirectory`) as the default digest-commit layout** (no change to `DIGEST_LAYOUT`). `H-dir` preserves single-directory incremental edit blast radius (`53` / `52` GETs on `small-full` / `mixed-full`) and compact single-directory cold reads, whereas a subtree byte floor either wipes out incremental group reuse on shallow trees (`mixed-full`) or triggers severe threshold cliffs (`H-4M` on `small-full`). `ContextLayout::HybridFloor` and `FloorGroups` remain in the `#[doc(hidden)]` layout module and benchmark harness for future evaluation if real-world tiny-directory workloads show cold-read request count dominating on high-latency object stores.

### Not measured

- Wall and CPU time (excluded because the host was shared and loaded).
- Real irregular source repositories (e.g., monorepos with skewed directory depths) and real high-latency S3/object-store round trips.
- Non-roll-up grouping rules (such as sibling bin-packing up to a floor without folding into ancestors).
- `arm64` and macOS.

<details>
<summary>Verbatim `--groups` output (`e095d6861`)</summary>

```csv
record,layout,tree,groups,min_B,median_B,max_B,min_files,median_files,max_files
groups,H-dir,small-full,380,179807,215082,251052,52,53,53
groups,H-256K,small-full,20,3979073,4090721,4224958,988,1007,1007
groups,H-1M,small-full,20,3979073,4090721,4224958,988,1007,1007
groups,H-4M,small-full,2,4224958,40922616.5,77620275,1007,10000,18993
groups,H-dir,mixed-full,39,186914,214922,241920,51,51,52
groups,H-256K,mixed-full,1,8250806,8250806,8250806,2000,2000,2000
groups,H-1M,mixed-full,1,8250806,8250806,8250806,2000,2000,2000
groups,H-4M,mixed-full,1,8250806,8250806,8250806,2000,2000,2000
```

</details>

_Raw output dump omitted (1546 lines); see summary tables above or re-run the benchmark command to reproduce._

_Raw output dump omitted (3466 lines); see summary tables above or re-run the benchmark command to reproduce._

---

## Leaf-Manifest Sidecars for Digest Context Uploads Above the Blob Cap (#2426)

Compares `rvisor-image::context_upload::put_files` before (`1536bb92ed23d120299fa3a8fe1974205229e1f4`, adding the `one_large_partial` pager operation with no sidecar write) and after (`dd20993594037cfe0994ae68f3c7193a566e2e11`, writing a leaf-manifest sidecar via `BlobStore::store_leaf_manifest` for per-file digest uploads strictly larger than `opts.ingest.blob_cap`, default 8 MiB), run back to back in the same checkout on the same machine.

### Command

```sh
cargo bench -p rvisor-image --bench context_layout -- --scale 0.002
```

Run once at `1536bb92ed23d120299fa3a8fe1974205229e1f4` (before) and immediately after at `dd20993594037cfe0994ae68f3c7193a566e2e11` (after), each running 3 repetitions across all 8 layouts (`P`, `A`, `B-dir`, `B-prefix`, `H-dir`, `H-256K`, `H-1M`, `H-4M`), both scaled trees (`small`: 40 text files; `mixed`: 4 text files + 1 full-size `10,904,777`-byte binary `blobs/blob000.bin`), and store latencies `0`, `1`, and `20 ms`.

### Environment

- **Machine:** AMD Ryzen 9 9950X3D (32 logical CPUs), 78 GiB RAM, WSL2 Linux `6.18.58.1` x86_64.
- **Storage:** `LocalDirStore` on `/dev/shm` (`tmpfs`), `PagerDaemon` cache on `/dev/shm` (`tmpfs`).
- **Load:** shared build host; 1-minute `/proc/loadavg` was `6.29` → `9.04` during the before run (`577.463 s`) and `10.84` → `14.59` during the after run (`615.696 s`). Decisions below rest on deterministic store/pager request and byte counters only (0 disagreements across all 3 repetitions in every one of the 384 upload/reader cells and 960 pager cells in both runs); timing columns are not results.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).

### Summary: Cold Partial Read (`one_large_partial`: 4,096 B at offset 0 of `blobs/blob000.bin`, 10,904,777 B)

Identical across all 3 repetitions and all 3 latencies (`0`, `1`, `20 ms`) on `LocalDirStore`. `H-dir` and `A` are identical on this operation; `H-256K`, `H-1M`, and `H-4M` differ only in the index size (`1,277 B` vs `1,376 B`).

| Layout | Fill unit | Phase | `sidecar` / `hits` | `head` | `get` (whole) | `range` | `sidecar_B` | `get_B` | `range_B` | Total upstream bytes | Total upstream reqs |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `H-dir` | 256 KiB | Before | `2 / 0` | 2 | 2 | 2 | 0 | 10,906,153 | 9,568 | 10,915,721 | 8 |
| `H-dir` | 256 KiB | After | `2 / 1` | 2 | 1 | 2 | 5,368 | 1,376 | 263,520 | **270,264** | **7** |
| `H-dir` | 8 MiB | Before | `2 / 0` | 2 | 2 | 2 | 0 | 10,906,153 | 9,568 | 10,915,721 | 8 |
| `H-dir` | 8 MiB | After | `2 / 1` | 2 | 1 | 2 | 5,368 | 1,376 | 8,389,984 | **8,396,728** | **7** |
| `H-256K`/`1M`/`4M` | 256 KiB | Before | `2 / 0` | 2 | 2 | 2 | 0 | 10,906,054 | 9,469 | 10,915,523 | 8 |
| `H-256K`/`1M`/`4M` | 256 KiB | After | `2 / 1` | 2 | 1 | 2 | 5,368 | 1,277 | 263,421 | **270,066** | **7** |
| `H-256K`/`1M`/`4M` | 8 MiB | Before | `2 / 0` | 2 | 2 | 2 | 0 | 10,906,054 | 9,469 | 10,915,523 | 8 |
| `H-256K`/`1M`/`4M` | 8 MiB | After | `2 / 1` | 2 | 1 | 2 | 5,368 | 1,277 | 8,389,885 | **8,396,530** | **7** |

### Summary: Cold Full Read (`one_large`: all 10,904,777 B of `blobs/blob000.bin`) and Upload Cost (`H-dir`, `mixed`)

| Operation | Fill unit | Phase | `sidecar` / `hits` | `head` | `get` | `range` | `sidecar_B` | `get_B` | `range_B` | Total upstream bytes | Total upstream reqs |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `one_large` | 8 MiB | Before | `2 / 0` | 2 | 2 | 2 | 0 | 10,906,153 | 9,568 | 10,915,721 | 8 |
| `one_large` | 8 MiB | After | `2 / 1` | 2 | 1 | 3 | 5,368 | 1,376 | 10,906,153 | **10,912,897** | **8** |
| `one_large` | 256 KiB | Before | `2 / 0` | 2 | 2 | 2 | 0 | 10,906,153 | 9,568 | 10,915,721 | 8 |
| `one_large` | 256 KiB | After | `2 / 1` | 2 | 1 | 43 | 5,368 | 1,376 | 10,906,153 | **10,912,897** | 48 |

Upload cost (`mixed`, `H-dir`, zero added latency):
- `cold`: `put` `6 -> 7` (`+1` sidecar PUT), `put_B` `10,919,308 -> 10,924,676` (`+5,368 B`, `0.049%` of the 10.4 MiB file).
- `middle_edit` (editing the 10.4 MiB file): `put` `2 -> 3` (`+1` sidecar PUT), `put_B` `10,906,153 -> 10,911,521` (`+5,368 B`).
- `small` tree (all 40 files `<= 8 MiB`), `unchanged`, `small_edit`, and `mtimes`: `0` extra PUTs and `0` extra bytes across every layout.

### Reading

- **Partial read of a large direct upload (`one_large_partial`):** Eliminates the verifying whole-blob `GET` of `blobs/blob000.bin` (`get`: `2 -> 1`, `get_B`: `10,906,153 B -> 1,376 B`, leaving only the index blob's GET). Total upstream bytes drop **40.4×** at the 256 KiB unit (`10,915,721 B -> 270,264 B`, a 97.5% reduction) and **23.1%** at the default 8 MiB unit (`10,915,721 B -> 8,396,728 B`, scaling higher on larger binaries up to 256 MiB), with 1 fewer upstream request (`8 -> 7`).
- **Full read of a large direct upload (`one_large`, `whole_path`, `whole_shuffled`):** At the default 8 MiB fill unit, total upstream requests are unchanged (`8` vs `8`) and total bytes drop by `2,824 B` (`10,912,897` vs `10,915,721`, saving the 8 KiB prefix probe minus the `5,368 B` sidecar). At the non-default 256 KiB unit, a single-call full-file read trades the single verifying whole `GET` for 42 × 256 KiB range fills (same bytes, `48` vs `8` requests), whereas partial reads drop from `10.9 MB` to `270 KB`.
- **Single-unit blobs (`<= 8 MiB`):** Untouched (zero sidecar objects written), keeping `#2503`'s single-GET fill path and avoiding per-file sidecar fan-out on small files.

### What was decided

Keep writing leaf-manifest sidecars in `rvisor-image::context_upload::put_files` strictly when `buf.len() > opts.ingest.blob_cap` (`8 MiB` default), computed in a single SHA-256 pass via `LeafManifest::compute` and persisted through `BlobStore::store_leaf_manifest`.

### Not measured

- `--full-zero` (20,000-file / 40-binary full trees); `blobs/blob000.bin` in `--scale 0.002` is already a full-size `10,904,777`-byte binary exercising the `> 8 MiB` path, and `put_files` sidecar creation scales linearly per `> 8 MiB` file.
- `S3Store` over a real network (measured here on `LocalDirStore` on `tmpfs`, where `get_leaf_manifest_sidecar` returns `Ok(None)` on a miss and `store_leaf_manifest` writes one `.lm` file).
- Quiet-host wall timings (shared host; counters only).

_Raw per-run output omitted (2716 lines across 1 run block(s)); all headline metrics are preserved in the summary tables above and reproducible via the command above._

## Image Ingest Memory Attribution and Phase-Drop / Compact-Packer Reduction (`ingest_memory`, #2334)

Issue #2334 asked for:

1. A committed structural attribution of the ~2,315 MiB (`1,198 B/inode`, or `1,066 B/inode` above the 256 MiB small-file budget) peak memory of `ingest_rootfs_tar` on `files-2000000` (`2,025,337` inodes).
2. The cheapest reduction justified by the attribution, with zero image-format change.
3. An explanation of why ~1.0–1.5 GiB stays resident after `ingest_rootfs_tar` returns.

### Command

```sh
cargo bench -p rvisor-image --bench ingest_memory -- --corpora files-50000,files-2000000 --second-ingest
```

### Environment

- **Commits:** before `73b6bba9f` (adds `ingest_rootfs_tar_profiled` and `benches/ingest_memory.rs` on unmodified ingest behavior); after `bfe8bcf81` (flat `CompactBlobSlice`/`PackedRuns` in `ExtentPacker`, `FileContent::Packed`, flat `small_run_by_ino: Vec<u32>` replacing `file_extents_by_ino: Vec<Vec<ResolvedExtent>>`, and explicit drops of dead Phase 1/2/3 scratch structures before `to_envelope()` and `put_index()`). Both binaries were compiled with `--profile bench` and executed back-to-back in alternating pairs (`before 1`, `after 1`, `before 2`, `after 2`) on one host in one sitting.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (32 logical CPUs), 78 GiB RAM, WSL2 Linux `6.18.58.1` x86_64
- **Storage:** isolated temporary directories on ext4 (`LocalDirStore` and anonymous spool)
- **Image determinism:** Every run produced the exact same `image_id` and stats:
  - `files-50000`: `50,674` inodes, `50,000` files, `149,760,319` unique blob bytes, `18` data blobs, `image_id=81e5f62f0f285e684e351c65e01e8669bb4ffc1200e8dab804a3848cf3c51aae0d`.
  - `files-2000000`: `2,025,337` inodes, `2,000,000` files, `6,038,194,938` unique blob bytes, `721` data blobs, `image_id=812890bba1c5aa3a97ed839f417f54dbd4b2daabe528b28f8d33558d951274ddb4`.

### Baseline Structural Attribution (`files-2000000`, `73b6bba9f`, `after_encode`)

At `after_encode` on `73b6bba9f`, `VmRSS = 2,086.27 MiB` (`1,080.1 B/inode`), of which **`1,956.70 MiB` (`1,013.0 B/inode`, 93.8% of RSS)** is directly accounted live structures (`129.58 MiB` / `67.1 B/inode` unattributed allocator/page overhead). Inside the subsequent `store.put_index(&envelope)`, serializing the `215.74 MiB` envelope to a second buffer lifts `VmHWM` to **`2,301.01 / 2,300.72 MiB`** (`1,191 B/inode`).

| Field | Structure | Accounted | Per inode |
|---|---|---:|---:|
| `packed_runs_inner_bytes` | `ExtentPacker` per-run `Vec<BlobSlice>` inner buffers (1.98M `Vec`s at cap 4) | 333.18 MiB | 172.5 B |
| `in_memory_payload_bytes` | `FileContent::InMemory` retained file bytes (256 MiB budget) | 256.00 MiB | 132.5 B |
| `nodes_vec_bytes` | `TreeState::nodes` (`Vec<Node>`, `size_of::<Node>() == 112`) | 224.00 MiB | 116.0 B |
| `envelope_bytes` | Encoded `IndexEnvelope` (`refs` + `payload`) | 215.74 MiB | 111.7 B |
| `small_dedupe_bytes` | Phase 2 `small_dedupe: HashMap<[u8; 32], usize>` | 164.00 MiB | 84.9 B |
| `dir_btree_est_bytes` | Directory `BTreeMap<Vec<u8>, DirSlot>` node estimate (12,788 dirs, 2,029,243 dirents) | 131.69 MiB | 68.2 B |
| `index_inodes_bytes` | `ImageIndex::inodes` (`2,025,337 × 64 B`) | 123.62 MiB | 64.0 B |
| `file_extents_inner_bytes` | Phase 2 `file_extents_by_ino` inner `Vec<ResolvedExtent>` buffers (2M `Vec`s) | 106.81 MiB | 55.3 B |
| `index_string_intern_bytes` | Phase 3 `string_intern: HashMap<&[u8], u32>` | 100.00 MiB | 51.8 B |
| `dfs_node_to_ino_bytes` | Phase 1 `node_to_ino: HashMap<usize, ImageInodeId>` | 68.00 MiB | 35.2 B |
| `packed_runs_outer_bytes` | `ExtentPacker` outer `Vec<Vec<BlobSlice>>` | 48.00 MiB | 24.9 B |
| `index_extents_bytes` | `ImageIndex::extents` | 48.00 MiB | 24.9 B |
| `file_extents_outer_bytes` | Phase 2 `file_extents_by_ino` outer `Vec` | 46.36 MiB | 24.0 B |
| `index_dirents_bytes` | `ImageIndex::dirents` | 32.00 MiB | 16.6 B |
| `dfs_ordered_nodes_bytes` | Phase 1 `ordered_nodes: Vec<usize>` | 16.00 MiB | 8.3 B |
| `index_string_pool_bytes` | `ImageIndex::string_pool` | 16.00 MiB | 8.3 B |
| `dir_name_heap_bytes` | Directory entry `Vec<u8>` name heap buffers | 15.37 MiB | 8.0 B |
| `dfs_nlinks_bytes` | Phase 1 `nlinks: Vec<u32>` | 8.00 MiB | 4.1 B |
| `in_memory_arc_overhead_bytes` | `Arc<Vec<u8>>` control blocks (89,246 in-memory files) | 3.40 MiB | 1.8 B |

*(Remaining `< 0.3 MiB` fields: `index_xattrs_bytes` 0.22 MiB, `xattr_bytes` 0.13 MiB, `symlink_bytes` 0.10 MiB, `index_ref_map_bytes` 0.04 MiB, `index_refs_bytes` 0.03 MiB.)*

Two structural findings dominate the baseline:

1. **`ExtentPacker` + `file_extents_by_ino` alone accounted for `534.35 MiB` (`276.6 B/inode`) and ~4 million small heap allocations:** `ExtentPacker` stored `Vec<Vec<BlobSlice>>` where each of `1,985,019` single-slice small-file runs pushed into an empty `Vec::new()`, growing to capacity 4 (`4 × 44 B = 176 B` per file = `333.18 MiB` inner + `48.00 MiB` outer = `381.18 MiB`). `finalize` then copied every run into `file_extents_by_ino: Vec<Vec<ResolvedExtent>>` (`153.17 MiB`, another 2 million `Vec` allocations).
2. **Dead Phase 1, Phase 2, and Phase 3 structures stayed alive through `index.to_envelope()` and `store.put_index()`:** `FileContent::InMemory` (`259.40 MiB`), `small_dedupe` (`164.00 MiB`), `packed_runs` (`381.18 MiB`), `file_extents_by_ino` (`153.17 MiB`), `TreeState::nodes` + directory `BTreeMap`s (`371.06 MiB`), `dfs_*` (`92.00 MiB`), and `string_intern` (`100.00 MiB`) were all simultaneously resident while encoding and writing `IndexEnvelope` (`215.74 MiB` × 2).

### Paired Before/After Summary (`before 1`, `after 1`, `before 2`, `after 2`)

**`files-2000000` (`2,025,337` inodes)**

| Metric (MiB unless noted) | before 1 (`73b6bba9f`) | after 1 (`bfe8bcf81`) | before 2 (`73b6bba9f`) | after 2 (`bfe8bcf81`) |
|---|---:|---:|---:|---:|
| after_walk accounted | 630.94 | 630.94 | 630.94 | 630.94 |
| after_walk VmRSS | 705.65 | 705.66 | 705.65 | 705.66 |
| after_dfs accounted | 722.94 | 722.94 | 722.94 | 722.94 |
| after_pack accounted | 1421.04 | 511.05 | 1421.04 | 511.05 |
| after_pack VmRSS | 1537.25 | 883.71 | 1537.26 | 883.71 |
| after_pack VmHWM | 1566.64 | 1102.41 | 1566.38 | 1102.57 |
| after_index_tables accounted | 1740.95 | 830.96 | 1740.95 | 830.96 |
| after_index_tables VmRSS | 1870.55 | 1198.40 | 1870.55 | 1198.40 |
| after_encode accounted | 1956.70 | 435.62 | 1956.70 | 435.62 |
| after_encode VmRSS | 2086.27 | 1007.07 | 2086.28 | 1007.06 |
| **after_return VmHWM (peak)** | 2301.01 | 1231.21 | 2300.72 | 1231.00 |
| **after_return VmRSS** | 997.98 | 489.45 | 997.98 | 489.45 |
| after_drop_store VmRSS | 997.98 | 489.45 | 997.98 | 489.45 |
| 2nd ingest after_encode VmRSS | 2130.53 | 1053.71 | 2130.53 | 1053.71 |
| 2nd ingest after_return VmRSS | 1338.29 | 490.80 | 1338.30 | 490.80 |
| **2nd ingest VmHWM (peak)** | 2345.30 | 1256.56 | 2344.73 | 1257.29 |
| ingest elapsed to after_encode (ms) | 29301.2 | 34180.8 | 25727.0 | 24412.0 |

**`files-50000` (`50,674` inodes)**

| Metric (MiB unless noted) | before 1 (`73b6bba9f`) | after 1 (`bfe8bcf81`) | before 2 (`73b6bba9f`) | after 2 (`bfe8bcf81`) |
|---|---:|---:|---:|---:|
| after_pack accounted | 173.48 | 13.96 | 173.48 | 13.96 |
| after_encode accounted | 186.54 | 11.50 | 186.54 | 11.50 |
| after_encode VmRSS | 192.65 | 165.54 | 192.66 | 165.54 |
| **after_return VmHWM (peak)** | 197.81 | 173.98 | 197.81 | 173.98 |
| after_return VmRSS | 162.81 | 165.54 | 162.82 | 165.54 |
| **2nd ingest VmHWM (peak)** | 199.77 | 176.77 | 199.78 | 176.77 |

### Reading & Answer to Item 3 (Post-Return Resident Memory)

- **Peak `VmHWM` on `files-2000000` drops 46.5% (`2,301.01 / 2,300.72 MiB` -> `1,231.21 / 1,231.00 MiB`, or `1,191 -> 637 B/inode`, saving `1,070 MiB`),** with zero spread across both paired runs. Peak accounted live heap drops **57.5%** (`1,956.70 MiB` at `after_encode` -> `830.96 MiB` at `after_index_tables`, and `435.62 MiB` at `after_encode`).
- **`packed_runs` + `file_extents_by_ino` drops 11.2× (`534.35 MiB` -> `47.76 MiB`: `40.03 MiB` flat `PackedRuns` + `7.73 MiB` flat `small_run_by_ino`),** eliminating ~4 million small per-file `Vec` heap allocations.
- **Why memory stays resident after `ingest_rootfs_tar` returns (#2334 item 3):** Dropping `LocalDirStore` changes `VmRSS` by `0 KiB` (`after_return == after_drop_store`), and running a second full `files-2000000` ingest in the same process reuses those pages with essentially flat `VmHWM` (`2,301 -> 2,345 MiB` before; `1,231 -> 1,257 MiB` after) and `VmRSS` returning to the same plateau (`489.45 -> 490.80 MiB` after). Nothing in `rvisor-image` leaks or stays referenced; the retained `VmRSS == VmData` is glibc `ptmalloc2` `brk`-arena free-list retention from small allocations (`< MMAP_THRESHOLD`). Eliminating the ~4 million small `Vec` allocations cuts that post-return retained RSS in half (`997.98 MiB` / `1,338.30 MiB` after 2nd ingest -> `489.45 MiB` / `490.80 MiB`).
- **Elapsed time** on `files-2000000` overlaps (`29.30 s / 25.73 s` before vs `34.18 s / 24.41 s` after; spread across runs is wider than the difference, so no wall-time speedup is claimed).

### What Was Decided

Take the flat `ExtentPacker` (`CompactBlobSlice` / `PackedRuns`) and early phase drops (`bfe8bcf81`): ~46.5% peak `VmHWM` reduction (`-1,070 MiB`) and ~51–63% lower post-return allocator retention on `files-2000000`, with identical `image_id`s and zero image-format changes. Further cuts (e.g., shrinking `Node` or directory `BTreeMap`s or `string_intern`) are deferred until a larger corpus warrants them.

_Raw output dump omitted (702 lines); see summary tables above or re-run the benchmark command to reproduce._

---

## Image Ingest Small-File Deduplication Key Comparison (`ingest_dedup`, #2335)

Measured what SHA-256 costs on the small-file packing path (`0 < len <= 65,536 B`) relative to whole-tar ingest, compared four dedup-key strategies in one sitting (`sha2-single`, `rotary-batch`, `fxhash-verify-mem`, `fxhash-verify-spool`), and verified the chosen strategy (`fxhash64` + length + exact byte verification with bounded collision chains) in paired before/after end-to-end `ingest_memory` runs.

### Commands

```bash
# Strategy comparison on real corpora (natural duplicate rate: 0.56% on files-50000, 0.75% on files-2000000)
cargo bench -p rvisor-image --bench ingest_dedup -- --corpora files-50000,files-2000000 --reps 3

# High-duplicate stress sitting (25% synthetic duplicates appended on top of files-50000)
cargo bench -p rvisor-image --bench ingest_dedup -- --corpora files-50000 --reps 3 --dup-pct 25

# Paired end-to-end before (SHA-256, commit bb2c836b5) vs after (fxhash64 + verify, commit 450767291), 2 alternating pairs
cargo bench -p rvisor-image --bench ingest_memory -- --corpora files-50000,files-2000000 --no-second-ingest
```

### Environment & Metadata

- **Commits:** strategy benchmark at `450767291` (after); paired end-to-end `ingest_memory` alternating `bb2c836b5` (before, SHA-256) and `450767291` (after, `fxhash64` + byte verification).
- **Toolchain & profile:** `rustc 1.100.0`, Cargo `--release` (`bench` profile), `compile_sha_ext=false`, `runtime_sha_ext=true` (x86-64 SHA-NI enabled dynamically by `sha2`), `rotary_backend=avx512-16` (`16` lanes, `batch_size=32`).
- **Hardware / OS:** Linux x86_64 (AMD Ryzen 9 9950X3D, 32 logical CPUs, 78 GiB RAM, WSL2 Linux `6.18.58.1`, ext4 filesystem).
- **Corpora:** deterministic `files-50000` (`50,000` regular files, `149,762,908 B`, `49,718` unique / `282` natural duplicates, all in 256 MiB memory budget) and `files-2000000` (`2,000,000` regular files, `6,038,363,176 B`, `1,985,019` unique / `14,981` natural duplicates, `268,435,197 B` in-memory prefix + spool file).
- **Not measured on this host:** arm64 Linux (SHA2 crypto extension behavior on arm64), `--dup-pct 25` on `files-2000000`, and hosts without x86-64 SHA-NI / AVX-512 (where `sha2-single` and `rotary-batch` would be slower relative to `fxhash64`).

### Strategy Benchmark Results (`ingest_dedup`, 3 rotated reps per corpus)

#### `files-50000` — natural duplicates (`50,000` files, `49,718` unique, `282` duplicates; whole ingest = `287.03 ms` wall / `287.03 ms` CPU at `450767291`)

| Strategy | Wall ms `med [min..max]` | CPU ms `med` | Speedup vs `sha2-single` | Share of `ingest` (wall / CPU) | Throughput (MiB/s) | Verify checks | Spool reads (bytes) | Verify mode |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `sha2-single` | 61.20 [61.06..61.56] | 61.21 | 1.00x | 21.32% / 21.32% | 2333.7 | 0 | 0 (0 B) | `n/a` |
| `rotary-batch` | 52.10 [52.00..52.40] | 52.10 | 1.17x | 18.15% / 18.15% | 2741.3 | 0 | 0 (0 B) | `n/a` |
| `fxhash-verify-mem` | 19.74 [19.70..19.75] | 19.74 | 3.10x | 6.88% / 6.88% | 7236.0 | 282 | 0 (0 B) | `mem` |
| `fxhash-verify-spool` | 20.02 [19.93..20.03] | 20.02 | 3.06x | 6.98% / 6.98% | 7133.8 | 282 | 282 (2,589 B) | `spool_pread` |

#### `files-2000000` — natural duplicates (`2,000,000` files, `1,985,019` unique, `14,981` duplicates; whole ingest = `16,620.36 ms` wall / `14,707.64 ms` CPU at `450767291`)

| Strategy | Wall ms `med [min..max]` | CPU ms `med` | Speedup vs `sha2-single` | Share of `ingest` (wall / CPU) | Throughput (MiB/s) | Verify checks | Spool reads (bytes) | Verify mode |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `sha2-single` | 3043.27 [2929.73..3092.69] | 3043.23 | 1.00x | 18.31% / 20.69% | 1892.3 | 0 | 0 (0 B) | `n/a` |
| `rotary-batch` | 2168.24 [2129.96..2238.81] | 2168.06 | 1.40x | 13.05% / 14.74% | 2655.9 | 0 | 0 (0 B) | `n/a` |
| `fxhash-verify-mem` | 1130.77 [1125.95..1131.27] | 1130.40 | 2.69x | 6.80% / 7.69% | 5092.7 | 14,981 | 809 (17,426 B) | `hybrid_256m` |
| `fxhash-verify-spool` | 1144.78 [1143.91..1178.18] | 1144.32 | 2.66x | 6.89% / 7.78% | 5030.4 | 14,981 | 14,981 (168,238 B) | `spool_pread` |

#### `files-50000` — `--dup-pct 25` stress (`66,666` packable files, `49,718` unique, `16,948` duplicates, `198,976,744 B`)

| Strategy | Wall ms `med [min..max]` | CPU ms `med` | Speedup vs `sha2-single` | Share of `ingest` (wall / CPU) | Throughput (MiB/s) | Verify checks | Spool reads (bytes) | Verify mode |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `sha2-single` | 81.20 [80.97..82.28] | 81.20 | 1.00x | n/a | 2336.9 | 0 | 0 (0 B) | `n/a` |
| `rotary-batch` | 70.52 [70.30..75.10] | 70.53 | 1.15x | n/a | 2690.8 | 0 | 0 (0 B) | `n/a` |
| `fxhash-verify-mem` | 34.79 [33.14..36.21] | 34.80 | 2.33x | n/a | 5453.9 | 16,948 | 0 (0 B) | `mem` |
| `fxhash-verify-spool` | 40.20 [39.31..40.74] | 40.21 | 2.02x | n/a | 4719.9 | 16,948 | 16,948 (49,216,425 B) | `spool_pread` |

### Paired End-to-End Verification (`ingest_memory`, `before=bb2c836b5` vs `after=450767291`)

Two alternating pairs (`before-1`, `after-1`, `before-2`, `after-2`) on the same host with identical `seed=1971`, `--no-second-ingest`:

#### `files-50000` (`image_id = 81e5f62f0f285e684e351c65e01e8669bb4ffc1200e8dab804a3848cf3c51aae0d` — identical across all 4 runs)

| Run | `after_walk` (ms) | Phase 2 pack delta `after_dfs -> after_pack` (ms) | Total `after_encode` (ms) | `after_pack` `VmHWM` (MiB) | Peak `VmHWM` (MiB) | `after_return` `VmRSS` (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| before-1 (`bb2c836b5`) | 116.3 | 150.4 | 309.5 | 174.05 | 174.05 | 165.55 |
| after-1 (`450767291`) | 110.8 | 108.3 | 258.6 | 174.30 | 174.30 | 166.14 |
| before-2 (`bb2c836b5`) | 111.5 | 146.6 | 297.1 | 174.05 | 174.05 | 165.55 |
| after-2 (`450767291`) | 113.2 | 110.7 | 266.1 | 174.48 | 174.48 | 166.20 |

#### `files-2000000` (`image_id = 812890bba1c5aa3a97ed839f417f54dbd4b2daabe528b28f8d33558d951274ddb4` — identical across all 4 runs)

| Run | `after_walk` (ms) | Phase 2 pack delta `after_dfs -> after_pack` (ms) | Total `after_encode` (ms) | `after_pack` `VmHWM` (MiB) | Peak `VmHWM` (MiB) | `after_return` `VmRSS` (MiB) |
|---|---:|---:|---:|---:|---:|---:|
| before-1 (`bb2c836b5`) | 8107.0 | 12640.5 | 22642.5 | 1099.65 | 1228.32 | 489.45 |
| after-1 (`450767291`) | 5521.7 | 6750.2 | 14123.7 | 1078.24 | 1231.26 | 489.39 |
| before-2 (`bb2c836b5`) | 5766.6 | 9304.3 | 16958.3 | 1099.83 | 1228.52 | 489.45 |
| after-2 (`450767291`) | 4882.4 | 8636.4 | 15422.7 | 1078.64 | 1231.42 | 489.45 |

### What Was Decided

1. **SHA-256 was a material share of small-file ingest CPU even with hardware SHA-NI (`runtime_sha_ext=true`):** `sha2-single` takes `61.20 ms` wall / `61.21 ms` CPU on `files-50000` (`21.32%` of the `450767291` ingest CPU) and `3,043.27 ms` wall / `3,043.23 ms` CPU on `files-2000000` (`20.69%` of the `450767291` ingest CPU, `18.31%` of wall time).
2. **`fxhash64` + length + exact byte verification beats both `sha2-single` and AVX-512 `rotary-batch` across every workload tested:**
   - `files-50000` (natural dups): **`3.10x`** faster than `sha2-single` (`19.74 ms` vs `61.20 ms`, `7,236.0 MiB/s`), and `2.64x` faster than AVX-512 16-lane `rotary-batch` (`52.10 ms`, `1.17x` over `sha2-single`).
   - `files-2000000` (natural dups): **`2.69x`** faster than `sha2-single` in hybrid 256 MiB mem + spool mode (`1,130.77 ms` vs `3,043.27 ms`, `5,092.7 MiB/s`) and **`2.66x`** faster even when verifying every candidate via spool `pread` (`1,144.78 ms`, `5,030.4 MiB/s`), versus `1.40x` for `rotary-batch` (`2,168.24 ms`).
   - `files-50000` at `--dup-pct 25` (`16,948` duplicate verifications, `49.22 MB` / `49,216,425 B` re-read under spool mode): `fxhash-verify-mem` is still **`2.33x`** faster (`34.79 ms` vs `81.20 ms`) and `fxhash-verify-spool` is still **`2.02x`** faster (`40.20 ms` vs `81.20 ms`).
   - End-to-end paired `ingest_memory` confirms the win directly on the production path: Phase 2 pack time (`after_dfs -> after_pack`) drops from `150.4 / 146.6 ms` to `108.3 / 110.7 ms` on `files-50000` (`-28.0%` / `-24.5%`) and from `12,640.5 / 9,304.3 ms` to `6,750.2 / 8,636.4 ms` on `files-2000000` (with WSL2 spool I/O variance contributing to the spread between pairs), while Phase 2 peak `VmHWM` drops `-21.4 MiB` (`1,099.65–1,099.83 MiB` -> `1,078.24–1,078.64 MiB`) because `(u64, u32)` keys replace `[u8; 32]` digests. Total `image_id` is bit-for-bit identical across all 4 paired runs on both corpora.
3. **Why `fxhash64` + exact byte verify + bounded bucket chain (`SMALL_DEDUPE_MAX_BUCKET_CHAIN = 4`) is chosen over `rotary-batch` and over unverified hashes:**
   - **Zero new runtime dependencies and simpler code:** no SIMD batching queues, no `unsafe`, no architecture-specific tuning, and `rotary-sha256` stays a `[dev-dependencies]` comparator for `ingest_dedup` only.
   - **Zero silent corruption on collision:** every hash hit is verified byte-for-byte against the canonical copy (from the in-memory `Vec<u8>` when retained, or via `pread` from the spool file / packed-blob cache / store) before aliasing extents.
   - **Deterministic `image_id` and bounded adversarial collision cost:** `fxhash64` uses a fixed seed (`0`) so dedup decisions are reproducible across runs. Because a fixed-seed non-cryptographic hash can be targeted by crafted colliding inputs, each `(hash64, len)` bucket is capped at `SMALL_DEDUPE_MAX_BUCKET_CHAIN = 4` distinct verified entries; a 5th distinct colliding payload is packed as a fresh unique file without growing the chain. Worst-case comparison work per file is strictly bounded at `<= 4 * len` bytes (`O(total input bytes)` overall), eliminating quadratic hash-flooding DoS while never failing or mis-aliasing a file.

_Raw output dump omitted (657 lines); see summary tables above or re-run the benchmark command to reproduce._

