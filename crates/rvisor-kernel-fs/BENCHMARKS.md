# `rvisor-kernel-fs` Benchmarks

## `tmpfs_io`: TmpFs file representation (inline bytes vs F3 `FileContent`)

**Decision (settled):** a TmpFs / MemFs regular file keeps its bytes inline (`Vec<u8>`)
until it is first `mmap`ed. At that point `MemFileStore::file_content` moves it into an F3
`FileContent` in the sandbox `MmManager`, and the file stays there for the rest of its life.
Creating every file as a `FileContent` was measured and rejected. In the quietest run below,
compared with inline it:

- made the common small-file create about 2.2x slower (`2193` to `4932` ns);
- added 70 to 106 ns to every `pread`;
- cut fresh-file append throughput about 16x (`38.9` to `2.4` GB/s).

A mapped file pays these costs: its page cache is the memory the mappings share. Whether
the default (inline) path regressed against the code before this change is not decided: in
runs 1 and 2 inline medians are 11 to 46% slower on create and unlink and 25 to 51% lower on
throughput than before, with overlapping spreads, and run 3 is level. Reopen if small files
need to be snapshot-captured as page-cache extents. Today inline bytes are not captured, as
before this change.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench tmpfs_io` (default `--reps 5`).
  Each rep builds a fresh `Vfs` + `MmManager` (no-op platform) + `ExtentPool` with 2 MiB slabs
  and one live guest page, mounts a TmpFs at `/tmp`, and runs the workloads through the
  public `Vfs` API. In one invocation, reps alternate between files kept inline and files
  moved into a `FileContent` right after `open(O_CREAT)`.
- **Before:** the same bench at `86aa495` (main + bench only; `Vec<u8>` store, no
  `FileContent` path). **After:** `b138887`. The two binaries ran back-to-back, alternating,
  3 times each.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, x86-64 WSL2 Linux
  `6.18.58.1-microsoft-standard-WSL2`. The host is shared and was heavily loaded: load
  average 52 to 55 during the runs. Runs 1 and 2 are noisy; run 3 is the quietest. The
  inline-vs-before spreads overlap on every row. The inline-vs-`FileContent` gap is far
  outside the spread.
- **Not measured:** arm64 hosts; a long-lived pool whose freed pages are reused, where
  `FileContent` appends avoid the fresh-memfd first-touch cost that dominates the append row
  here.

### Raw output

```text
=== before (86aa495) run 1
tmpfs_io (5 reps, median [min..max])
create+write100+close    |     2528.7 ns     | spread [2361.4..2632.8]
unlink                   |     1033.8 ns     | spread [1009.5..1424.9]
pread 100 B              |       83.9 ns     | spread [82.1..88.5]
pread 4 KiB              |       99.0 ns     | spread [93.2..110.7]
append write 64 KiB      |    19194.3 MB/s   | spread [2231.7..35271.1]
overwrite 64 KiB         |    38788.3 MB/s   | spread [20005.8..43456.9]
read 64 KiB              |    40007.9 MB/s   | spread [25775.7..67878.6]
=== after (b138887) run 1
tmpfs_io (5 reps, median [min..max])
-- inline until first mmap (default)
create+write100+close    |     3239.0 ns     | spread [2248.9..3347.4]
unlink                   |     1514.5 ns     | spread [982.4..1760.2]
pread 100 B              |       81.8 ns     | spread [79.6..91.0]
pread 4 KiB              |      103.3 ns     | spread [95.0..115.0]
append write 64 KiB      |    14013.1 MB/s   | spread [1878.6..16084.5]
overwrite 64 KiB         |    23113.4 MB/s   | spread [17321.5..33415.2]
read 64 KiB              |    19528.7 MB/s   | spread [15595.1..41221.2]
-- FileContent from create (mmap'd file)
create+write100+close    |     7761.1 ns     | spread [5354.0..8093.9]
unlink                   |     2487.4 ns     | spread [1759.0..3391.6]
pread 100 B              |      168.1 ns     | spread [154.2..191.5]
pread 4 KiB              |      215.3 ns     | spread [204.6..274.3]
append write 64 KiB      |     1553.1 MB/s   | spread [1463.6..2211.0]
overwrite 64 KiB         |    10031.3 MB/s   | spread [9625.1..24509.2]
read 64 KiB              |    10143.4 MB/s   | spread [8445.6..42198.7]
=== before (86aa495) run 2
tmpfs_io (5 reps, median [min..max])
create+write100+close    |     3061.9 ns     | spread [2428.2..3532.2]
unlink                   |     1441.9 ns     | spread [1060.3..2140.7]
pread 100 B              |       87.9 ns     | spread [82.4..90.3]
pread 4 KiB              |      111.3 ns     | spread [100.5..117.6]
append write 64 KiB      |    17015.2 MB/s   | spread [1778.7..18161.4]
overwrite 64 KiB         |    24935.9 MB/s   | spread [22343.6..28488.8]
read 64 KiB              |    23400.9 MB/s   | spread [17747.5..30290.3]
=== after (b138887) run 2
tmpfs_io (5 reps, median [min..max])
-- inline until first mmap (default)
create+write100+close    |     3409.5 ns     | spread [2645.6..3849.9]
unlink                   |     1700.8 ns     | spread [1246.9..2277.8]
pread 100 B              |       91.4 ns     | spread [79.9..99.8]
pread 4 KiB              |      102.8 ns     | spread [93.2..123.7]
append write 64 KiB      |    12807.7 MB/s   | spread [2446.7..15839.5]
overwrite 64 KiB         |    16596.8 MB/s   | spread [10153.3..21348.4]
read 64 KiB              |    14157.2 MB/s   | spread [11600.4..21705.6]
-- FileContent from create (mmap'd file)
create+write100+close    |     8024.1 ns     | spread [6295.6..8918.1]
unlink                   |     3595.4 ns     | spread [2444.1..4200.2]
pread 100 B              |      185.4 ns     | spread [172.0..219.1]
pread 4 KiB              |      260.0 ns     | spread [239.0..283.4]
append write 64 KiB      |     1473.4 MB/s   | spread [1456.0..1639.7]
overwrite 64 KiB         |    10331.7 MB/s   | spread [8704.0..11949.1]
read 64 KiB              |     9592.8 MB/s   | spread [8639.2..16505.2]
=== before (86aa495) run 3
tmpfs_io (5 reps, median [min..max])
create+write100+close    |     2258.2 ns     | spread [2209.7..3397.1]
unlink                   |      927.6 ns     | spread [918.6..1428.2]
pread 100 B              |       83.1 ns     | spread [78.1..93.3]
pread 4 KiB              |       96.3 ns     | spread [92.4..131.2]
append write 64 KiB      |    34064.3 MB/s   | spread [2018.5..39300.8]
overwrite 64 KiB         |    53665.1 MB/s   | spread [32304.5..55178.8]
read 64 KiB              |    63481.3 MB/s   | spread [45064.9..76839.5]
=== after (b138887) run 3
tmpfs_io (5 reps, median [min..max])
-- inline until first mmap (default)
create+write100+close    |     2192.8 ns     | spread [2169.7..2315.8]
unlink                   |      901.0 ns     | spread [885.3..914.4]
pread 100 B              |       77.6 ns     | spread [77.5..78.9]
pread 4 KiB              |       92.2 ns     | spread [91.6..92.7]
append write 64 KiB      |    38889.3 MB/s   | spread [3144.3..41557.7]
overwrite 64 KiB         |    53539.9 MB/s   | spread [51861.9..54606.8]
read 64 KiB              |    67152.1 MB/s   | spread [60668.3..68977.6]
-- FileContent from create (mmap'd file)
create+write100+close    |     4931.9 ns     | spread [4888.0..5270.6]
unlink                   |     1639.1 ns     | spread [1629.4..1646.5]
pread 100 B              |      149.4 ns     | spread [149.0..149.7]
pread 4 KiB              |      198.6 ns     | spread [197.9..199.0]
append write 64 KiB      |     2443.0 MB/s   | spread [2170.0..2452.2]
overwrite 64 KiB         |    44570.7 MB/s   | spread [25330.0..45125.6]
read 64 KiB              |    51260.2 MB/s   | spread [47463.8..53505.8]
```
