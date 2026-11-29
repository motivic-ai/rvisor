# Kernel Swath Status and Architecture

Owns:
- Kernel crates: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`
- Warden crates: `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`

## Current Status

| Package | Crate | Status | Notes |
|---|---|---|---|
| Control | `rvisor-warden-control` | **Merged (#25)** | Listening Unix socket server (`WardenControlMessage`), reconnectable lifecycle, bounded framing, atomic `ExitJournal`, monotonic `LeaseFence`. 23/23 tests passing (x86-64 + arm64 CI green). |
| R1 + Spike 1 | `rvisor-kernel-table` | In progress (`kernel-r1-table`) | Columnar tables, 4 column kinds, 3 guard forms, arm64-safe seqlock, quiescence, containers, Spike 1 benchmarks |
| R2 | `rvisor-kernel-frames` | In progress (`kernel-r2-frames`) | Host-backed extents, range refcounts (benchmarked range-map vs sparse per-frame), software dirty set, non-faulting guest primitives |
| R4 + R6 (task) | `rvisor-kernel-task` | Next (Wave 2, after R1) | Task/thread-group tables, ownership word, restart record, wait table, two wait kinds, signal queues/masks/handler sets |
| R5 | `rvisor-kernel-mm` | Next (Wave 2, after R1+R2+R4) | Address spaces, Rule H2 layout + fixed trampoline page, imprecise `Access::UNKNOWN` CoW faults, guest VA copy |
| R6 (sys) + R7a–d | `rvisor-kernel-sys` | Wave 3 (after R4+R5) | Multi-arch syscall codegen (`arm64` + `x86_64`), outcome enum, run loop, static ELF64 loader, signal delivery/`rt_sigreturn`/restart, G1 syscalls |
| R8 | `rvisor-warden` | Wave 3 (after R3–R7d, B0) | Per-sandbox binary (`--control-socket`/`--blob-dir`/`--exit-journal` plus `--run <elf>` for conformance) |
| M2 (F1–F11, W1–W5) | `-fs`, `-mm`, `-sys`, `-warden-control` | Planned after G1 | VFS, extent FS, file mappings/reverse map, processes/threads/futex, poll/epoll, pipes, PTY, dynamic ELF, ubuntu-slim syscalls |
| M3 (S1–S9) | `-table`, `-warden-snapshot`, `-warden-guestfs` | Planned after M2 | Table persistence, stop-the-world, memory snapshot/passes, restore/clone, `/run/rvisor` guest interface |

## Cross-Swath Contracts & Open Coordination

- **Platform (`#2`, `#22`)**:
  - `RegionId` / `BackingId`: unified ID space agreed; kernel supports folding them into one type and splitting private table memory (`MAP_PRIVATE | MAP_ANONYMOUS`) from shareable guest backing memory on `Host`.
  - **Multi-arch**: guest arch matches host `target_arch` (`ActiveArch`), both `arm64` and `x86_64` compiled everywhere.
  - **`Platform` holding strategy**: benchmarked below — kernel recommends object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles (`+0.793 ns/call` vs generic monomorphization) so one `rvisor-warden` binary selects `ptrace`/`seccomp-trap`/`kvm` at runtime without threading `<P: Platform>` through kernel crates or breaking Rule H1.
- **Storage (`#3`)**:
  - Aligned on `rvisor-blob` B0 API (`LocalDirStore`, `IndexEnvelope`, `ColdBootSpec`, 64 KiB `Sha256Leaf` leaves, 8 MiB cap) and M3 `Manifest` envelope refs.
- **Network (`#13`)**:
  - Confirmed seams for per-kind file ops table, `SCM_RIGHTS` GC external-pin hook, deferred wait-queue wakes + clone `sandbox_epoch` reset wakeups, extent-backed socket buffers, and durable vs transient snapshot hooks.
- **Devex (`#6`)**:
  - `rvisor-warden` will provide `--run <elf-path> [-- <guest-args...>]` alongside the G1 control-socket CLI for standalone conformance runs.
- **Step 0 Review (`#23`)**:
  - `rvisor-kernel-sys/build.rs` will be evolved to emit both `SYSCALL_TABLE_ARM64` and `SYSCALL_TABLE_X86_64` before R7a–R7d fan out, and `SyscallHandler` will return an explicit `SyscallOutcome` enum (supporting `NoWriteReturn` for `rt_sigreturn`, task/group exit, and restart).

## Host Environment & Empirical Measurements

Measured on the shared x86-64 build/test machine:
- **Host**: Linux `6.6.87.2-microsoft-standard-WSL2`, x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, 64-byte L1d cache line, 4 KiB pages.

### Platform Dispatch Microbenchmark (`rustc -O`, 100M iterations, 1 thread)

| Strategy | Time / call | Delta vs generic |
|---|---:|---:|
| Generic monomorphized `P: Platform` | `1.042 ns` | baseline |
| Object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` | `1.835 ns` | `+0.793 ns` |
| Enum dispatch (3 variants) | `0.806 ns` | `-0.236 ns` |

**Decision**: Object-safe `&dyn Platform` with opaque handles costs `< 1 ns/call` (negligible against trap/syscall latency), respects Rule H1, enables runtime backend selection, and avoids generic pollution across kernel crates.

### Linux 6.6 WSL2 Dirty-Page & Memory Probes (unprivileged, `CapEff=0`)

- `/proc/self/pagemap` on `MAP_PRIVATE` file mappings: untouched and read-faulted pages report `present=1, swapped=0, file_shared=1`; written pages report `present=1, swapped=0, file_shared=0`. Dirty-since-restore query (`(present && !file_shared) || swapped`) works unprivileged.
- `madvise(MADV_DONTNEED)` on a dirtied `MAP_PRIVATE` page restores the underlying file bytes (not zeros). Chunk reuse in `rvisor-kernel-table` must therefore reinitialize every column and derive liveness solely from the chunk directory + header.
- `userfaultfd`: `EPERM` (`vm.unprivileged_userfaultfd = 0`).
- `PAGEMAP_SCAN` ioctl: `ENOTTY` on Linux 6.6 (requires Linux 6.7+; arm64 async WP requires Linux 6.10+).
- `/dev/kvm`: present (`crw-rw---- root:kvm`, nested virtualisation — functional only, unrealistic timings).
- **Not verifiable on this host**: 64-thread Spike 1 scaling (host has 32 threads), Linux 6.10+ arm64 async WP dirty tracking, native arm64 `ptrace` execution (verified via arm64 CI / arm64 lead machine).
