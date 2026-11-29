# Kernel Swath Roadmap for Handover

Owns: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`, `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`.
Baseline `origin/main` at handover: `12ef452`.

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
- **Docs (`docs/swaths/kernel.md`, PR #220):** Up to date through `#187`.

---

## In flight

- **PR #215 (`kernel-f2-w2-w5-fs`, head `c0ec7f4`, worktree `/home/jackie/proj/rvisor-worktrees/kernel-f2-w2-w5-fs`, clean & pushed):**
  - Completes M2 `rvisor-kernel-fs`: `ExtentFs` (F2, image-local IDs, extent + metadata copy-up, whiteouts, F3 `FileContent` `mmap`/`SIGBUS`, eviction), `ProcFs` + `SysFs` (W2), `CgroupFs` (W5, wire-compatible with `rvisor-guest`), plus sticky `FileContentSlot::dirty` in `rvisor-kernel-mm`.
  - Builds & passes locally: `cargo test -p rvisor-kernel-fs` (65/65 debug & `--release`), `cargo test -p rvisor-kernel-mm` (39/39), 20/20 `--release` repeats of `audit_residual_cold_lookup_vs_unlink_rename_no_resurrection_or_leak`, `cargo xtask check` (exit 0).
  - Review: independent auditor verified all 20 findings fixed -> **`VERDICT: PASS`** on `c0ec7f4`.
  - Left: wait for `CI/Linux (arm64)` & `CI/Linux (x86_64)` on `c0ec7f4` (in progress at handover) and squash-merge. Zero unanswered review findings.
- **PR #217 (`platform-x86-gate-g1-warden`, head `8f1ad8a`, authored by `platform-x86`):**
  - Wires x86-64 Gate G1 (`acceptance_r8` + `acceptance_i1`), multi-platform `linux_x86_64_ptrace` (`PtracePlatform`, `SeccompTrapPlatform`, `KvmPlatform`), `SeccompTrapPlatform` as Linux `x86_64` default (`RVISOR_PLATFORM=auto|systrap|kvm|ptrace`), `fixtures/spinloop_raw_sigaction.rs`, `xtask`, and CI.
  - Author-verified locally after merging `#187` (`live_snapshot_restore` 3/3, `rvisor-warden` 19/19, `acceptance_i1` 2/2, `linux_x86_64_ptrace` 12/12, `cargo xtask check` exit 0; not independently re-run locally by kernel lead on `8f1ad8a`).
  - Review: both `devex` (`+1 / APPROVED`) and `kernel` (**APPROVED**) signed off.
  - Left: wait for `CI/Linux (arm64)` & `CI/Linux (x86_64)` on `8f1ad8a` (in progress at handover), merge, and post final verified x86-64 per-platform Gate G1 matrix on Issue `#172`.
- **PR #237 (`kernel-snapshot-hardening`, head `14b1eb7`, worktree `/home/jackie/proj/rvisor-worktrees/kernel-snapshot-hardening`, clean & pushed):**
  - Post-merge hardening of `rvisor-warden-snapshot` (O(resident) STW capture via 3 read-only `MmManager` queries, lazy restore without `tree.collect_all()`, RAII dirty rollback on aborted `FrozenSnapshot`, cross-sandbox `fork_in_memory` `MAP_SHARED` isolation, `LazyBackedRange` invalidation, `ExtentTree` `MAX_TREE_DEPTH=16`/cycle/height/overflow bounds + interval-map `normalize_updates`, `blob_cap`/`read_blob_slices`/`ChainedTableUpgrade`/`BlobProfile`/`ExposureTracker` bounds, refreshed `BENCHMARKS.md`), `FS_ONLY` check in `rvisor-warden/src/snapshot.rs`, `pool.rs`/`space.rs` unit tests, `TaskTables::sigaltstack` Linux boundary/`SS_ONSTACK` fix (Low #3 from `#167`), and deterministic fix for `rvisor-kernel-task`'s `regression_futex_unqueue_vs_concurrent_requeue_stress` CI flake.
  - Builds & passes locally: `cargo test -p rvisor-kernel-frames -p rvisor-kernel-task -p rvisor-kernel-mm -p rvisor-kernel-sys -p rvisor-warden-snapshot -p rvisor-warden` (168 passed, 0 failed, 1 ignored manual bench), `cargo test --release -p rvisor-warden-snapshot` (18/18), 10/10 futex stress, `cargo xtask check` (exit 0).
  - Left: **needs a fresh independent non-author audit** (prior auditor was cut off mid-review at stop), green `CI/Linux (arm64)` & `CI/Linux (x86_64)` (in progress at handover), and a clean merge of `crates/rvisor-kernel-mm/src/file_mm.rs` after PR #215 merges.
- **PR #233 (`storage-runsc-ckpt-bench`, head `0c1b696`, authored by `storage`):**
  - Adds unprivileged `unshare -Urm` `runsc` 16 MiB checkpoint/restore comparator cells in `crates/rvisor-warden/tests/snapshot_runsc_bench.rs` and `crates/rvisor-warden/BENCHMARKS.md`. CI green on `0c1b696`.
  - Unanswered kernel-lead review findings (2 blocking, posted on `#233`):
    1. Add explicit timeout guards on every `unshare`/`runsc` subprocess and pipe read (`probe_unshare_urm`, `UNSHARE_SH_DRIVER`, `runsc wait`, foreground `runsc restore`, `Drop` `delete -force`).
    2. Fix `UnshareRunscSession::drop` deadlock on stalled/poisoned sessions and orphaned `runsc-sandbox`/`runsc-gofer` daemons via a `poisoned` flag + fresh timeout-bounded `unshare -Urm -- runsc --root=... delete -force <cid>`.
    3. Minor: RAII stop+join guard on watcher thread, compute `r13` deadline before `"P1\n"`, re-measure `BENCHMARKS.md` after edits.
- **Worktree `/home/jackie/proj/rvisor-worktrees/kernel-m2-sys-vfs-proc` (branch `kernel-m2-sys-vfs-proc`, head `d5581d0`):** Clean, zero commits ahead of `origin/main` (`12ef452`), zero uncommitted edits (worker stopped before editing). Reset to `origin/main` before starting Step 5 below.
- **Worktree `/home/jackie/proj/rvisor-worktrees/lead-kernel` (branch `lead-kernel`, head `d5581d0`):** Clean, zero local commits ahead of `origin/main`.
- **WIP summary:** Zero dirty or unpushed worktrees existed in the kernel swath at stop time.

---

## Next steps, in order

1. **Merge PR #215 (`kernel-f2-w2-w5-fs`) and PR #217 (`platform-x86-gate-g1-warden`) and capture x86-64 3-column runtime baseline**
   - Crates/files: PR #215 (`rvisor-kernel-fs`, `rvisor-kernel-mm`); PR #217 (`rvisor-warden`, `rvisor-kernel-sys`, `rvisor-conformance`, `xtask`, `fixtures`, `.github/workflows/ci.yml`); Issue `#172`.
   - Done when: Both PRs are merged after CI turns green; `cargo test -p rvisor-warden --test acceptance_r8` exits 0 (`4 passed`); `cargo xtask linux-test rvisor-conformance acceptance_i1 --nocapture` exits 0 (`2 passed`); `cargo build --release --bin rvisor-warden && timeout 180 cargo xtask bench runtime --warden-bin target/release/rvisor-warden` exits 0 with all 4 rows (`Start-up`, `Syscall`, `Page fault`, `Host PSS`) measured in the `rvisor` column; verified x86-64 Gate G1 matrix posted on Issue `#172`.
   - Depends on: CI completion on PR #215 (`c0ec7f4`) and PR #217 (`8f1ad8a`).
   - Size: **small**.

2. **Audit & merge PR #237 (`kernel-snapshot-hardening`) and re-review/merge PR #233 (`storage-runsc-ckpt-bench`)**
   - Crates/files: PR #237 (`rvisor-warden-snapshot`, `rvisor-warden/src/snapshot.rs`, `rvisor-kernel-mm/src/{space,file_mm}.rs`, `rvisor-kernel-frames/src/pool.rs`, `rvisor-kernel-task`); PR #233 (`rvisor-warden/tests/snapshot_runsc_bench.rs`, `rvisor-warden/BENCHMARKS.md`).
   - Done when: Fresh non-author audit gives `VERDICT: PASS` on PR #237 + clean merge with PR #215's `file_mm.rs` + green CI + merged (`cargo test -p rvisor-warden-snapshot` -> `18 passed`); PR #233's 2 blocking timeout/`Drop` findings are fixed, re-audited `VERDICT: PASS`, green CI, and merged (`cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` -> `1 passed`).
   - Depends on: Step 1 (for `file_mm.rs` merge order); `storage` lead pushing PR #233 fixes.
   - Size: **small**.

3. **Add `--platform=auto|systrap|kvm|ptrace` CLI flag and fix `live_snapshot_restore` Phase-2 teardown race in `rvisor-warden`**
   - Crates/files: `crates/rvisor-warden/src/{cli.rs,direct.rs,control.rs,runtime.rs,snapshot.rs}`, `crates/rvisor-warden/tests/{warden_cli_and_control.rs,live_snapshot_restore.rs}`.
   - Done when: `cargo test -p rvisor-warden` exits 0 (including CLI tests for `--platform={auto,systrap,kvm,ptrace}` in both `--run` and `--control-socket` modes) AND `for i in $(seq 1 10); do cargo test -p rvisor-warden --test live_snapshot_restore || exit 1; done` exits 0 (`30/30 passed`) with `warden-vcpu-0` synchronizing against in-flight Phase-2 `FrozenSnapshot` holds before sampling `live_frames_after_teardown`.
   - Depends on: Step 1 (PR #217 merged).
   - Size: **small**.

4. **Benchmark and implement eager sparse anonymous `mmap` installation in `rvisor-kernel-mm` (Issue #200)**
   - Crates/files: `crates/rvisor-kernel-mm/src/space.rs`, `crates/rvisor-kernel-mm/BENCHMARKS.md`, `crates/rvisor-warden/BENCHMARKS.md`.
   - Done when: `cargo test -p rvisor-kernel-mm -p rvisor-warden` exits 0, `cargo xtask check` exits 0, and `timeout 180 cargo xtask bench runtime --warden-bin target/release/rvisor-warden` records `rvisor` (`SeccompTrapPlatform`) anonymous 4 KiB page-fault latency dropping toward `~2 µs/page` (matching `platform-x86`'s `1.979 µs/page` measurement in `#200`) while untouched `mmap` pages remain uncommitted in sparse `memfd` (`Host PSS` unchanged).
   - Depends on: Step 1 (PR #217 merged).
   - Size: **small**.

5. **Implement M2 Wave 1 syscalls in `rvisor-kernel-sys` (VFS, file I/O, file-backed `mmap`, `madvise`, `futex`, signals, system/process queries)**
   - Crates/files: `crates/rvisor-kernel-sys/src/sys/*.rs` (Rule 6: one file per syscall — `pipe2`/`pipe`, `dup`/`dup2`/`dup3`, `lseek`, `pread64`/`pwrite64`, `readv`, `fstat`/`newfstatat`/`stat`/`lstat`/`statx` with exact 128 B arm64 & 144 B x86-64 `struct stat`, `getdents64`, `getcwd`/`chdir`/`fchdir`, `mkdirat`/`unlinkat`/`renameat2`/`symlinkat`/`readlinkat`/`linkat` + x86-64 legacy wrappers, `fchmodat`/`ftruncate`/`umask`/`faccessat`, `eventfd2`, file-backed `mmap` in `mmap.rs`, `madvise`, `futex`, `set_robust_list`/`get_robust_list`, `tkill`/`tgkill`/`kill`, `rt_sigpending`/`rt_sigsuspend`, `sched_yield`, `getrandom`, `uname`, `prlimit64`, `prctl`, `getpgid`/`setpgid`/`getsid`/`setsid`), `crates/rvisor-kernel-sys/tests/m2_vfs_futex_syscalls.rs` (plus `MmManager::madvise_dontneed` in `rvisor-kernel-mm/src/space.rs` if needed).
   - Done when: `cargo test -p rvisor-kernel-sys` and `cargo xtask check` exit 0 with dual-arch (`Arm64` + `X86_64`) tests for every added syscall passing, AND `timeout 180 cargo xtask conform run --preset g1-adjacent --runners native,rvisor --warden-bin target/release/rvisor-warden` produces a reproducible Tier-0 pass matrix (Issue `#6`).
   - Depends on: Step 1 (PR #217 for x86-64 warden; PR #183 already merged on `main`).
   - Size: **large** (recommended split into 2 medium PRs: 5a VFS/file-I/O/file-`mmap`/`madvise`; 5b `futex`/robust-list/signals/`prlimit64`/`uname`/`getrandom`/`prctl`/pgid-sid).

6. **Implement M2 F10/F7 process & thread lifecycle syscalls (`clone`, `fork`/`vfork`, `wait4`, static `execve`) and multi-vCPU task spawning in `rvisor-warden`**
   - Crates/files: `crates/rvisor-kernel-sys/src/sys/{clone.rs,clone3.rs,fork.rs,vfork.rs,wait4.rs,execve.rs}`, `crates/rvisor-kernel-sys/src/runloop.rs`, `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden/tests/m2_busybox_acceptance.rs`.
   - Done when: `cargo test -p rvisor-kernel-sys -p rvisor-warden` exits 0, including an end-to-end test booting static musl `busybox` running `sh -c 'sleep 1; echo ok'` through `rvisor-warden` exiting 0 with stdout `"ok\n"` and `live_frames_after_teardown == 0`.
   - Depends on: Step 5.
   - Size: **large**.

7. **Wire M2 VFS root (`ExtentFs` + `rvisor-image::ImageReader` adapter, `TmpFs`, `DevFs`, `ProcFs`, `SysFs`, `CgroupFs`, `/run/rvisor`) into `rvisor-warden`**
   - Crates/files: `crates/rvisor-warden/Cargo.toml`, `crates/rvisor-warden/src/{fs_mount.rs,runtime.rs,image.rs}`, `crates/rvisor-warden/tests/m2_rootfs_boot.rs`.
   - Done when: `cargo test -p rvisor-warden --test m2_rootfs_boot` exits 0 — booting a sandbox with an `rvisor-image`-backed `ExtentFs` root + `/proc`, `/sys`, `/sys/fs/cgroup`, `/dev`, `/tmp`, `/run/rvisor`, verifying guest reads of `/proc/self/stat`, `/sys/devices/system/cpu/online`, `/sys/fs/cgroup/memory.max`, `/run/rvisor/job_id`, and proving a 4 KiB write inside a 100 MiB base file copies up one extent.
   - Depends on: Step 1 (PR #215 merged), Step 6; `rvisor-image` on `main` (optional zero-copy overlay PR #232).
   - Size: **medium**.

8. **Implement M2 F5 dynamic ELF64 (`PT_INTERP` loader) and F9 exec/PTY attach over `rvisor-warden-control`**
   - Crates/files: `crates/rvisor-kernel-sys/src/elf.rs`, `crates/rvisor-kernel-sys/src/sys/execve.rs`, `crates/rvisor-warden-control/src/*.rs`, `crates/rvisor-warden/src/control.rs` (plus a `[contract]` PR in `rvisor-protocol` for `Exec`/`Pty` control frames).
   - Done when: `cargo test -p rvisor-kernel-sys -p rvisor-warden-control -p rvisor-warden` exits 0, including dynamic `PT_INTERP` ELF execution and running `bash -lc 'ls /; cat /etc/os-release'` interactively over a PTY inside an ingested `ubuntu-slim` rootfs (M2 demo).
   - Depends on: Step 7; `[contract]` PR for exec/PTY wire frames.
   - Size: **large**.

9. **Drive gVisor conformance tiers (`g1-adjacent` -> `vfs-proc` -> `threads-readiness-pty`) and 3-column `rvisor-bench` (W3/W4, Issue #6)**
   - Crates/files: `crates/rvisor-kernel-sys/src/sys/*.rs` (one file per missing syscall), `crates/rvisor-warden/BENCHMARKS.md`.
   - Done when: `timeout 300 cargo xtask conform run --preset g1-adjacent --runners native,runsc,rvisor --warden-bin target/release/rvisor-warden` (then `--preset vfs-proc`, `--preset threads-readiness-pty`) exits 0 and 3-column pass rates are recorded alongside `native` and `runsc`.
   - Depends on: Steps 5–8.
   - Size: **medium** per tier (parallelizable one syscall per file).

10. **Wire M3 S6/S8/S9 control-socket snapshot/restore/clone, `/run/rvisor` knobs, background passes, and X1/X2/X3 audits**
    - Crates/files: `crates/rvisor-warden/src/{control.rs,runtime.rs,snapshot.rs}`, `crates/rvisor-warden-control/src/*.rs`, `crates/rvisor-warden-guestfs/src/*.rs`, `crates/rvisor-warden-snapshot/src/{schema.rs,capture.rs,restore.rs}`.
    - Done when: `cargo test -p rvisor-warden -p rvisor-warden-snapshot -p rvisor-warden-guestfs` exits 0 covering `StartFromManifest` (`Resume`/`Clone`), live `Snapshot`, `PassScheduler` timed passes under exposure bound, `/run/rvisor/{events,snapshot,fork}` transaction files, per-table schema round-trips (X1), host-resource rebuild hooks (X2), and blocking-syscall restart record audits (X3); M3 demos 1–5 measured against `runsc` checkpoint/restore.
    - Depends on: Steps 2, 8; `rvisor-protocol` snapshot/restore control messages (PR #117/#231).
    - Size: **large**.

11. **M6 network + M7 fast-platform kernel seams (arm64 `SeccompTrapPlatform`, bulk-mapped warm restore, `rvisor-kernel-net` + clone reset, vDSO K5)**
    - Crates/files: `crates/rvisor-warden/src/{runtime.rs,snapshot.rs}`, `crates/rvisor-warden-snapshot/src/restore.rs`, `crates/rvisor-kernel-mm/src/{file_mm.rs,space.rs}`, `crates/rvisor-kernel-sys/src/elf.rs`.
    - Done when: arm64 `SeccompTrapPlatform` is wired in `rvisor-warden`/`rvisor-kernel-sys` after PR #77 merges; `rvisor-warden` attaches `rvisor-kernel-net` (`RunLoopServices`) and resets established TCP + wakes parked `epoll_wait` on clone; bulk-mapping contiguous preloaded `WarmPageCache` extents cuts 16 MiB post-restore verify from `~90 ms` toward `runsc`'s `~37 ms`; vDSO time/clone-gen page (K5) wired once platform exports it.
    - Depends on: Steps 8–10; `platform-arm64` PR #77; `network` T8/T9; `platform` K2/K5.
    - Size: **large**.

12. **M8 live warden blue-green upgrade (U1–U4), M4 pager pin-set / mapping-budget integration (P4–P5), and G1 Decision 2 task-model spike**
    - Crates/files: `crates/rvisor-warden/src/{control.rs,runtime.rs,snapshot.rs}`, `crates/rvisor-warden-snapshot/src/{schema.rs,capture.rs,restore.rs}`, `crates/rvisor-kernel-task/benches/`.
    - Done when: Blue-green warden handover (memfd table/extent/FD transfer + strict single-commit rule + crash injection at every phase) and multi-version schema-upgrade corpus pass in `rvisor-warden`/`rvisor-warden-snapshot`; pager restart pin-set re-declaration passes under cache budget; task-model benchmark (host OS threads vs green threads at 1 / 64 / 10k parked guest threads) is committed in `crates/rvisor-kernel-task/BENCHMARKS.md`.
    - Depends on: Steps 10–11; `storage` P2/P5; `control` U5–U7.
    - Size: **large**.

---

## Decisions

*(Writing next...)*
