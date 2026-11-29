# Kernel Swath Status and Architecture

Owns:
- Kernel crates: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`
- Warden crates: `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`

## Current Status

| Package | Crate | Status | Notes |
|---|---|---|---|
| Control | `rvisor-warden-control` | **Merged (#25, #44)** | Listening Unix socket server (`WardenControlMessage`, wire version handshake, spec-only `StartColdBoot`), bounded framing, atomic `ExitJournal`, monotonic `LeaseFence`. 23/23 tests passing (x86-64 + arm64 CI green). |
| R2 | `rvisor-kernel-frames` | **Merged (#35)** | `ExtentPool` over `Host`, `RangeRefCounts` (`RangeMapVec`, benchmarked in `crates/rvisor-kernel-frames/BENCHMARKS.md`), lock-free `SeqCst` software dirty bitmaps (`DirtyPageSet`), non-faulting raw-pointer/atomic guest primitives (never forms `&[u8]`/`&mut [u8]`). 17/17 tests passing (x86-64 + arm64 CI green). |
| Sys codegen | `rvisor-kernel-sys` | **Merged (#49)** | Multi-arch `build.rs` + `codegen.rs` generating and compile-checking both `SYSCALL_TABLE_ARM64` and `SYSCALL_TABLE_X86_64` on every host, plus `SyscallOutcome` and `RestartKind`. 9/9 tests passing (x86-64 + arm64 CI green). |
| R1 + Spike 1 | `rvisor-kernel-table` | **Merged (#61)** | Full columnar tables, 64-bit generation-parity `Handle<K>`, `Plain`/`define_plain!`, four column kinds, three guard forms, `RowLock`/`GlobalLock`/`ShardedLock` with downgrade + `LockLevel` order checker, epoch `QuiescenceDomain`, `AtomicCellMap`, `ChainedHashTable`, `DeferredList`, plus Spike 1 benchmarks on Linux `6.6.87` & `6.18.58` (`crates/rvisor-kernel-table/BENCHMARKS.md`). 14/14 tests passing (x86-64 + arm64 CI green). |
| R4 + R6 (task) | `rvisor-kernel-task` | **In progress (`kernel-r4-r6-task`)** | Task/thread-group tables, ownership word, restart record, Host clocks + absolute-deadline sleep, intrusive wait table, two wait kinds (`Interruptible`/`Short`), signal queues/masks/shareable `SignalHandlers`. |
| R5 | `rvisor-kernel-mm` | **In progress (`kernel-r5-mm`)** | Address spaces, VMA tables, Rule H2 layout + fixed immutable trampoline page, imprecise `Access::UNKNOWN` CoW faults, guest VA copy over R2 `ExtentPool`, `brk`/`mmap`/`munmap`/`mprotect`. |
| S2 | `rvisor-kernel-table` | **Launching (`kernel-s2-table-persist`)** | Table persistence: `MAP_PRIVATE` base mapping + dirty-page discovery (`PAGEMAP_SCAN` with `vec_len <= 512` + `/proc/self/pagemap` fallback + `UFFD_FEATURE_WP_ASYNC` multi-pass incremental tracking), chunk directory dump/restore, lock columns omitted. |
| F1 | `rvisor-kernel-fs` | **Launching (`kernel-f1-vfs`)** | M2 VFS core: per-filesystem table sets (dentries, inodes, frozen names, per-FS `ChainedHashTable`), lock-free walk + seqlock validation, per-FS rename lock, evictor, mounts, open file descriptions, FD table (`SparseRadixArray`), attribute-file framework (`show`/`store`/`notify`), network swath seams (`#13`). |
| R6 (sys) + R7a–d | `rvisor-kernel-sys` | Wave 3 (right after R4+R5) | Run loop, static ELF64 loader (using merged `rvisor-kernel-arch` A1 `#39`), signal delivery/`rt_sigreturn`/restart, G1 syscalls (`arm64` + `x86_64`). |
| R8 | `rvisor-warden` | Wave 3 (after R3–R7d) | Per-sandbox binary (`--control-socket`/`--blob-dir`/`--exit-journal` via merged `rvisor-blob` `#32` + `rvisor-warden-control` `#25`/`#44`, plus `--run <elf>` for conformance `#6`). |
| M2 remaining | `-fs`, `-mm`, `-sys`, `-warden-control` | After G1 + F1 | F2 extent FS (over merged `rvisor-image` `#56`), F3 file content + reverse map, F5 dynamic ELF, F6 PTY, F7 threads/futex, F8 poll/epoll/eventfd, F9 exec/PTY attach, F10 fork/exec/wait4, F11 pipes, W1–W3/W5. |
| M3 remaining | `-table`, `-warden-snapshot`, `-warden-guestfs` | After M2 | S1 manifest/schema upgrades, S3 stop-the-world, S4 memory snapshot, S5a/S5b/S6 restore/clone, S8 `/run/rvisor` guestfs, S9 passes. |

## What Other Swaths Can Rely On Now (Merged on `main`)

- **`rvisor-warden-control` (#25, #44)**: `WardenControlServer`, `ControlHandle`, `ControlCommand`, wire version negotiation (`Hello`/`HelloAck`), spec-only `WardenStartColdBoot`, `ExitJournal`, `LeaseFence`, bounded `read_frame`/`write_frame`.
- **`rvisor-kernel-frames` (#35)**: `ExtentPool`, `ExtentId`, `ExtentSlice`, `RangeRefCounts`, `DirtyPage`, `DirtyPageSet`, `PoolStats`, `FrameError`, `GuestAccessError` (`WouldFault`, `Misaligned`). Ready for `rvisor-kernel-mm` and `rvisor-kernel-net` socket buffer pools (`#13`).
- **`rvisor-kernel-table` (#61)**: Full R1 API (`Table<K>`, `Handle<K>`, `Plain`/`define_plain!`, `AtomicColumn`, `GuardedColumn`, `ContainerGuardedColumn`, `OwnerColumn`, `DualGuardedColumn`, `OwnershipColumn`/`PrivateColumn`, `FrozenColumn`, `LockColumn`, `GlobalLock`, `ShardedLock`, `QuiescenceDomain`/`RegisteredThread`/`OnlinePin`, `SparseRadixArray`, `ListHead`/`ListLinks`, `AtomicCellMap`, `ChainedHashTable`, `DeferredPool`/`DeferredList`).
- **`rvisor-kernel-sys` (#49)**: Multi-arch build-time syscall dispatch codegen (`SYSCALL_TABLE_ARM64`, `SYSCALL_TABLE_X86_64`, `SYSCALL_TABLE`, `REGISTERED_SYSCALLS`), `SyscallOutcome`, `RestartKind`.

## Cross-Swath Contracts & Open Coordination

- **Platform (`#2`, `#20`, `#22`, PR `#46`):**
  - `rvisor-kernel-arch` A1 (`#39`) is merged on `main`.
  - When PR `#46` merges (`BackingId` -> `RegionId`, object-safe `&dyn Platform`, FP-state out of `Regs`, `Host` private-vs-backing split, `test-host`), kernel will immediately adapt `rvisor-kernel-frames` / `rvisor-kernel-mm` if any follow-up is needed.
  - Guest memory must remain swappable (no `hugetlbfs`) to preserve compatibility with compressed-swap hibernation (`spot.md`).
- **Storage (`#3`, `#32`, `#56`, `#59`, `#60`):** `rvisor-blob` (B0 + P1a + P1b) and `rvisor-image` (F4) are merged on `main`; R8 and F2 will consume them directly.
- **Network (`#13`):** F1 exposes per-file-kind ops tables, `FileDescription` external vs in-flight pin hooks for `SCM_RIGHTS` GC, and reusable attribute-file framework (`show`/`store`/`notify`); R4 exposes deferred wait-queue wakes and clone `sandbox_epoch` tracking.
- **Devex (`#6`, `#28`, `#34`):** Gate fixtures emit deterministic `ready\n` (`#34`); `rvisor-warden` will expose `--run <elf-path> [-- <args...>]` alongside the G1 control-socket CLI.

## Benchmark Decisions & Empirical Findings

All benchmark decisions below come from committed, reproducible benchmarks (`BENCHMARKS.md` beside each crate):

1. **R2 Range Refcounts (`crates/rvisor-kernel-frames/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-kernel-frames --bench range_refcount` (`Linux 6.6.87.2`, Ryzen 9 9950X3D, `rustc 1.100.0`): selected `RangeMapVec` (`32 B` for unfragmented 16 MiB vs `17,184 B` `SparseChunked`; `4.5 ns` fork vs `747.2 ns`; `58.6 ns` 16 MiB -> 1p vs `2,988.7 ns`; `0.20 ns` residency check).
2. **Platform Dispatch (`crates/rvisor-warden/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-warden --bench platform_dispatch` (`Linux 6.18.58.1`, commit `bcaa39b`, Ryzen 9 9950X3D, `rustc 1.100.0`): object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` adds `+0.797 ns/call` (`median=1.594 ns`, `1.587–1.619 ns`) over monomorphized generics (`median=0.797 ns`). Adopted in PR `#46`.
3. **Spike 1 Table Scaling & Linux Dirty Tracking (`crates/rvisor-kernel-table/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-kernel-table --bench spike1` (`Linux 6.18.58.1`, commit `e80c7cd`, Ryzen 9 9950X3D 16C/32T, `rustc 1.100.0`; pre-upgrade `Linux 6.6.87.2` run preserved at `9a9873d`):
     - **Columnar tables beat `Arc<RwLock>` at 32T:** path walk **97.9x** (`DirMap`) / **76.7x** (`FsHash`) on shared dir distinct leaves, **15.5x–16.1x** hot leaf, **3.92x–4.33x** disjoint; FD lookup+pin **181.9x** disjoint / **4.15x** shared `fd=0`; fork (`N=64, M=1024`) **157.6x**.
     - **Child lookup:** Per-FS `ChainedHashTable` selected (`120 B/dentry` fixed rows, trivial snapshots).
     - **Padding:** Per-table choice — pad locks & small active pin columns (`FileDescription`, `Task`: **15.9x–23.7x** faster on neighbouring rows); keep large base-image pins (`DentryPin`, `Inode`) dense (avoids 4x–16x clone private-page bloat; `Header` and `DentryCold` dirty 0 pages).
     - **Linux 6.18.58 `PAGEMAP_SCAN` + Async `UFFD-WP`:** Unprivileged `userfaultfd(UFFD_USER_MODE_ONLY)` with `UFFD_FEATURE_WP_ASYNC` (`features=0xa000`) + `PAGEMAP_SCAN(PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC)` works on **both `MAP_PRIVATE` file and anonymous mappings** with **zero fault-handler threads**, `479.8 ns/page` in-kernel WP clear, and `3.2–39.6 us` atomic incremental scan+re-arm for 16 MiB (`0%–25%` dirty).
     - **Linux 6.18.58 kernel bug discovered:** `PAGEMAP_SCAN` with `vec_len > 512` when >512 regions match returns all matching regions in one ioctl while leaving `arg.walk_end` at the 512-entry `PAGEMAP_WALK_SIZE` boundary, causing callers looping on `walk_end < end` to double-count the tail (`1128` vs `820`). All rvisor `PAGEMAP_SCAN` callers MUST cap `vec_len <= 512`.
     - **Not verified on this host:** 64-thread bare-metal scaling (32-thread host), native arm64 fence timings, bare-metal vs WSL2 fault latency, and non-nested KVM timings.
