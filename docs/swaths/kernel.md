# Kernel Swath Status and Architecture

Owns:
- Kernel crates: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`
- Warden crates: `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`

---

## Current Status (`main` @ `6c05078`)

### Gate G1 Status

| Target | Status | Backend(s) Verified | Commands & Evidence |
|---|---|---|---|
| **Linux `arm64`** | **PASSED on `main`** (Issue `#210`, `#172`) | `SeccompTrapPlatform` (default) and `PtracePlatform` over `LinuxHost` (`RVISOR_PLATFORM=systrap\|ptrace`) | CI `Linux (arm64)` on PR `#269` (`ubuntu-24.04-arm`, run `46286348131` at `836c897`, job `141419751268`): `cargo test --workspace` (`rvisor-kernel-sys` live arm64 tests on both backends, `rvisor-warden` `acceptance_r8` 5/5 and `live_snapshot_restore_arm64`) and `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` (2/2 end-to-end through `scheduler` + `api` + `worker` + live `rvisor-warden` on the default `SeccompTrapPlatform`). |
| **Linux `x86_64`** | **Warden + Snapshot/Restore merged (`#187`); Gate G1 R8+I1 in review (`#217`)** | `PtracePlatform`, `KvmPlatform`, `SeccompTrapPlatform` | Live x86-64 `rvisor-kernel-sys` tests (`#167`), live x86-64 `rvisor-warden` + STW snapshot/restore (`#187`, `live_snapshot_restore.rs`), and 180/180 multi-platform Gate G1 runs (`#172`). PR `#217` wires `acceptance_r8`, `acceptance_i1`, multi-platform `linux_x86_64_ptrace`, and `SeccompTrapPlatform` default on Linux `x86_64`. |

### Package & Crate Status

| Package | Crate | Status | Notes |
|---|---|---|---|
| Control | `rvisor-warden-control` | **Merged (#25, #44, #117)** | Listening Unix socket server (`WardenControlMessage`, wire version handshake, spec-only `StartColdBoot`), bounded framing, atomic `ExitJournal`, monotonic `LeaseFence` + `RenewLease`. |
| R1 + Spike 1 | `rvisor-kernel-table` | **Merged (#61)** | Columnar `Table<K>`, 64-bit generation-parity `Handle<K>`, `Plain`/`define_plain!`, 4 column kinds, 3 guard forms, `RowLock`/`GlobalLock`/`ShardedLock` with downgrade + `LockLevel` order checker, epoch `QuiescenceDomain`, `SparseRadixArray`, `AtomicCellMap`, `ChainedHashTable`, `DeferredPool`/`DeferredList`, Spike 1 benchmarks (`BENCHMARKS.md`). |
| S2 Table Persist | `rvisor-kernel-table` | **Merged (#127)** | `RVTB0001` table persistence, `MAP_PRIVATE` base mapping, `PAGEMAP_SCAN` (`vec_len <= 512`) + `/proc/self/pagemap` fallback + `UFFD_FEATURE_WP_ASYNC` incremental dirty tracking, lock columns omitted. |
| R2 Extents | `rvisor-kernel-frames` | **Merged (#35, #187)** | `ExtentPool` over `Host` (`with_min_slab_pages(512)` 2 MiB slabs added in `#187` to prevent `EMFILE` & KVM memslot exhaustion), `RangeRefCounts` (`RangeMapVec`, `BENCHMARKS.md`), lock-free `SeqCst` software dirty bitmaps (`DirtyPageSet`, `mark_slice_dirty`), non-faulting guest primitives. |
| R4 + R6 (task) | `rvisor-kernel-task` | **Merged (#78)** | Task/thread-group tables, ownership word, restart record, Host clocks + absolute-deadline sleep, intrusive wait table (`Interruptible`/`Short`), signal queues/masks/shareable `SignalHandlers` (`BENCHMARKS.md`). |
| F7 + F10 + S3 + S5 | `rvisor-kernel-task` | **Merged (#112, #164, #187)** | Multi-thread groups, futex wake/wait, process tree/reaping, two-phase `StopTheWorldCoordinator` (Issue `#150` closed in `#164`: 0/640 4-core + 0/400 1-core oversubscribed failures), `ClockRebase`, lock-free O(1) `advance_sandbox_epoch_past` & `sync_sandbox_epoch` (`#187`). |
| R5 + F3 MM | `rvisor-kernel-mm` | **Merged (#76, #118, #187)** | Address spaces, `SortedVec` `VmaIndex` (`BENCHMARKS.md`), Rule H2 fixed layout + immutable trampoline page, imprecise `Access::UNKNOWN` CoW faults, `brk` (`brk_start` in `#187`)/`mmap`/`munmap`/`mprotect`, F3 `FileContent` + `SortedPrunedVec` `ReverseMap` (`BENCHMARKS.md`) + `SIGBUS`, `mark_slice_dirty` across writable paths (`#187`). |
| F1 + F6 + F8 + F11 + W1 | `rvisor-kernel-fs` | **Merged (#115, #128, #148)** | Per-FS columnar VFS core, lock-free path walk + seqlock validation, mount table, open file descriptions, `FdTable` (`SparseRadixArray`), `AttrFileStore` (`show`/`store`/`notify`), pipes (`F11`), PTY (`F6`), `poll`/`epoll`/`eventfd` (`F8`), `TmpFs` + `DevFs` (`W1`), network seams (`#13`). |
| F2 + W2 + W5 | `rvisor-kernel-fs` | **In review (PR `#215`)** | `ExtentFs` (F2 — `ExtentImageSource` trait, extent-level + metadata-only copy-up, whiteouts, F3 `FileContent` `mmap`/`SIGBUS`, eviction), `ProcFs` + `SysFs` (W2), `CgroupFs` (W5, wire-compatible with `rvisor-guest`). CI green on arm64 & x86-64; fixing independent audit findings before merge. |
| Sys codegen + G1 (`arm64` + `x86_64`) | `rvisor-kernel-sys` | **Merged (#49, #104, #167)** | Multi-arch build-time dispatch (`SYSCALL_TABLE_ARM64` + `SYSCALL_TABLE_X86_64`), static ELF64 loader, signal delivery + Rule H2 `rt_sigreturn` + syscall restart, G1 + 10 `g1-adjacent` syscalls, live arm64 & x86-64 `PtracePlatform` tests. |
| Socket & FD syscalls | `rvisor-kernel-sys` | **In review (PR `#183`)** | Network lead's `RunLoopServices` + 16 socket syscalls + core FD/`epoll`/`poll`/`openat`/`ioctl`/`fcntl`/`read`/`close`/VFS-`write` + live musl TCP guest. Review fixes pushed; awaiting kernel-lead re-review before merge. |
| S8 GuestFs | `rvisor-warden-guestfs` | **Merged (#143)** | `/run/rvisor` virtual filesystem over F1 `AttrFileStore` (`job_id`, `tier`, `deadline`, `events`, `notify`, `ready`). |
| R8 + Live M3 Warden | `rvisor-warden` | **Merged (#163, #187)** | `--control-socket`/`--blob-dir`/`--exit-journal` + `--run <elf>` CLI, native `aarch64` & `x86_64` execution (`PlatformBackend::{Auto, Ptrace, Kvm, SeccompTrap}`), 2 MiB `ExtentPool` slabs, live STW `Full`/`Delta` snapshot & lazy/`BlobProfile`/`Clone` restore over `PagerClientBlobStore` + `FamilyArenaStore`, 3-column `runsc` scoreboard (`BENCHMARKS.md`). |
| S1 + S4 + S5 + S9 Snapshot | `rvisor-warden-snapshot` | **Merged (#187)** | Full/Delta STW snapshot engine, persistent CoW `ExtentTree` (Issue `#100` parent-independent GC: `parent_manifest` outside `IndexEnvelope::refs`), distinct `RVWT`/`RVWP` magics, `BlobProfile` + contiguous `WarmPageCache` batching, `RestoreMode::{Resume, Clone}`, `SchemaRegistry`, `PassScheduler` (`BENCHMARKS.md`). Post-merge hardening PR (`kernel-snapshot-hardening`) in progress. |

---

## What Other Swaths Can Rely On Now (Merged on `main`)

- **`rvisor-warden-control` (`#25`, `#44`, `#117`):** `WardenControlServer`, `ControlHandle`, `ControlCommand`, wire version handshake, `WardenStartColdBoot`, `ExitJournal`, `LeaseFence`, `RenewLease`.
- **`rvisor-kernel-table` (`#61`, `#127`):** Full R1 columnar table primitives + S2 `RVTB0001` dump/restore and `PAGEMAP_SCAN` (`vec_len <= 512`) + async UFFD-WP dirty tracking.
- **`rvisor-kernel-frames` (`#35`, `#187`):** `ExtentPool` (with `with_min_slab_pages(512)` 2 MiB slabs and `mark_slice_dirty`), `RangeRefCounts`, `DirtyPageSet`, non-faulting guest memory primitives.
- **`rvisor-kernel-task` (`#78`, `#112`, `#164`, `#187`):** Process/thread tables, futex, signals, two-phase `StopTheWorldCoordinator`, `ClockRebase`, lock-free O(1) `advance_sandbox_epoch_past` / `sync_sandbox_epoch`.
- **`rvisor-kernel-mm` (`#76`, `#118`, `#187`):** `MmManager`, Rule H2 layout + immutable trampoline, `FileContent` + `ReverseMap` (`SIGBUS`), `write_protect_address_space`, `brk_start`.
- **`rvisor-kernel-fs` (`#115`, `#148`):** `Vfs`, `Filesystem`, `FsBacking`, `MountTable`, `FdTable`, `AttrFileStore`, `Pipe`, `Pty`, `EpollRegistry`, `poll_fds`, `select_fds`, `EventFd`, `TmpFs`, `DevFs` (`ExtentFs`, `ProcFs`, `SysFs`, `CgroupFs` landing in `#215`).
- **`rvisor-kernel-sys` (`#49`, `#104`, `#167`):** Dual-arch syscall dispatch codegen, static ELF64 loader, `run_task_loop`, `TaskControl`, Gate G1 + `g1-adjacent` syscalls on both `aarch64` and `x86_64`.
- **`rvisor-warden-guestfs` (`#143`):** `/run/rvisor` guest interface crate.
- **`rvisor-warden-snapshot` & `rvisor-warden` (`#163`, `#187`):** Live `x86_64` & `aarch64` warden execution, live STW `Full`/`Delta` snapshots, and lazy/`BlobProfile`/`Clone` restore over `LocalDirStore`, `FamilyArenaStore`, and `PagerClientBlobStore`.

---

## Active Work & Next Priorities

1. **Merge PR `#215` (`kernel-f2-w2-w5-fs`):** Finish fixing independent audit findings (including `MAP_SHARED` dirtiness preservation across eviction, guest namespace mutation guards on `/proc`/`/sys`/`/sys/fs/cgroup`, lock-free/O(1) static `ProcFs` per-PID attr nodes, eviction/lookup/rename race fixes, and `nlink == 0` dirty base-file reclamation), re-audit to `VERDICT: PASS`, and merge.
2. **Review & Merge PR `#217` (`platform-x86-gate-g1-warden`):** Once `platform-x86` merges `origin/main` (`#187`) cleanly, wires `PlatformBackend::Auto` to `SeccompTrapPlatform` on Linux `x86_64` (verified with `live_snapshot_restore`, `acceptance_r8`, `acceptance_i1`, `linux_x86_64_ptrace`), and CI is green with `devex` sign-off, merge and post the final x86-64 Gate G1 matrix on `#172` and `rvisor-warden --platform=auto|systrap|kvm|ptrace` CLI flag follow-up.
3. **Re-review & Merge PR `#183` (`net-sys-socket-syscalls`):** Re-audit network lead's review fixes for `wait_for_fd_readiness` and blocking `connect(2)` STW restart and merge once green to unblock `#191` and M2 `rvisor-kernel-sys`.
4. **Land Post-Merge Snapshot Hardening (`kernel-snapshot-hardening`):** Fix remaining non-blocking PR `#170`/`#187` audit items (`fork_in_memory` `MAP_SHARED` isolation, non-destructive STW rollback on abort, exact lazy invalidation on `munmap`/`MADV_DONTNEED`, `ExtentTree` depth/cycle bounds & `normalize_updates`, lazy `restore_snapshot` without eager `collect_all()`, page-aligned `blob_cap`, checked `read_blob_slices`, O(resident) STW sparse scans, `FS_ONLY` rejection, plus `TaskTables::sigaltstack` boundary/flag fix).
5. **M2 `rvisor-kernel-sys` & `rvisor-warden` Integration (`kernel-m2-sys-vfs-proc`):** Build on `#183` + `#215` to add remaining M2 syscalls (`pipe2`, `dup`/`dup2`/`dup3`, `lseek`, `pread64`/`pwrite64`, `readv`, `fstat`/`newfstatat`/`statx`, `getdents64`, `getcwd`, `chdir`/`fchdir`, `mkdirat`, `unlinkat`, `renameat2`, `symlinkat`, `readlinkat`, `fchmodat`, `ftruncate`, `umask`, `faccessat`, `eventfd2`, `futex`, `set_tid_address`, `set_robust_list`, `get_robust_list`, `tkill`/`tgkill`, `sched_yield`, `getrandom`, `uname`, `prlimit64`, `clone`, `wait4`, `kill`, `execve` + dynamic `PT_INTERP` ELF64 loader), mount `ExtentFs` (`rvisor-image::ImageReader` adapter) + `ProcFs` + `SysFs` + `CgroupFs` + `DevFs` + `TmpFs` + `/run/rvisor` in `rvisor-warden`, and drive gVisor conformance tiers (`#6`).
6. **MM Demand-Fault Optimization (`#200`):** Benchmark eager sparse anonymous `mmap` installation for non-KVM platforms (which `platform-x86` measured at 4.4× faster on `SeccompTrapPlatform` and 55× faster on `PtracePlatform` while keeping untouched pages uncommitted in sparse `memfd`).

---

## Benchmark Decisions & Empirical Findings

All decisions below rest on committed, reproducible benchmarks (`BENCHMARKS.md` beside each crate). Machine for all x86-64 runs below unless noted: AMD Ryzen 9 9950X3D (16C/32T, `x86_64`, 64-byte cache lines, 4 KiB pages, 78 GiB RAM), Ubuntu 24.04 under WSL 3.0.5 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested `/dev/kvm`), `rustc 1.100.0`, optimised (`bench` / `--release`).

1. **R2 Range Refcounts (`crates/rvisor-kernel-frames/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-kernel-frames --bench range_refcount` (`Linux 6.6.87.2`): selected `RangeMapVec` (`32 B` for unfragmented 16 MiB vs `17,184 B` `SparseChunked`; `4.5 ns` fork vs `747.2 ns`; `58.6 ns` 16 MiB -> 1p vs `2,988.7 ns`; `0.20 ns` residency check).
2. **Platform Dispatch (`crates/rvisor-warden/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-warden --bench platform_dispatch` (commit `bcaa39b`): object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` adds `+0.797 ns/call` (`median=1.594 ns`) over monomorphized generics (`0.797 ns`).
3. **Spike 1 Table Scaling & Linux Dirty Tracking (`crates/rvisor-kernel-table/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-kernel-table --bench spike1` (commit `e80c7cd`, Linux `6.18.58.1`; pre-upgrade `6.6.87.2` preserved at `9a9873d`):
     - Columnar tables beat `Arc<RwLock>` at 32T: path walk **97.9×** (`DirMap`) / **76.7×** (`FsHash`) on distinct leaves, **15.5×–16.1×** hot leaf; FD lookup+pin **181.9×** disjoint / **4.15×** shared `fd=0`; fork **157.6×**.
     - Selected per-FS `ChainedHashTable` (`120 B/dentry`), padded lock & hot active-pin columns (`FileDescription`, `Task`: **15.9×–23.7×** faster), dense base-image pin columns (`DentryPin`, `Inode`).
     - Linux 6.18.58 unprivileged `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` works on both file and anon `MAP_PRIVATE` with zero fault-handler threads (`3.2–39.6 µs` atomic scan+re-arm for 16 MiB). **Kernel quirk enforced in S2:** cap `PAGEMAP_SCAN` `vec_len <= 512` to avoid Linux 6.18.58 tail double-counting.
4. **R4/R6 Signal Locking (`crates/rvisor-kernel-task/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-kernel-task --bench signal_lock` (commit `4cee072`): selected Option B nested `ThreadGroupSignal (80) -> SignalHandlers (90)` (**2.34×–3.37×** faster than single lock on shared `CLONE_SIGHAND` at 4–16T) + standard-signal bitset fast path (**14.5×** 16T disjoint speedup); lock-free `has_deliverable_signal` runs in `2.22 ns` (1T) / `0.39 ns` (16T).
5. **R5 VMA & F3 Reverse-Map Indexes (`crates/rvisor-kernel-mm/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-kernel-mm --bench vma_lookup` (`55b6689`): selected derived `SortedVec` `VmaIndex` (`3.42–8.78 ns` hot lookups, **1.4×–2.0×** faster than `BTreeMap` and **~45%** smaller).
   - `cargo bench -p rvisor-kernel-mm --bench rmap_lookup` (`kernel-f3-filemm` on `9f2836b`): selected `SortedPrunedVec` (`2.32 ns` at `N=1`, `55.86 ns` at `N=1024` — **5.5×** faster than `UnsortedVec` and **~50%** smaller than `BTreePrunedMap`).
6. **M3 Snapshot Delta & Extent Tree (`crates/rvisor-warden-snapshot/BENCHMARKS.md`):**
   - `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench` (branch `kernel-m3-snapshot` on `be6333b`): false-dirt filtering reduces `16/64 MiB` delta write amplification from `1.250×–1.272×` to **`1.000×–1.018×`** (`64/64` false-dirty pages filtered); `BlobProfile` collapses a strided 1 MiB working set from `256` reads to **`1` read** (`0.671–0.757 ms`).
7. **Live 3-Column `rvisor-warden` Snapshot & Lazy Pager Restore (`crates/rvisor-warden/BENCHMARKS.md`):**
   - `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` (commit `7896fd3`, comparator `runsc release-20261123.2 --platform=systrap`):
     - `ExtentPool::with_min_slab_pages(512)` (2 MiB slabs) eliminates `EMFILE` on 4–16 MiB guests (8 FDs vs 4,096) with `live_frames_after_teardown == 0`.
     - Contiguous `WarmPageCache` batching (`0097767 -> 7896fd3`) sped up 16 MiB warm restore verify **1.63×** on `Ptrace` (`772.39 -> 472.90 ms`) and **1.15×** on `KVM` (`104.30 -> 90.34 ms`; **1.34×** faster than cold lazy `120.63 ms`, with `4,097` warm hits and `0` cold demand reads).
     - Live 16 MiB `KvmPlatform` metrics (nested AMD-V): Full STW pause **`0.97 ms`** (`11.02 ms` total), 64 KiB Delta STW pause **`0.84 ms`** (`2.27 ms` total, `4,082` clean pages reused), lazy `PagerClient` restore to `RESUMED` **`3.02 ms`**, live `Clone` to `RESUMED` **`3.19 ms`**, in-process 4 MiB cold start **`24.73 ms`** vs `35.38 ms` `runsc (systrap)` (`1.59 ms` native Linux).
8. **Not verified on this x86-64 WSL2 host:** bare-metal non-nested KVM, bare-metal Linux `arm64` cache/fence latency, 64-thread multi-socket contention, WAN S3 RTT for `BlobProfile`, and root-privileged `runsc checkpoint`/`restore` (`runsc release-20261123.2` rejects `--rootless` with `create`).
