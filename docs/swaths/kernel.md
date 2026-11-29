# Kernel Swath Status and Architecture

Owns:
- Kernel crates: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`
- Warden crates: `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`

## Current Status

| Package | Crate | Status | Notes |
|---|---|---|---|
| R1 + Spike 1 | `rvisor-kernel-table` | In progress (`kernel-r1-table`) | Columnar tables, 4 column kinds, 3 guard forms, arm64-safe seqlock, quiescence, containers, Spike 1 benchmarks |
| R2 | `rvisor-kernel-frames` | In progress (`kernel-r2-frames`) | Host-backed extents, range refcounts (benchmarked range-map vs sparse per-frame), software dirty set, non-faulting guest primitives |
| Control | `rvisor-warden-control` | In progress (`kernel-warden-control`) | Listening Unix socket server (`WardenControlMessage`), reconnectable lifecycle, atomic exit journal |
| R4 + R6 (task) | `rvisor-kernel-task` | Next (Wave 2, after R1) | Task/thread-group tables, ownership word, restart record, wait table, two wait kinds, signal queues/masks/handler sets |
| R5 | `rvisor-kernel-mm` | Next (Wave 2, after R1+R2+R4) | Address spaces, Rule H2 layout + fixed trampoline page, imprecise `Access::UNKNOWN` CoW faults, guest VA copy |
| R6 (sys) + R7a–d | `rvisor-kernel-sys` | Wave 3 (after R4+R5) | Run loop, static ELF64 loader, signal delivery/`rt_sigreturn`/restart, G1 syscalls |
| R8 | `rvisor-warden` | Wave 3 (after R3–R7d, B0) | Per-sandbox binary (`--control-socket`/`--blob-dir`/`--exit-journal` plus `--run <elf>` for conformance) |
| M2 (F1–F11, W1–W5) | `-fs`, `-mm`, `-sys`, `-warden-control` | Planned after G1 | VFS, extent FS, file mappings/reverse map, processes/threads/futex, poll/epoll, pipes, PTY, dynamic ELF, ubuntu-slim syscalls |
| M3 (S1–S9) | `-table`, `-warden-snapshot`, `-warden-guestfs` | Planned after M2 | Table persistence, stop-the-world, memory snapshot/passes, restore/clone, `/run/rvisor` guest interface |

## Cross-Swath Contracts & Open Coordination

- **Platform (`#2`)**:
  - `rvisor-kernel-frames` produces `ExtentRun { backing: BackingId(region.id.0), offset, len }` from `Host::alloc_region` / `Host::map_readonly_private`. Expects `LinuxHost` and `Platform` backends to share the `RegionId`/`BackingId` namespace (backing `alloc_region` with a shareable fd such as `memfd_create`).
  - `-table`, `-frames`, `-task`, and `-mm` are arch-agnostic (querying `Platform::layout()` for Rule H2). `-sys` builds arm64 first and will wire x86-64 once `rvisor-kernel-arch` and `Platform` define the multi-arch seam.
  - Until A1 (`rvisor-kernel-arch` signal frames, trampoline bytes, auxv builder) lands, `-sys` uses a minimal internal stand-in and will drop it once A1 merges.
- **Storage (`#3`)**:
  - `rvisor-warden` (R8) will integrate directly with `rvisor-blob` (B0) for cold-boot `Spec` index + image data blobs, using a minimal stand-in reader only if B0 is not yet merged when R8 is ready.
  - M3 `rvisor-warden-snapshot` will coordinate on the Manifest index-blob format.
- **Devex (`#6`)**:
  - In addition to the G1 control-socket CLI (`--control-socket`, `--blob-dir`, `--exit-journal`), `rvisor-warden` will provide `--run <elf-path> [-- <guest-args...>]` for standalone conformance execution.

## Host Environment & Empirical Probes

Measured on the shared x86-64 build/test machine:
- **Host**: Linux 6.6.87.2-microsoft-standard-WSL2, x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, 64-byte L1d cache line, 4 KiB pages.
- **`/proc/self/pagemap` dirty-since-restore probe** (unprivileged, `CapEff=0`):
  - On a `MAP_PRIVATE` file mapping, untouched and read-faulted pages report `present=1, swapped=0, file_shared=1`; a written page reports `present=1, swapped=0, file_shared=0`. Dirty-since-restore detection (`(present && !file_shared) || swapped`) works unprivileged on Linux 6.6.
  - Confirmed empirically: `madvise(MADV_DONTNEED)` on a dirtied `MAP_PRIVATE` page restores the underlying file bytes (not zeros). Chunk reuse in `rvisor-kernel-table` must therefore reinitialize every column and derive liveness solely from the chunk directory + header.
- **Kernel dirty-tracking features on this host**:
  - `userfaultfd`: blocked unprivileged (`vm.unprivileged_userfaultfd = 0`, `EPERM`).
  - `PAGEMAP_SCAN` ioctl: `ENOTTY` (requires Linux 6.7+, and Linux 6.10+ on arm64 for async write-protect).
  - `/dev/kvm`: present (`crw-rw---- root:kvm`, nested virtualisation — functional only, unrealistic timings).
- **What cannot be verified on this host**:
  - 64-thread Spike 1 scaling (host has 32 threads; Spike 1 will report 1, 8, 16, and 32 threads truthfully).
  - Linux 6.10+ arm64 asynchronous write-protect dirty tracking.
  - Native arm64 `ptrace` execution (verified on GitHub Actions `Linux (arm64)` runners and the arm64 lead machine).

## Decisions & Measurements

*(Updated as Spike 1, R2 range-refcount benchmarks, and subsequent milestones complete.)*
