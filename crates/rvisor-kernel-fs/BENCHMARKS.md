# Benchmarks (`rvisor-kernel-fs`)

## File lock set after insert-without-sort and the record cap (commit `bdd56ba`)

`RangeLocks::set` now inserts the new range (and a split-off tail) at its `partition_point` instead of re-sorting the file's locks on every call, and the bench gains a row at `MAX_LOCK_RECORDS` (16,384) locks on one file, the most a sandbox can hold. Past 1,024 locks a trial makes `OPS * 1024 / n` calls instead of `OPS`; every row up to 1,024 is measured as before.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench file_locks` (run three times back to back)
- **Commit:** `bdd56ba48223ffe65dfce0bf0d80042a12e79f9e`
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`; heavily shared while it ran (load average 73 to 85 on 32 threads), so every cell is slower than in the record below, for both representations
- **Exit status:** `0` for all three runs
- **Not measured:** arm64; contention between threads.

### What it shows

- The choice of the sorted `Vec` stands: up to 16 locks it is ahead of the segment map on lock/unlock in every run, but by 1.3x to 8.6x here rather than 3x to 8x, and the run-to-run spread on this load is up to 3.6x (`others`, 16 locks: `76.3` to `275.6 ns`), wider than the gap in that one cell. These runs confirm the ordering, not the ratios.
- Without the sort the `Vec` keeps up longer: at 256 locks it is level with the segment map or ahead within each run (`others` `439–659` vs `403–776 ns`, `own` `769–905` vs `1060–1243 ns`), where the earlier record had it 1.5x to 2.5x behind (a ratio from another day and another load, so indicative only).
- At the cap (16,384 locks on one file) one lock plus unlock costs `33–55 µs` with the `Vec` (`others` `33.1–45.5 µs`, `own` `36.1–54.6 µs`), so a single call holds the sandbox-wide lock mutex for a few tens of microseconds at worst; a probe costs `5.3–9.1 µs`. The segment map stays at `1.7–2.5 µs`. Only a guest that deliberately piles every one of its records on one file gets there.

### Raw output

```text
=== run 1
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops (x 1024/n past 1024), median ns/op
workload      n        vec   segments
others        1       50.5      235.3
others        4       57.4      467.1
others       16      275.6      346.8
others       64      255.0      460.7
others      256      626.8      634.2
others     1024     1978.8     1440.3
others    16384    45454.3     1942.4
own           1       40.3      294.2
own           4       61.1      359.8
own          16      122.4      357.7
own          64      217.7      524.4
own         256      905.1     1242.8
own        1024     3338.7     1663.1
own       16384    54604.0     2519.8
getlk         1        9.7       21.0
getlk         4       14.5       30.1
getlk        16       19.3       39.8
getlk        64       48.5       48.0
getlk       256      142.5       69.3
getlk      1024      477.0      108.6
getlk     16384     6830.7      216.8
=== run 2
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops (x 1024/n past 1024), median ns/op
workload      n        vec   segments
others        1       36.2      204.1
others        4       51.9      238.8
others       16       86.4      324.3
others       64      218.0      411.0
others      256      659.2      776.0
others     1024     2127.8     1471.0
others    16384    42812.1     1724.2
own           1       39.9      343.8
own           4       57.6      355.5
own          16       99.6      438.2
own          64      287.1      735.3
own         256      904.8     1160.7
own        1024     2012.9     1190.0
own       16384    36056.8     1881.2
getlk         1        8.6       19.0
getlk         4       13.3       29.0
getlk        16       20.5       39.8
getlk        64       40.0       42.1
getlk       256      125.5       54.9
getlk      1024      348.4       84.2
getlk     16384     5306.1      152.3
=== run 3
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops (x 1024/n past 1024), median ns/op
workload      n        vec   segments
others        1       24.7      154.0
others        4       47.2      179.6
others       16       76.3      293.8
others       64      175.7      311.5
others      256      439.5      402.9
others     1024     1798.9     1176.9
others    16384    33115.5     1704.0
own           1       36.3      272.9
own           4       58.7      303.5
own          16      102.0      395.5
own          64      304.4      604.2
own         256      769.4     1059.9
own        1024     3189.8     1620.5
own       16384    46325.8     2078.7
getlk         1        9.1       19.0
getlk         4       12.6       28.0
getlk        16       26.9       39.0
getlk        64       41.4       45.6
getlk       256      131.9       62.4
getlk      1024      421.5       92.7
getlk     16384     9058.4      156.5
```

## File lock set: sorted `Vec` vs segment `BTreeMap` (commit `0f3f591`)

How one file's byte-range locks (`fcntl` POSIX and OFD locks) are stored:

- **vec** (chosen, `lock::RangeLocks`): one entry per owner range, sorted by start; a request scans the entries that start before its end. This is how Linux keeps them (a per-inode list).
- **segments** (gVisor `fsimpl/lock` style, in the bench file only): a `BTreeMap` of disjoint segments, each carrying its holders, split and re-merged on every change. The bench checks that both answer every conflict probe alike over 20,000 random operations before it times anything.

Workloads, each with `n` locks already on the file (single thread, one call = lock + unlock, or one probe):

- `others`: `n` other owners hold one read byte each; a new owner write-locks and unlocks a free byte between them.
- `own`: one owner holds `n` write bytes; it locks and unlocks the gap between two, so each call merges three ranges and splits them back.
- `getlk`: conflict probe of a random byte on the `others` set.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench file_locks` (run three times back to back)
- **Commit:** `0f3f591afc51796ccae0ca81fea9a89fe2f3d962`
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`; shared with other build jobs while it ran
- **Exit status:** `0` for all three runs
- **Not measured:** arm64; contention between threads (the lock set sits behind one sandbox-wide mutex, which this bench does not exercise).

### Decision

Sorted `Vec`. Up to 16 locks on a file it is 3x to 8x faster than the segment map on lock/unlock (`others`: `13–62 ns` vs `90–219 ns`; `own`: `22–103 ns` vs `134–372 ns`) and 1.6x to 2x faster on probes, in every run. The run-to-run spread is up to 1.7x (`others`, 1 lock: `13.6` vs `23.0 ns`): smaller than the gap, not far smaller. The segment comparator allocates two or three `Vec`s per `set` (`starts`, `keys`, a `readers` vector), so the ratio overstates what a tuned segment set would show. The two meet near 64 locks, and the segment map wins from 256 (2.5x to 4x at 1,024). Files with more than a handful of simultaneous locks are rare (SQLite holds at most a few byte ranges per file), and the `Vec` is the simpler code. Reopen if a workload keeps more than about 64 locks on one file.

### Raw output

```text
=== run 1
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops, median ns/op
workload      n        vec   segments
others        1       13.6       92.7
others        4       26.9      121.6
others       16       46.8      157.1
others       64      216.5      181.3
others      256      793.6      322.8
others     1024     3257.5     1041.3
own           1       31.3      256.9
own           4       49.4      301.1
own          16      103.1      372.4
own          64      333.0      445.6
own         256     1259.1      739.8
own        1024     4122.8     1087.9
getlk         1        7.4       11.9
getlk         4       10.7       19.2
getlk        16       13.3       26.1
getlk        64       22.1       31.2
getlk       256       64.5       44.9
getlk      1024      210.4       69.3
=== run 2
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops, median ns/op
workload      n        vec   segments
others        1       23.0      155.1
others        4       42.8      219.0
others       16       62.1      214.7
others       64      225.3      185.1
others      256      798.3      319.4
others     1024     2787.2      809.5
own           1       21.8      135.7
own           4       33.0      155.3
own          16       57.3      199.4
own          64      302.8      299.2
own         256     1055.8      728.1
own        1024     3849.7     1056.1
getlk         1        7.2       12.2
getlk         4       10.5       19.2
getlk        16       13.0       26.1
getlk        64       21.8       30.8
getlk       256       63.7       43.2
getlk      1024      210.0       67.6
=== run 3
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops, median ns/op
workload      n        vec   segments
others        1       13.4       90.4
others        4       33.6      118.9
others       16       47.4      157.9
others       64      215.6      189.4
others      256      785.4      321.0
others     1024     2777.9      817.7
own           1       22.2      133.9
own           4       32.4      150.8
own          16       58.6      198.6
own          64      301.6      501.3
own         256     1083.5      725.5
own        1024     3822.5     1043.4
getlk         1        7.3       11.6
getlk         4       10.4       18.4
getlk        16       12.7       25.5
getlk        64       22.0       31.2
getlk       256       62.4       43.7
getlk      1024      205.7       66.3
```
