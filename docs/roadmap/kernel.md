# Kernel Swath Roadmap for Handover

Owns: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`, `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`.
Baseline `origin/main` at the first handover: `12ef452`. The second lead started at `2a9273a`, the third at `0b90c11` (19:50Z on 2026-11-29); this file is kept current by the lead.

---

## State on `main`

- **R1 (`rvisor-kernel-table`, PR #61):** Columnar `Table<K>`, 64-bit generation-parity `Handle<K>`, `Plain`/`define_plain!`, 4 column kinds, 3 guard forms, `RowLock`/`GlobalLock`/`ShardedLock` + `LockLevel` order checker, `QuiescenceDomain`, `SparseRadixArray`, `AtomicCellMap`, `ChainedHashTable`, `DeferredPool`/`DeferredList`. Proved by `cargo test -p rvisor-kernel-table` (passes all unit/acceptance tests, 0 failed) and `cargo bench -p rvisor-kernel-table --bench spike1` (`crates/rvisor-kernel-table/BENCHMARKS.md`).
- **S2 (`rvisor-kernel-table`, PR #127):** `RVTB0001` table dump/restore, `MAP_PRIVATE` base mapping, `PAGEMAP_SCAN` (`vec_len <= 512`), `/proc/self/pagemap` fallback, `UFFD_FEATURE_WP_ASYNC` incremental dirty tracking (lock columns omitted). Proved by `cargo test -p rvisor-kernel-table --test persistence_s2` (all pass, 0 failed; `UFFD_FEATURE_WP_ASYNC` verified on Linux 6.18.58 x86-64, not verified on arm64 Linux).
- **R2 (`rvisor-kernel-frames`, PR #35, #187):** `ExtentPool` over `Host` (`with_min_slab_pages(512)` 2 MiB slabs), `RangeRefCounts` (`RangeMapVec`), `SeqCst` software `DirtyPageSet` + `mark_slice_dirty`, non-faulting guest load/CAS/copy primitives. Proved by `cargo test -p rvisor-kernel-frames` (17 passed on `main`; 19 in PR #237) and `cargo bench -p rvisor-kernel-frames --bench range_refcount` (`crates/rvisor-kernel-frames/BENCHMARKS.md`).
- **R4 + R6 task half + F7 + F10 + S3 + S5 (`rvisor-kernel-task`, PR #78, #112, #164, #187):** Task/thread-group tables, ownership word, `RestartRecord`, Host clocks + absolute-deadline sleep, intrusive `WaitTable` (`Interruptible`/`Short`), signal queues/masks/nested `SignalHandlers`, multi-thread groups, futex (`FUTEX_WAIT`/`WAKE`/`CMP_REQUEUE`/robust list), process tree/reaping, two-phase `StopTheWorldCoordinator` (Issue #150 closed: `0/640` 4-core + `0/400` 1-core oversubscribed failures), `ClockRebase`, lock-free O(1) `advance_sandbox_epoch_past`/`sync_sandbox_epoch`. Proved by `cargo test -p rvisor-kernel-task` (all pass; note CI flake in `regression_futex_unqueue_vs_concurrent_requeue_stress` fixed in PR #237) and `cargo bench -p rvisor-kernel-task --bench signal_lock` (`crates/rvisor-kernel-task/BENCHMARKS.md`).
- **R5 + F3 (`rvisor-kernel-mm`, PR #76, #118, #187):** Address spaces, `SortedVec` `VmaIndex`, Rule H2 layout + immutable trampoline page, imprecise `Access::UNKNOWN` CoW faults, `brk` (`brk_start`), anonymous `mmap`/`munmap`/`mprotect`, F3 `FileContent` + `SortedPrunedVec` `ReverseMap` + `SIGBUS` + `write_protect_address_space` + `mark_slice_dirty`. Proved by `cargo test -p rvisor-kernel-mm` (39 passed on x86-64; arm64 live ptrace test verified in `CI/Linux (arm64)`) and `cargo bench -p rvisor-kernel-mm --bench vma_lookup` / `--bench rmap_lookup` (`crates/rvisor-kernel-mm/BENCHMARKS.md`).
- **F1 + F6 + F8 + F11 + W1 (`rvisor-kernel-fs`, PR #115, #128, #148):** Per-FS columnar VFS core, lock-free path walk + seqlock validation, mount table, open file descriptions, `FdTable`, `AttrFileStore` (`show`/`store`/`notify`), pipes (`F11`), PTY + line discipline (`F6`), `EpollRegistry`/`poll_fds`/`select_fds`/`EventFd` (`F8`), `TmpFs` + `DevFs` (`W1`), network seams (#13). Proved by `cargo test -p rvisor-kernel-fs` (41 passed: 17 `vfs_f1` + 24 `m2_ipc_devfs_tmpfs`, 0 failed).
- **Sys codegen + Gate G1 (`arm64` + `x86_64`) + Socket/FD syscalls (`rvisor-kernel-sys`, PR #49, #104, #167, #183):** Build-time dual-arch dispatch tables (`SYSCALL_TABLE_ARM64` + `SYSCALL_TABLE_X86_64`), static ELF64 loader, signal delivery + Rule H2 `rt_sigreturn` + syscall restart, `RunLoopServices`, 46 syscalls (Gate G1, 10 `g1-adjacent`, 16 socket syscalls, `open`/`openat`/`read`/`write`/`writev`/`close`/`ioctl`/`fcntl`/`poll`/`ppoll`/`epoll_*`), live arm64 & x86-64 `PtracePlatform` tests + live x86-64 musl TCP guest. Proved by `cargo test -p rvisor-kernel-sys` (all pass on x86-64 Linux and `CI/Linux (arm64)`).
- **Control (`rvisor-warden-control`, PR #25, #44, #117):** Listening Unix socket `WardenControlServer`, wire handshake, spec-only `StartColdBoot`, bounded framing, atomic `ExitJournal`, monotonic `LeaseFence` + `RenewLease`. Proved by `cargo test -p rvisor-warden-control` (all pass, 0 failed).
- **S8 (`rvisor-warden-guestfs`, PR #143):** `/run/rvisor` attribute files (`job_id`, `tier`, `deadline`, `events`, `notify`, `ready`) over F1 `AttrFileStore`. Proved by `cargo test -p rvisor-warden-guestfs` (all pass, 0 failed).
- **R8 + Live M3 Warden (`rvisor-warden`, PR #163, #187):** `--control-socket`/`--blob-dir`/`--exit-journal` + `--run <elf>` CLI, Gate G1 **PASSED on arm64 Linux `PtracePlatform`** (CI run `46275590769` at `278e32c`: `cargo test --workspace` runs `acceptance_r8` 2/2 and `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` runs 2/2), live x86-64 `PlatformBackend::{Auto, Ptrace, Kvm, SeccompTrap}`, 2 MiB `ExtentPool` slabs, live STW `Full`/`Delta` snapshot + lazy/`BlobProfile`/`Clone` restore over `LocalDirStore`, `FamilyArenaStore`, and `PagerClientBlobStore`. Proved by `cargo test -p rvisor-warden` (18 passed, 1 ignored manual bench on x86-64; note `acceptance_r8` is `aarch64`-only on `main` until PR #217 merges) and `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` (`crates/rvisor-warden/BENCHMARKS.md`).
- **S1 + S4 + S5 + S9 (`rvisor-warden-snapshot`, PR #187):** Full/Delta STW snapshot engine, persistent CoW `ExtentTree` (Issue #100 parent-independent GC: `parent_manifest` inline outside `IndexEnvelope::refs`), distinct `RVWT`/`RVWP` magics, `BlobProfile` + contiguous `WarmPageCache` batching, `RestoreMode::{Resume, Clone}`, `SchemaRegistry`, `PassScheduler`. Proved by `cargo test -p rvisor-warden-snapshot` (13 passed on `main`; 18 in PR #237) and `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench` (`crates/rvisor-warden-snapshot/BENCHMARKS.md`).
- **M2 `rvisor-kernel-fs` complete (PR #215, merged):** `ExtentFs` (F2), `ProcFs` + `SysFs` (W2), `CgroupFs` (W5). Proved by `cargo test -p rvisor-kernel-fs`.
- **x86-64 Gate G1 through the warden (PR #217, merged):** `SeccompTrapPlatform` default on x86-64, `RVISOR_PLATFORM=auto|systrap|kvm|ptrace`. Proved by `cargo test -p rvisor-warden --test acceptance_r8` (4 passed) and `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` (2 passed), both re-run at `d5c963a` on the x86-64 WSL2 host. `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` fills all four runtime rows (numbers on issue 172).
- **arm64 `SeccompTrapPlatform` (platform PR #77, merged):** not yet wired into the warden's arm64 default (still `PtracePlatform`).
- **Docs (`docs/swaths/kernel.md`, PR #220):** Up to date through `#187`.

---

## In flight

Kept current by the third kernel lead (started 19:50Z on 2026-11-29). Each line: PR or branch (a same-name worktree sits beside the lead's), state, next action. The project target is issue 356: `rvisor shell`, an interactive shell in a stock Ubuntu image.

Towards `rvisor shell`:

- **PR #299** `kernel-warden-vfs`: per-sandbox VFS (`crates/rvisor-warden/src/fs_mount.rs`), `RootSource::{Empty, HostDir, Image}`, standard mounts, console stdio, `--platform`. Reviewed twice; the three blockers (snapshot refusal on every path, fd-set and non-empty-root holes in the guard, guest fd 2 off the worker's stderr) are fixed at `e8bce35`; verdict MERGE. Merged with main at `2d856e8`; merges when that CI run is green. Its start-up and PSS numbers are interim (not in a `BENCHMARKS.md`).
- **Branch `kernel-ubuntu-userland`** (stacked on #299, no PR yet): stock `ubuntu:24.04` userland, non-interactive. Dynamic executables boot from the sandbox root (`e8d6a8e`); a syscall trace env var; procfs, devfs, statfs, `copy_file_range` work in progress. Done when a committed test runs a script of ordinary shell use from the Ubuntu root with the same output as native. Also owns what #299's review left: `/proc/self` for forked children, `/dev/stdin|stdout|stderr|fd`, host-directory population cost and ownership.
- **Branch `kernel-console-tty`** (stacked on #299, no PR yet): `rvisor-warden --tty`: guest pty as the console, init as session leader with a controlling terminal, master pumped to the warden's stdin and stdout (pipes or a terminal), job control. Shape agreed with control on issue 391: the terminal bit is `ColdBootSpec::tty` in control-socket mode (control adds the field to `rvisor-blob`), the size arrives as `WardenControlMessage::ConsoleResize` (control's `[contract]` PR), no host pty in the worker.
- **Storage PR #273** (image root through `RootSource::Image`) and **network PR #265** (`NetSubsystem`, `/proc/net`, switch NIC) are stacked on #299; kernel reviews and merges them after it.

Conformance (next step 2):

- **PR #376** `kernel-conform-fs`: FIFOs/`mknodat`, SIGPIPE on partial writes, pipe `ESPIPE`, directory errnos, `statx` mount root, `RENAME_EXCHANGE` (not on ExtentFs). Reviewed: MERGE. Merged with main after #279 (`7e8173c`); merges when CI is green. Follow-up from its review, taken by `kernel-conform-proc`: `PipeStore::open_end` can count an end on a pipe that is being destroyed.
- **PR #378** `kernel-tmpfs-content`: TmpFs files backed by `FileContent` on first `mmap` (`MAP_SHARED`, SIGBUS, truncate invalidation). Reviewed: MERGE AFTER FIXES (two small ones); fix in progress.
- **Branch `kernel-conform-proc`** (no PR yet): `capget`/`capset`, CPU-time clocks and rusage, `/proc` statm/fdinfo/fd links, itimers in progress, a committed benchmark of the CPU-time accounting cost in progress.
- **Branch `kernel-conform-exec`** (no PR yet): `execveat` and `#!` scripts (`084328c`); then wait flags, `CLONE_SETTLS` EPERM, mmap flags, `RLIMIT_DATA`.

Memory, tables, snapshots:

- **PR #332** `kernel-mm-fault-followup`: capture-cost measurement settling fault-around 16/512 against eager; discard of never-written pages after capture. Reviewed: wording fixed as asked, merged with main (`f74a688`); merges after the reviewer's confirmation and CI.
- **PR #344** `kernel-table-lazy-alloc`: lazy zero-fill of new table chunks (VFS table memory 1848 -> 1216 KiB per sandbox; time not decided). The soundness finding (skip reachable for a type whose all-zero pattern is invalid) is fixed by a sealed marker at `69d001c`; re-review in progress.
- **Branch `kernel-snapshot-fidelity`** (no PR yet): signal state across snapshot/restore (issue 268), `Stop`/`Move` snapshots keep the world stopped through the commit and truthful captured parts (issue 257), clean `MAP_PRIVATE` file pages point-in-time (issue 347).

Reviews owed to other swaths:

- **Storage PR #372** (fcntl record locks, OFD locks, flock in `rvisor-kernel-fs`/`-sys`): kernel review posted, MERGE AFTER FIXES (does not compile on a merge with main: one line; spurious `EDEADLK` from a woken waiter's stale entry). Storage fixes; kernel merges.
- **Platform PR #297** (guest vDSO on both architectures; touches `rvisor-kernel-mm`, `-sys`, `rvisor-warden`): kernel review in progress (issue 316).
- **Platform fix for issue 384** (x86-64 AVX state lost across signal handlers; touches `rvisor-kernel-sys` signal delivery): review when the PR is up. It matters for the shell: glibc uses AVX string functions and a shell takes signals at arbitrary instructions.

Merged since the third lead started: #279 (gpu's guest character-device seam: `GuestMemoryIo`, `ioctl_with_memory`, `on_open`/`abort_open`; kernel follow-ups below), contract #307 (arm64 `sigaltstack` boundary, merged by the orchestrator).

Merged in the second lead's stretch: #215, #217, #236, #254, #280, #283, #294, #237, #290, #281, #233, #312.

Kernel follow-ups owed after #279 (from its kernel review): a blocking ioctl entry that drops the epoch pin and goes offline for the host round trip (today a device ioctl holds a stop-the-world for as long as the host driver takes); no `release` for `O_PATH` descriptions (also wrong for pty slaves today); `FileOpsRegistry::register` must refuse an occupied custom kind; a snapshot rule for open device files.

---

## Next steps, in order

Ordered by what gets a real guest workload measured against `runsc` soonest.

1. **Land the rest of the M2 stack: #299, then network's #265 and storage's #273 on top of it.**
   - Done when: on `main`, `cargo test -p rvisor-warden --test m2_busybox_acceptance` passes (busybox `sh -c 'sleep 1; echo ok'` prints `ok`, zero live frames), `cargo test -p rvisor-warden --test m2_rootfs_boot` passes, and `cargo test -p rvisor-kernel-sys --test linux_x86_64_dynamic_elf` runs the glibc dynamic hello un-ignored.
   - Size: small (merge work and CI time; CI queue depth is the constraint, issue 314).

2. **gVisor conformance tier 0 -> 1 -> 2 in three columns (issue 6).**
   - Measured on a local integration of #312 + #299 + #281 (tree `e23b19c`, x86-64 WSL2, systrap), harness as is: tier 0 native 200/201, runsc 200/201, rvisor 69/105 subtests (4/9 binaries); tier 1 native 373/410, runsc 400/410, rvisor 90/416 (0/11). Per case with the runner's guest-environment bugs worked around (issue 371, devex): rvisor passes 138 of 201 native-passing tier-0 cases and 300 of 521 tier-1 cases. Kernel causes, largest first: FIFOs/`mknodat` (49), TmpFs not `FileContent`-backed (45), `execveat` (19), `capget` (14 + 22 root-only), `/proc/<pid>/fd` links + `fdinfo` (14), `#!` scripts (11), CPU-time clocks (9), `statx` mount root (8), wait flags (8), `RENAME_EXCHANGE` (6), then small ones. Fix agents: `kernel-conform-fs`, `kernel-conform-proc`, `kernel-tmpfs-content`; exec-side causes (`execveat`, `#!`, `CLONE_SETTLS` non-canonical EPERM, wait flags, mmap flags, `RLIMIT_DATA`) follow #312.
   - Crates/files: one file per missing syscall under `crates/rvisor-kernel-sys/src/sys/`; record pass matrices in `crates/rvisor-conformance` per its README.
   - Done when: `cargo build --release --bin rvisor-warden && timeout 900 cargo xtask conform run --preset g1-adjacent --compare-runners native,runsc,rvisor --warden-bin target/release/rvisor-warden` reports a pass rate per column, then `--preset vfs-proc`, then `--preset threads-readiness-pty`. Fan out one agent per failing test binary.
   - Size: medium per tier.

3. **Real-workload rows in the end-to-end scoreboard (with devex).** Busybox shell start-up (`sh -c true`), a fork+exec loop, a file-heavy loop (`tar` of a tree in `/tmp`), and a dynamic glibc binary, each native | runsc | rvisor in one run. Needs a `[to:devex]` issue for the `rvisor-bench` rows; the kernel side supplies the fixtures (`cargo xtask busybox`).
   - Done when: `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` prints those rows in three columns.

4. **Start-up cost of the VFS:** pack each table's columns into fewer host regions (23 regions per filesystem today, ~4.4 us each) in `rvisor-kernel-table`; persistence works per column region, so snapshot format is touched. Done when the runtime scoreboard's start-up row is back within ~0.5 ms of the pre-VFS 3.5 ms, measured same-session.

5. **Image root and the M2 demo:** storage's `RvimExtentImageSource` plugs into `RootSource::Image` (issue 221); then F9 exec/PTY attach over the control socket (a `[contract]` PR in `rvisor-protocol` for `Exec`/`Pty` frames) and `bash -lc 'ls /; cat /etc/os-release'` from an ingested ubuntu-slim image, plus the 4 KiB-in-100-MiB copy-up check. Warden cold boot should also go through the execve path (dynamic init) and map the platform vDSO once issue 291 gives a safe installer.

6. **Multi-thread guests on SeccompTrapPlatform (issue 298, platform swath):** one vCPU per address space runs at a time with no preemption, so a spinning thread starves its siblings. Needed before threaded workloads (Python, JVM) and conformance tier 2. Kernel side: `kill`/`tgkill` kick a running vCPU (in #312).

7. **M3 snapshot of what M2 added:** VFS (root + tmpfs contents, open files, cwd), several processes and address spaces, `MAP_SHARED` anonymous memory across spaces, clean private file pages point-in-time (issue from #332's review). Live snapshot refuses these today rather than losing them.

8. **Wire M3 S6/S8/S9 control-socket snapshot/restore/clone, `/run/rvisor` knobs, background passes, and X1/X2/X3 audits**
    - Crates/files: `crates/rvisor-warden/src/{control.rs,runtime.rs,snapshot.rs}`, `crates/rvisor-warden-control/src/*.rs`, `crates/rvisor-warden-guestfs/src/*.rs`, `crates/rvisor-warden-snapshot/src/{schema.rs,capture.rs,restore.rs}`.
    - Done when: `cargo test -p rvisor-warden -p rvisor-warden-snapshot -p rvisor-warden-guestfs` exits 0 covering `StartFromManifest` (`Resume`/`Clone`), live `Snapshot`, `PassScheduler` timed passes under exposure bound, `/run/rvisor/{events,snapshot,fork}` transaction files, per-table schema round-trips (X1), host-resource rebuild hooks (X2), and blocking-syscall restart record audits (X3); M3 demos 1–5 measured against `runsc` checkpoint/restore.
    - Depends on: steps 5, 7; `rvisor-protocol` snapshot/restore control messages (PR #117/#231).
    - Size: **large**.

9. **M6 network + M7 fast-platform kernel seams (arm64 `SeccompTrapPlatform`, bulk-mapped warm restore, `rvisor-kernel-net` + clone reset, vDSO K5)**
    - Crates/files: `crates/rvisor-warden/src/{runtime.rs,snapshot.rs}`, `crates/rvisor-warden-snapshot/src/restore.rs`, `crates/rvisor-kernel-mm/src/{file_mm.rs,space.rs}`, `crates/rvisor-kernel-sys/src/elf.rs`.
    - Done when: arm64 `SeccompTrapPlatform` is the warden default (#254, done); `rvisor-warden` attaches `rvisor-kernel-net` (`RunLoopServices`) and resets established TCP + wakes parked `epoll_wait` on clone; bulk-mapping contiguous preloaded `WarmPageCache` extents cuts 16 MiB post-restore verify from `~90 ms` toward `runsc`'s `~37 ms`; vDSO time/clone-gen page (K5) wired once platform exports it.
    - Depends on: steps 7–8; `platform-arm64` PR #77; `network` T8/T9; `platform` K2/K5.
    - Size: **large**.

10. **M8 live warden blue-green upgrade (U1–U4), M4 pager pin-set / mapping-budget integration (P4–P5), and G1 Decision 2 task-model spike**
    - Crates/files: `crates/rvisor-warden/src/{control.rs,runtime.rs,snapshot.rs}`, `crates/rvisor-warden-snapshot/src/{schema.rs,capture.rs,restore.rs}`, `crates/rvisor-kernel-task/benches/`.
    - Done when: Blue-green warden handover (memfd table/extent/FD transfer + strict single-commit rule + crash injection at every phase) and multi-version schema-upgrade corpus pass in `rvisor-warden`/`rvisor-warden-snapshot`; pager restart pin-set re-declaration passes under cache budget; task-model benchmark (host OS threads vs green threads at 1 / 64 / 10k parked guest threads) is committed in `crates/rvisor-kernel-task/BENCHMARKS.md`.
    - Depends on: steps 8–9; `storage` P2/P5; `control` U5–U7.
    - Size: **large**.

---

## Decisions

### Made

- **Extent range refcounts -> `RangeMapVec`:** Settled by `crates/rvisor-kernel-frames/BENCHMARKS.md` (`## Selection Decision`, `cargo bench -p rvisor-kernel-frames --bench range_refcount` on Linux 6.6.87: `32 B` unfragmented 16 MiB vs `17,184 B` `SparseChunked`; `4.5 ns` vs `747.2 ns` fork; `0.20 ns` residency check). Reopen if adversarial single-page fragmentation on multi-GiB extents shows linear-scan degradation.
- **Platform dispatch -> object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId`:** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`## Platform Dispatch Strategy (platform_dispatch)`, commit `bcaa39b`: `+0.797 ns/call` over generics, `1.594 ns` vs `0.797 ns`, negligible vs `µs`-scale traps, preserves Rule H1). Reopen only if ring-0 K2 moves into an inline syscall path where sub-nanosecond dispatch matters.
- **Columnar tables + per-FS `ChainedHashTable` + per-table column padding:** Settled by `crates/rvisor-kernel-table/BENCHMARKS.md` (`## Authoritative Run (Linux 6.18.58, Commit e80c7cd)` -> `### Decisions Settled`, `cargo bench -p rvisor-kernel-table --bench spike1`: columnar beats `Arc<RwLock>` by `76.7×–181.9×` at 32T; pad lock & hot active-pin columns `FileDescription`/`Task` for `15.9×–23.7×` speedup, keep base-image `DentryPin`/`Inode` dense). Reopen on 64-thread multi-socket or 128-byte-cache-line bare-metal arm64 measurements (not yet verified on this host).
- **Table dirty-page tracking -> `MAP_PRIVATE` base + `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (`vec_len <= 512`) with `/proc/self/pagemap` fallback:** Settled by `crates/rvisor-kernel-table/BENCHMARKS.md` (`### Decisions Settled` at `e80c7cd`: zero fault-handler threads, `3.2–39.6 µs` atomic scan+re-arm for 16 MiB on Linux 6.18.58 x86-64). Verified on native arm64 Linux 7.0 (issue 252). Reopen on a kernel regression.
- **R6 signal locking -> Option B nested `LockLevel::ThreadGroupSignal (80) -> LockLevel::SignalHandlers (90)` + bitset fast path for standard signals `1..=31`:** Settled by `crates/rvisor-kernel-task/BENCHMARKS.md` (`### Decisions Settled` at `4cee072`: `2.34×–3.37×` faster on shared `CLONE_SIGHAND` at 4–16T, `14.5×` 16T disjoint speedup from bitset fast path, `0.39 ns` 16T lock-free `has_deliverable_signal`). Reopen if arm64 `SeqCst` / acquire-release fence measurements on bare-metal arm64 invert the ranking.
- **R5 VMA lookup -> derived `SortedVec` (`VmaIndex`); F3 reverse map -> `SortedPrunedVec` (`ReverseMap`):** Settled by `crates/rvisor-kernel-mm/BENCHMARKS.md` (`## Selection Decision` for `vma_lookup` at `55b6689`: `3.42–8.78 ns` hot lookup, `1.4×–2.0×` faster & `~45%` smaller than `BTreeMap`; `## Selection Decision` for `rmap_lookup` on `9f2836b`: `2.32 ns` at `N=1`, `55.86 ns` at `N=1024`, `5.5×` faster than `UnsortedVec`, `~50%` smaller than `BTreePrunedMap`). Reopen if real workloads exceed `>4096` VMAs per address space or `>4096` mappers per file with heavy insert/remove churn.
- **2 MiB `ExtentPool` slabs (`with_min_slab_pages(512)`) + contiguous `WarmPageCache` batching (`fetch_unit_pages = 64`):** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`### Benchmark-Driven Decisions & Findings` at `7896fd3`: eliminates `EMFILE` & KVM memslot exhaustion — 8 FDs vs 4,096 for 16 MiB — and speeds up warm 16 MiB restore `1.63×` on `Ptrace` and `1.15×` on `KVM` / `1.34×` faster than cold lazy). Reopen if slab fragmentation wastes excessive host RSS on sub-2 MiB sandboxes.
- **Persistent CoW `ExtentTree` + `parent_manifest` inline outside `IndexEnvelope::refs` + false-dirt filtering + `BlobProfile`:** Settled by `crates/rvisor-warden-snapshot/BENCHMARKS.md` (`## Decisions Settled by Measurement`, `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`: false-dirt filtering cuts delta write amplification from `1.250×–1.272×` to `1.000×–1.018×`; `BlobProfile` collapses 256 strided reads to `1` read; Issue `#100` parent-independent GC verified in `live_snapshot_restore.rs`). Reopen if real WAN S3 RTT favors larger `WAN_PRELOAD_MAX_GAP_BYTES` or different `blob_cap` / `fetch_unit_pages`.
- **ExtentFS base image interface -> `ExtentImageSource` trait with image-local IDs (interim default):** Implemented in PR #215 (keeps `rvisor-kernel-fs` free of `rvisor-image`/`rvisor-blob` deps per Rule 1). Reopen only if owner selects raw table-image storage instead of image-local IDs.
- **Anonymous demand-zero faults -> fault-around (`MmConfig::fault_around_pages = 16`, growing to `fault_around_max_pages = 512` along contiguous backing), not eager `mmap` installation (Issue #200):** Settled by `crates/rvisor-kernel-mm/BENCHMARKS.md` (`fault_path` at `5f0dd13`: systrap `30–217 -> 4.2–6.9 µs/page` vs eager `2.9–5.5` in the same loaded runs; runtime scoreboard page fault median `26.38 -> 4.00 µs`; isolated faults back 16 pages instead of the whole VMA; against eager (`fault_path` at `95d7d43`, all windows in one invocation): eager is the faster dense first touch on systrap (2.2–2.8 vs 2.7–3.9 µs/page, two runs of three separate), but a Full capture of 64 touched pages in 16 MiB scans 4097 pages against 1025 and takes 16.6–33.2 ms against 4.4–9.3 ms (no overlap), a cost that grows with reserved, not touched, memory. Memory left committed by capture is no longer a difference: `CaptureOptions::discard_zero_pages` (default on) returns never-written pages of private anonymous VMAs created since the last restore (960 of 1025 pages for `16/512`); its time cost did not separate from the spread at `95d7d43`). Measured on one loaded x86-64 WSL2 host with nested KVM. Reopen if capture can skip never-written pages without reading them (`SEEK_DATA`/`SEEK_HOLE` through a `Host` contract change), or if bare-metal numbers rank the windows differently.

### Open

- **Task model (G1 Decision 2): host OS thread per guest thread vs green threads:** Currently interim 1 host thread per guest thread behind R4's narrow `WaitTable` interface. Settle with a benchmark in `crates/rvisor-kernel-task/benches/` measuring wake latency, quiescence cost per syscall, and RSS per parked thread at `1`, `64`, and `10,000` guest threads (and note K2 ring-0 arrangement `(b)` would force green threads by construction).
- **Fault-around window vs eager install (issue 200, after #280):** 16/512 fault-around is settled against one page per fault (`cargo bench -p rvisor-kernel-mm --bench fault_path`, `crates/rvisor-kernel-mm/BENCHMARKS.md`). Against eager install of the whole mapping it is interim: the reviewer's run had eager faster (2.34 vs 2.89 us/page), and the case against eager (snapshot capture commits and hashes untouched memfd pages) is not yet a committed measurement. Settle with the follow-up's committed capture-cost pass plus `snapshot_runsc_bench` dirty-page count and post-snapshot RSS, same run.
- **Post-restore warm bulk-mapping vs demand faulting (`SnapshotExtentBacking`):** `rvisor` (`KVM`) currently verifies a 16 MiB warm-restored guest in `90.84 ms` vs `runsc` `37.12 ms` (`PR #233`) because preloaded `WarmPageCache` pages still fault page-by-page. Settle by measuring bulk-installing contiguous preloaded extents into guest page tables in `snapshot_runsc_bench` (comparing `time to RESUMED` vs `full 16 MiB verify` and RSS).
- **Pre-started warden pool vs fresh warden spawn on clone (M3 Decision 2):** Settle by comparing create-to-first-exec latency (`rvisor-bench runtime` + M3 demo 2) with fresh `rvisor-warden` processes vs a warm idle pool.
- **Blob cap (`2/4/8/16 MiB`) & fetch unit (`64 KiB..1 MiB`) for memory vs files (M3 Decision 3 / M4):** Provisional `DEFAULT_BLOB_CAP = 8 MiB`, `fetch_unit = 256 KiB` (64 pages). Settle with dedupe ratio, upload throughput, host `vm.max_map_count`, and cold-fault latency at `256 MiB`, `4 GiB`, and `64 GiB` over real S3 + local NVMe (`Issue #229`).
- **Epoll clone reset: eager socket reset + wake vs lazy epoll rescan on epoch bump (M3 S5b):** Settle by measuring clone STW/restore time and wake latency with `1,000` parked epoll descriptors in `rvisor-kernel-fs` + `rvisor-kernel-net`.
- **Zeroing `MADV_WIPEONFORK` memory lazily on clone (M3 Decision 1) & short-count vs restart-record visibility on STW (M3 blocking-wait rule):** Open product/security questions for the owner; current code uses full `RestartRecord` transparent STW restarts (no guest-visible short counts).

---

## Traps

- **Backticks inside double-quoted shell strings (`gh ... --body "..."`, `git commit -m "..."`):** Bash executes backticked tokens as commands, and `x86_64` is a real Linux command (`setarch` alias) that opens an interactive shell and hangs waiting on the terminal forever. Always use `--body-file` or a heredoc with a single-quoted delimiter (`<<'EOF'`).
- **Commands without timeouts hang indefinitely:** Always wrap `gh pr checks --watch`, `gh run watch`, `runsc`, `unshare`, `docker run`, conformance runs, and benchmark runs in `timeout <secs> ...`. In Rust test harnesses spawning `runsc`/`unshare`, enforce per-command timeouts both in the helper shell and via a Rust reader thread + `recv_timeout`, and never call unbounded `read_line` inside `Drop` on a potentially stalled child pipe.
- **Known CI test flakes (do not misattribute to unrelated PRs):**
  - `crates/rvisor-warden/tests/live_snapshot_restore.rs:932` (`live_frames_after_teardown: left 35, right 0`): guest sleeps `300 ms` before exiting; if Phase-2 `frozen.commit_to_store` (holding 35 frozen `ExtentSlice` refs outside STW) exceeds `300 ms` on a slow CI disk, `warden-vcpu-0` tears down and samples `pool.live_frames() == 35` before `frozen` drops. Fix in Next Step 3.
  - `crates/rvisor-kernel-task/tests/f7_threads_futex_and_s3_stw.rs:2354` (`regression_futex_unqueue_vs_concurrent_requeue_stress`: `waiter_unqueues > 0` failed on 4-core CI when 4 requeue threads finished 400 iters before any waiter started). Fixed in PR #237.
  - Unrelated cross-swath CI flakes observed on kernel PRs: `rvisor-infra-membership` (`fenced_cloud_termination_atomic_across_rejoins_and_leader_failover`, 60 ms timeout on 4-core arm64) and `rvisor-infra-registry` (`dedupe_vs_gc_chaos_stress_short_lived_passes`, `passes_committed > 20` on slow x86-64). Always inspect job logs before assuming a kernel regression; re-trigger failed jobs with `gh run rerun <run_id> --failed`.
  - `cargo xtask test rvisor-warden` executes `#[ignore = "benchmark"]` `snapshot_runsc_bench` in debug mode, where unoptimized 16 MiB Full snapshot hashing outlives the guest sleep window; run `snapshot_runsc_bench` only in `--release -- --ignored --nocapture --test-threads=1`.
- **Linux 6.18.58 `PAGEMAP_SCAN` kernel bug:** Passing `vec_len > 512` when `>512` regions match returns all regions in one ioctl while leaving `arg.walk_end` at the 512-entry `PAGEMAP_WALK_SIZE` boundary, causing callers looping on `walk_end < end` to double-count the tail (`1128` vs `820`). Every `PAGEMAP_SCAN` caller MUST cap `vec_len <= 512` (enforced in `rvisor-kernel-table`).
- **Host & environment limits (x86-64 WSL2 Linux `6.18.58.1-microsoft-standard-WSL2`, 16C/32T, 78 GiB RAM):**
  - `/dev/kvm` is nested AMD-V: valid for correctness, NOT realistic bare-metal KVM timings for `rvisor` or `runsc --platform=kvm`.
  - Native `arm64` execution, 128-byte cache lines, arm64 Dekker `SeqCst` fences, and arm64 Linux 6.10+ `UFFD_FEATURE_WP_ASYNC`/`PAGEMAP_SCAN` cannot be verified locally (`CI/Linux (arm64)` covers functional tests on `ubuntu-24.04-arm` without KVM).
  - `runsc release-20261123.2` rejects `--rootless` with `create`/`restore`; unprivileged OCI checkpoint/restore requires `unshare -Urm` with file-redirected stdio (`</dev/null >out 2>err`) so daemonized sentry/gofer processes do not hold parent pipes open.
  - `ExtentPool::new()` (without `with_min_slab_pages(512)`) allocates 1 `memfd` per 4 KiB page and hits `EMFILE` (`errno 24`) at 4 MiB under `ulimit -n = 1024` (and KVM memslot limits); `rvisor-warden` uses 2 MiB slabs (`WARDEN_EXTENT_SLAB_PAGES = 512`).
  - x86-64 `PtracePlatform` has `vcpu_thread_movable == false`: `new_vcpu`, `run`, and `destroy_vcpu` MUST stay on the same OS thread (`warden-vcpu-0`).
- **Recurring review/audit bug classes in kernel crates:**
  - *Lock order & `held_lock_count() == 0`:* Never hold `OrderedLock` (`FsRename`/`DentryRow`/`MountTable`/`AddressSpaceMapping`/`FileContent`) across `Platform` calls, blocking `Host`/blob I/O, `AttrNotifier::notify`, `WaitQueue` wakes, or `Condvar::wait`. Unpin dentries strictly after releasing parent locks.
  - *STW & blocking syscalls:* Persist absolute `Deadline` or phase in `RestartRecord` so STW never resets relative timeouts or re-executes side effects (e.g., `connect(2)`); never put `RDHUP` in `OUT`-only wake masks (half-closed write busy-spin livelock); return `EAGAIN` if `wait_queues` is empty.
  - *VFS eviction & overlay races:* Keep materialized base dentries pinned across `unlink`/`rename` locks; re-check whiteouts under `parent_guard` after cold lookup; consult `FileContentHost::has_dirty_pages` before evicting clean-looking base files (`MAP_SHARED` writes); pass `FileKind` + `nlink` to `on_inode_free_with_thread`; block guest namespace mutations on virtual mounts (`/proc`, `/sys`, `/sys/fs/cgroup`).
  - *Dual-column & dual-arch ABI traps:* Mutate `blocked_mask` only through `TaskTables::set_blocked_mask` (never direct `task_private` field assignment); watch `aarch64` vs `x86_64` ABI differences (`struct stat` 128 B vs 144 B with swapped `st_nlink`/`st_mode`, packed `epoll_event` on x86-64 only, `O_DIRECTORY`/`O_NOFOLLOW` constants, `SA_RESTORER` mandatory on native Linux x86-64 so `spinloop-raw-sigaction` runs only inside rvisor on x86-64).
  - *Shared worktrees & `gh pr merge`:* Never edit another lead's active worktree, and omit `--delete-branch` when merging a branch checked out in any local worktree (`gh pr merge` succeeds remotely then exits 1 failing local branch deletion).

---

## Asked of others

### Waiting on other swaths / orchestrator / owner

- **`platform-arm64` (PR #77, Issue #172):** Land hardened arm64 `SeccompTrapPlatform` (K3) so `rvisor-warden` and `rvisor-kernel-sys` can wire arm64 `--platform=systrap` alongside `PtracePlatform` (today arm64 Gate G1 runs on `PtracePlatform` only).
- **`platform-x86` (PR #217, PR #226):** PR #217 (`8f1ad8a`) is approved by `kernel` and `devex` and only awaits CI completion to merge; K2 ring-0 design/prototype (PR #226) and K5 vDSO will drive our Step 11/12 kernel integration.
- **`storage` (PR #233, PR #232, Issue #160):** Resolve the 2 blocking timeout/`Drop` review items posted on PR #233 (`snapshot_runsc_bench.rs`) so we can merge unprivileged `runsc` 16 MiB checkpoint/restore numbers; optional PR #232 (`rvisor-image` overlay) informs Step 7's `ExtentImageSource` adapter.
- **`network` (PR #191, Issue #13):** PR #183 is merged on `main` (unblocking `#191`); future T8/T9 (`rvisor-kernel-net` TCP snapshot/restore + clone epoll wake) is needed for Step 11.
- **`orchestrator` / `[contract]` PRs:**
  - PR #231 (and upcoming `[contract]` PR in Step 8 for F9 `Exec`/`Pty` control-socket wire frames in `rvisor-protocol`).
  - Owner product/architecture decisions still open in `## Decisions -> Open`: (a) image-local IDs vs raw table images for F2/F4 (currently proceeding with image-local IDs); (b) lazy zeroing of `MADV_WIPEONFORK` memory on clone; (c) strict transparent STW `RestartRecord` vs guest-visible short transfers on blocking syscalls (currently full `RestartRecord`).
- **`devex` (Issue #6, #200, #210):** Already ready (`rvisor-conformance` presets + `rvisor-bench runtime` freestanding probe); once PR #217 merges, `cargo xtask conform run --preset g1-adjacent` and `cargo xtask bench runtime` run live on x86-64 `rvisor-warden`.

### Hardware requests (Issue #229)

1. **Native arm64 Linux — done (issue 252, run at `7e57eda`, 4-vCPU Neoverse-V1, kernel 7.0):** `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` verified on arm64; `spike1` and `signal_lock` raw output in `crates/rvisor-kernel-table/BENCHMARKS.md` and `crates/rvisor-kernel-task/BENCHMARKS.md`. Still open: 128-byte cache lines and >4-core scaling.

Still to request:

2. **Real NVMe Linux x86-64 machine + S3 bucket (4+ vCPUs — available now per #229, ~15 min):**
   - Purpose: Measure `rvisor-warden-snapshot` `LocalDirStore` real NVMe `fsync` pause/commit and `BlobProfile` `WAN_PRELOAD_MAX_GAP_BYTES` (`0` vs `64 KiB`) + `blob_cap` (`2/4/8/16 MiB`) + `fetch_unit` (`64 KiB..1 MiB`) over real S3 RTT (M3 Decision 3 / M4).
   - Needs: Rust toolchain + `S3_*` bucket env vars (once S3-backed `BlobStore` harness is added to `snapshot_delta_bench`).
   - Command (NVMe local baseline ready today): `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`.
3. **Bare-metal x86-64 (and later bare-metal arm64) with non-nested `/dev/kvm` and `runsc` installed (pending quota increase per #229, ~15 min each):**
   - Purpose: Replace nested-WSL2 KVM timings with real bare-metal 3-column (`native | runsc --platform=kvm & systrap | rvisor KvmPlatform & SeccompTrapPlatform`) runtime + 16 MiB snapshot/restore numbers (`crates/rvisor-warden/BENCHMARKS.md`), and measure 64-thread multi-socket scaling for `spike1` and `signal_lock`.
   - Needs: Rust toolchain, `runsc` (`release-20261123.2` or newer), `/dev/kvm` read/write, `unshare -Urm` allowed.
   - Commands: `cargo build --release --bin rvisor-warden && cargo xtask bench runtime --warden-bin target/release/rvisor-warden` and `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1`.
