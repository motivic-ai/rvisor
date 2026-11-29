# Kernel Swath Status and Architecture

Owns:
- Kernel crates: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`
- Warden crates: `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`

## Current Status

| Package | Crate | Status | Notes |
|---|---|---|---|
| Control | `rvisor-warden-control` | **Merged (#25)** | Listening Unix socket server (`WardenControlMessage`), reconnectable lifecycle, bounded framing, atomic `ExitJournal`, monotonic `LeaseFence`. 23/23 tests passing (x86-64 + arm64 CI green). |
| R2 | `rvisor-kernel-frames` | **Merged (#35)** | `ExtentPool` over `Host`, `RangeRefCounts` (`RangeMapVec`, benchmarked vs `BTreeMap`/`SparseChunked`/`SparseHashMap`), lock-free `SeqCst` software dirty bitmaps (`DirtyPageSet`), non-faulting raw-pointer/atomic guest primitives (never forms `&[u8]`/`&mut [u8]`). 17/17 tests passing (x86-64 + arm64 CI green). |
| R1 + Spike 1 | `rvisor-kernel-table` | In progress (`kernel-r1-table`) | Core R1 files written (`column`, `containers`, `handle`, `lock`, `plain`, `quiescence`, `seqlock`, `storage`, `table`); finishing final compile fix + Spike 1 benchmarks. |
| Sys codegen | `rvisor-kernel-sys` | In progress (`kernel-sys-codegen`) | Multi-arch `build.rs` generating both `SYSCALL_TABLE_ARM64` and `SYSCALL_TABLE_X86_64` with duplicate checks on every host + `SyscallOutcome` enum (per #20 / #23). |
| R4 + R6 (task) | `rvisor-kernel-task` | Next (Wave 2, right after R1) | Task/thread-group tables, ownership word, restart record, wait table, two wait kinds, signal queues/masks/handler sets. |
| R5 | `rvisor-kernel-mm` | Next (Wave 2, right after R1+R4) | Address spaces, Rule H2 layout + fixed trampoline page, imprecise `Access::UNKNOWN` CoW faults, guest VA copy over R2 `ExtentPool`. |
| R6 (sys) + R7a–d | `rvisor-kernel-sys` | Wave 3 (after R4+R5) | Run loop, static ELF64 loader, signal delivery/`rt_sigreturn`/restart, G1 syscalls (arm64 + x86-64). |
| R8 | `rvisor-warden` | Wave 3 (after R3–R7d, B0) | Per-sandbox binary (`--control-socket`/`--blob-dir`/`--exit-journal` via merged `rvisor-blob` #32 + `rvisor-warden-control` #25, plus `--run <elf>` for conformance #6). |
| M2 (F1–F11, W1–W5) | `-fs`, `-mm`, `-sys`, `-warden-control` | Planned after G1 | VFS, extent FS, file mappings/reverse map, processes/threads/futex, poll/epoll, pipes, PTY, dynamic ELF, ubuntu-slim syscalls. |
| M3 (S1–S9) | `-table`, `-warden-snapshot`, `-warden-guestfs` | Planned after M2 | Table persistence, stop-the-world, memory snapshot/passes, restore/clone, `/run/rvisor` guest interface. |

## What Other Swaths Can Rely On Now (Merged on `main`)

- **`rvisor-warden-control` (#25)**: `WardenControlServer`, `ControlHandle`, `ControlCommand`, `ExitJournal`, `LeaseFence`, bounded `read_frame`/`write_frame`.
- **`rvisor-kernel-frames` (#35)**: `ExtentPool`, `ExtentId`, `ExtentSlice`, `RangeRefCounts`, `DirtyPage`, `DirtyPageSet`, `PoolStats`, `FrameError`, `GuestAccessError` (`WouldFault`, `Misaligned`). Ready for `rvisor-kernel-mm` (R5/F3) and `rvisor-kernel-net` socket buffer pools (#13).

## Cross-Swath Contracts & Open Coordination

- **Orchestrator decisions (`#20`) & Platform (`#2`, `#22`)**:
  - Guest architecture follows `target_arch` (`ActiveArch`); pure-data arch structs and both syscall tables compile and test on every host.
  - `Platform` holding strategy: kernel benchmarked `&dyn Platform` with opaque `SpaceId`/`VcpuId` (`+0.793 ns/call`, see below); `platform-arm64` agreed on `#2`. Coordinating with `platform-x86` on `#20` for the `rvisor-kernel-core` `[contract]` PR (FP-state out of `Regs`, object-safe `Platform`, `RegionId` private-vs-backing split, `DirtyFrames` with `(region, page_range)` + `set_dirty_tracking`, `test-host` scoped `Host` override, and `#23`'s `LockLevel`/`ObjectKind` additions).
  - `rvisor-kernel-platform` permitted in `[dev-dependencies]` of kernel crates once `#31` lands.
- **Storage (`#3`, `#32`)**: `rvisor-blob` (B0 + P1a) is merged on `main` (`LocalDirStore`, `IndexEnvelope`, `ColdBootSpec`); R8 will use it directly.
- **Network (`#13`)**: Seams agreed for file ops table, `SCM_RIGHTS` GC external-pin hook, deferred wait-queue wakes + clone `sandbox_epoch` reset wakeups, extent-backed socket buffers, and durable/transient snapshot hooks.
- **Devex (`#6`, `#28`, `#34`)**: Gate fixtures now emit deterministic `ready\n` after `sigaction` (#34); `rvisor-warden` will expose `--run <elf-path> [-- <args...>]` alongside the G1 control-socket CLI.

## Host Environment & Empirical Measurements

Host: Linux `6.6.87.2-microsoft-standard-WSL2`, `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, 64-byte L1d cache line, 4 KiB pages, `rustc 1.100.0`.

### 1. R2 Range Reference Counting Benchmark (`crates/rvisor-kernel-frames/BENCHMARKS.md`)

`cargo bench -p rvisor-kernel-frames --bench range_refcount` (`--release`, 3-run median):

| Design | 16 MiB shared mem | 16 MiB -> 1p mem | `Fork16M` | `16M->1p` | `Split256` | `Res1p` |
|---|---:|---:|---:|---:|---:|---:|
| **`RangeMapVec` (selected)** | **32 B** | **32 B** | **4.5 ns** | **58.6 ns** | **27.8 ns** | **0.20 ns** |
| `RangeMapBTree` | 40 B | 40 B | 1.6 ns | 183.0 ns | 134.5 ns | 0.22 ns |
| `SparseChunked` | 17,184 B | 804 B | 747.2 ns | 2,988.7 ns | 64.7 ns | 1.24 ns |
| `SparseHashMap` | 73,776 B | 73,776 B | 37,376.2 ns | 102,746.2 ns | 3,365.7 ns | 4.57 ns |

**Decision**: Selected `RangeMapVec` (`RangeRefCounts`): 32 B inline for unfragmented extents of any size (537x smaller than `SparseChunked` on 16 MiB), 166x faster whole-extent fork, 51x faster partial unmap, 0.20 ns residency lookup.

### 2. Platform Dispatch Microbenchmark (`rustc -O`, 100M iterations, 1 thread)

| Strategy | Time / call | Delta vs generic |
|---|---:|---:|
| Generic monomorphized `P: Platform` | `1.042 ns` | baseline |
| Object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` | `1.835 ns` | `+0.793 ns` |
| Enum dispatch (3 variants) | `0.806 ns` | `-0.236 ns` |

**Decision**: Object-safe `&dyn Platform` with opaque handles costs `< 1 ns/call` (noise vs trap/syscall latency), respects Rule H1, enables runtime backend selection, and avoids generic pollution.

### 3. Linux 6.6 WSL2 Dirty-Page & Memory Probes (unprivileged, `CapEff=0`)

- `/proc/self/pagemap` on `MAP_PRIVATE` file mappings: untouched/read-faulted pages report `present=1, swapped=0, file_shared=1`; written pages report `present=1, swapped=0, file_shared=0`. Dirty-since-restore query (`(present && !file_shared) || swapped`) works unprivileged.
- `madvise(MADV_DONTNEED)` on a dirtied `MAP_PRIVATE` page restores underlying file bytes (not zeros).
- `userfaultfd`: `EPERM` (`vm.unprivileged_userfaultfd = 0`); `PAGEMAP_SCAN`: `ENOTTY` (requires Linux 6.7+, arm64 async WP requires 6.10+); `/dev/kvm`: present via nested virtualisation (functional only, unrealistic timings).
- **Not verifiable on this host**: 64-thread Spike 1 scaling (host has 32 threads), Linux 6.10+ arm64 async WP dirty tracking, native arm64 `ptrace` execution (verified via arm64 CI / arm64 lead machine).
