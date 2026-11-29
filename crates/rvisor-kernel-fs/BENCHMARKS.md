# Benchmarks (`rvisor-kernel-fs`)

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

Sorted `Vec`. Up to 16 locks on a file it is 3x to 8x faster than the segment map on lock/unlock (`others`: `13–62 ns` vs `90–219 ns`; `own`: `22–103 ns` vs `134–372 ns`) and 1.6x to 2x faster on probes, in every run; the spread between runs is far smaller than the gap. The two meet near 64 locks, and the segment map wins from 256 (2.5x to 4x at 1,024). Files with more than a handful of simultaneous locks are rare (SQLite holds at most a few byte ranges per file), and the `Vec` is the simpler code. Reopen if a workload keeps more than about 64 locks on one file.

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
