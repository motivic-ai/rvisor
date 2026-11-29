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

- **PR #215 (`kernel-f2-w2-w5-fs`, head `c0ec7f4`, worktree `kernel-f2-w2-w5-fs`, clean & pushed):**
  - Completes M2 `rvisor-kernel-fs`: `ExtentFs` (F2, image-local IDs, extent + metadata copy-up, whiteouts, F3 `FileContent` `mmap`/`SIGBUS`, eviction), `ProcFs` + `SysFs` (W2), `CgroupFs` (W5, wire-compatible with `rvisor-guest`), plus sticky `FileContentSlot::dirty` in `rvisor-kernel-mm`.
  - Builds & passes locally: `cargo test -p rvisor-kernel-fs` (65/65 debug & `--release`), `cargo test -p rvisor-kernel-mm` (39/39), 20/20 `--release` repeats of `audit_residual_cold_lookup_vs_unlink_rename_no_resurrection_or_leak`, `cargo xtask check` (exit 0).
  - Review: independent auditor verified all 20 findings fixed -> **`VERDICT: PASS`** on `c0ec7f4`.
  - Left: wait for `CI/Linux (arm64)` & `CI/Linux (x86_64)` on `c0ec7f4` (in progress at handover) and squash-merge. Zero unanswered review findings.
- **PR #217 (`platform-x86-gate-g1-warden`, head `8f1ad8a`, authored by `platform-x86`):**
  - Wires x86-64 Gate G1 (`acceptance_r8` + `acceptance_i1`), multi-platform `linux_x86_64_ptrace` (`PtracePlatform`, `SeccompTrapPlatform`, `KvmPlatform`), `SeccompTrapPlatform` as Linux `x86_64` default (`RVISOR_PLATFORM=auto|systrap|kvm|ptrace`), `fixtures/spinloop_raw_sigaction.rs`, `xtask`, and CI.
  - Author-verified locally after merging `#187` (`live_snapshot_restore` 3/3, `rvisor-warden` 19/19, `acceptance_i1` 2/2, `linux_x86_64_ptrace` 12/12, `cargo xtask check` exit 0; not independently re-run locally by kernel lead on `8f1ad8a`).
  - Review: both `devex` (`+1 / APPROVED`) and `kernel` (**APPROVED**) signed off.
  - Left: wait for `CI/Linux (arm64)` & `CI/Linux (x86_64)` on `8f1ad8a` (in progress at handover), merge, and post final verified x86-64 per-platform Gate G1 matrix on Issue `#172`.
- **PR #237 (`kernel-snapshot-hardening`, head `14b1eb7`, worktree `kernel-snapshot-hardening`, clean & pushed):**
  - Post-merge hardening of `rvisor-warden-snapshot` (O(resident) STW capture via 3 read-only `MmManager` queries, lazy restore without `tree.collect_all()`, RAII dirty rollback on aborted `FrozenSnapshot`, cross-sandbox `fork_in_memory` `MAP_SHARED` isolation, `LazyBackedRange` invalidation, `ExtentTree` `MAX_TREE_DEPTH=16`/cycle/height/overflow bounds + interval-map `normalize_updates`, `blob_cap`/`read_blob_slices`/`ChainedTableUpgrade`/`BlobProfile`/`ExposureTracker` bounds, refreshed `BENCHMARKS.md`), `FS_ONLY` check in `rvisor-warden/src/snapshot.rs`, `pool.rs`/`space.rs` unit tests, `TaskTables::sigaltstack` Linux boundary/`SS_ONSTACK` fix (Low #3 from `#167`), and deterministic fix for `rvisor-kernel-task`'s `regression_futex_unqueue_vs_concurrent_requeue_stress` CI flake.
  - Builds & passes locally: `cargo test -p rvisor-kernel-frames -p rvisor-kernel-task -p rvisor-kernel-mm -p rvisor-kernel-sys -p rvisor-warden-snapshot -p rvisor-warden` (168 passed, 0 failed, 1 ignored manual bench), `cargo test --release -p rvisor-warden-snapshot` (18/18), 10/10 futex stress, `cargo xtask check` (exit 0).
  - Left: **needs a fresh independent non-author audit** (prior auditor was cut off mid-review at stop), green `CI/Linux (arm64)` & `CI/Linux (x86_64)` (in progress at handover), and a clean merge of `crates/rvisor-kernel-mm/src/file_mm.rs` after PR #215 merges.
- **PR #233 (`storage-runsc-ckpt-bench`, head `0c1b696`, authored by `storage`):**
  - Adds unprivileged `unshare -Urm` `runsc` 16 MiB checkpoint/restore comparator cells in `crates/rvisor-warden/tests/snapshot_runsc_bench.rs` and `crates/rvisor-warden/BENCHMARKS.md`. CI green on `0c1b696`.
  - Unanswered kernel-lead review findings (2 blocking, posted on `#233`):
    1. Add explicit timeout guards on every `unshare`/`runsc` subprocess and pipe read (`probe_unshare_urm`, `UNSHARE_SH_DRIVER`, `runsc wait`, foreground `runsc restore`, `Drop` `delete -force`).
    2. Fix `UnshareRunscSession::drop` deadlock on stalled/poisoned sessions and orphaned `runsc-sandbox`/`runsc-gofer` daemons via a `poisoned` flag + fresh timeout-bounded `unshare -Urm -- runsc --root=... delete -force <cid>`.
    3. Minor: RAII stop+join guard on watcher thread, compute `r13` deadline before `"P1\n"`, re-measure `BENCHMARKS.md` after edits.
- **Worktree `kernel-m2-sys-vfs-proc` (branch `kernel-m2-sys-vfs-proc`, head `d5581d0`):** Clean, zero commits ahead of `origin/main` (`12ef452`), zero uncommitted edits (worker stopped before editing). Reset to `origin/main` before starting Step 5 below.
- **Worktree `lead-kernel` (branch `lead-kernel`, head `d5581d0`):** Clean, zero local commits ahead of `origin/main`.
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

### Made

- **Extent range refcounts -> `RangeMapVec`:** Settled by `crates/rvisor-kernel-frames/BENCHMARKS.md` (`## Selection Decision`, `cargo bench -p rvisor-kernel-frames --bench range_refcount` on Linux 6.6.87: `32 B` unfragmented 16 MiB vs `17,184 B` `SparseChunked`; `4.5 ns` vs `747.2 ns` fork; `0.20 ns` residency check). Reopen if adversarial single-page fragmentation on multi-GiB extents shows linear-scan degradation.
- **Platform dispatch -> object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId`:** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`## Platform Dispatch Strategy (platform_dispatch)`, commit `bcaa39b`: `+0.797 ns/call` over generics, `1.594 ns` vs `0.797 ns`, negligible vs `µs`-scale traps, preserves Rule H1). Reopen only if ring-0 K2 moves into an inline syscall path where sub-nanosecond dispatch matters.
- **Columnar tables + per-FS `ChainedHashTable` + per-table column padding:** Settled by `crates/rvisor-kernel-table/BENCHMARKS.md` (`## Authoritative Run (Linux 6.18.58, Commit e80c7cd)` -> `### Decisions Settled`, `cargo bench -p rvisor-kernel-table --bench spike1`: columnar beats `Arc<RwLock>` by `76.7×–181.9×` at 32T; pad lock & hot active-pin columns `FileDescription`/`Task` for `15.9×–23.7×` speedup, keep base-image `DentryPin`/`Inode` dense). Reopen on 64-thread multi-socket or 128-byte-cache-line bare-metal arm64 measurements (not yet verified on this host).
- **Table dirty-page tracking -> `MAP_PRIVATE` base + `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (`vec_len <= 512`) with `/proc/self/pagemap` fallback:** Settled by `crates/rvisor-kernel-table/BENCHMARKS.md` (`### Decisions Settled` at `e80c7cd`: zero fault-handler threads, `3.2–39.6 µs` atomic scan+re-arm for 16 MiB on Linux 6.18.58 x86-64). Reopen if arm64 Linux 6.10+ shows regressions in `UFFD_FEATURE_WP_ASYNC` or `PAGEMAP_SCAN` (not yet verified on native arm64 Linux).
- **R6 signal locking -> Option B nested `LockLevel::ThreadGroupSignal (80) -> LockLevel::SignalHandlers (90)` + bitset fast path for standard signals `1..=31`:** Settled by `crates/rvisor-kernel-task/BENCHMARKS.md` (`### Decisions Settled` at `4cee072`: `2.34×–3.37×` faster on shared `CLONE_SIGHAND` at 4–16T, `14.5×` 16T disjoint speedup from bitset fast path, `0.39 ns` 16T lock-free `has_deliverable_signal`). Reopen if arm64 `SeqCst` / acquire-release fence measurements on bare-metal arm64 invert the ranking.
- **R5 VMA lookup -> derived `SortedVec` (`VmaIndex`); F3 reverse map -> `SortedPrunedVec` (`ReverseMap`):** Settled by `crates/rvisor-kernel-mm/BENCHMARKS.md` (`## Selection Decision` for `vma_lookup` at `55b6689`: `3.42–8.78 ns` hot lookup, `1.4×–2.0×` faster & `~45%` smaller than `BTreeMap`; `## Selection Decision` for `rmap_lookup` on `9f2836b`: `2.32 ns` at `N=1`, `55.86 ns` at `N=1024`, `5.5×` faster than `UnsortedVec`, `~50%` smaller than `BTreePrunedMap`). Reopen if real workloads exceed `>4096` VMAs per address space or `>4096` mappers per file with heavy insert/remove churn.
- **2 MiB `ExtentPool` slabs (`with_min_slab_pages(512)`) + contiguous `WarmPageCache` batching (`fetch_unit_pages = 64`):** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`### Benchmark-Driven Decisions & Findings` at `7896fd3`: eliminates `EMFILE` & KVM memslot exhaustion — 8 FDs vs 4,096 for 16 MiB — and speeds up warm 16 MiB restore `1.63×` on `Ptrace` and `1.15×` on `KVM` / `1.34×` faster than cold lazy). Reopen if slab fragmentation wastes excessive host RSS on sub-2 MiB sandboxes.
- **Persistent CoW `ExtentTree` + `parent_manifest` inline outside `IndexEnvelope::refs` + false-dirt filtering + `BlobProfile`:** Settled by `crates/rvisor-warden-snapshot/BENCHMARKS.md` (`## Decisions Settled by Measurement`, `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`: false-dirt filtering cuts delta write amplification from `1.250×–1.272×` to `1.000×–1.018×`; `BlobProfile` collapses 256 strided reads to `1` read; Issue `#100` parent-independent GC verified in `live_snapshot_restore.rs`). Reopen if real WAN S3 RTT favors larger `WAN_PRELOAD_MAX_GAP_BYTES` or different `blob_cap` / `fetch_unit_pages`.
- **ExtentFS base image interface -> `ExtentImageSource` trait with image-local IDs (interim default):** Implemented in PR #215 (keeps `rvisor-kernel-fs` free of `rvisor-image`/`rvisor-blob` deps per Rule 1). Reopen only if owner selects raw table-image storage instead of image-local IDs.
- **Anonymous demand-zero faults -> fault-around (`MmConfig::fault_around_pages = 16`, growing to `fault_around_max_pages = 512` along contiguous backing), not eager `mmap` installation (Issue #200):** Settled by `crates/rvisor-kernel-mm/BENCHMARKS.md` (`fault_path` at `5f0dd13`: systrap `30–217 -> 4.2–6.9 µs/page` vs eager `2.9–5.5` in the same loaded runs; runtime scoreboard page fault median `26.38 -> 4.00 µs`; isolated faults back 16 pages instead of the whole VMA; against eager (`fault_path` at `95d7d43`, all windows in one invocation): eager is the faster dense first touch on systrap (2.2–2.8 vs 2.7–3.9 µs/page, two runs of three separate), but a Full capture of 64 touched pages in 16 MiB scans 4097 pages against 1025 and takes 16.6–33.2 ms against 4.4–9.3 ms (no overlap), a cost that grows with reserved, not touched, memory. Memory left committed by capture is no longer a difference: `CaptureOptions::discard_zero_pages` (default on) returns never-written pages of private anonymous VMAs created since the last restore (960 of 1025 pages for `16/512`); its time cost did not separate from the spread at `95d7d43`). Measured on one loaded x86-64 WSL2 host with nested KVM. Reopen if capture can skip never-written pages without reading them (`SEEK_DATA`/`SEEK_HOLE` through a `Host` contract change), or if bare-metal numbers rank the windows differently.

### Open

- **Task model (G1 Decision 2): host OS thread per guest thread vs green threads:** Currently interim 1 host thread per guest thread behind R4's narrow `WaitTable` interface. Settle with a benchmark in `crates/rvisor-kernel-task/benches/` measuring wake latency, quiescence cost per syscall, and RSS per parked thread at `1`, `64`, and `10,000` guest threads (and note K2 ring-0 arrangement `(b)` would force green threads by construction).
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

Nothing requested yet; the next kernel lead should request these three targeted runs on a `[to:orchestrator]` hardware issue once ready (exact commands from a clean checkout of `main` or the named branch, zero credentials/hostnames):

1. **Native arm64 Linux (4+ vCPUs, kernel `>= 6.10`, `userfaultfd` enabled, no KVM needed — available now per #229, ~10 min):**
   - Purpose: Verify arm64 `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (`vec_len <= 512`), 128-byte-cache-line/weak-memory Spike 1 table padding, and arm64 `SeqCst` Dekker signal-lock timings (`rvisor-kernel-table`, `rvisor-kernel-task`).
   - Needs: Rust toolchain from `rust-toolchain.toml`.
   - Commands: `cargo test --release -p rvisor-kernel-table --test persistence_s2`, `cargo bench -p rvisor-kernel-table --bench spike1`, `cargo bench -p rvisor-kernel-task --bench signal_lock`.
2. **Real NVMe Linux x86-64 machine + S3 bucket (4+ vCPUs — available now per #229, ~15 min):**
   - Purpose: Measure `rvisor-warden-snapshot` `LocalDirStore` real NVMe `fsync` pause/commit and `BlobProfile` `WAN_PRELOAD_MAX_GAP_BYTES` (`0` vs `64 KiB`) + `blob_cap` (`2/4/8/16 MiB`) + `fetch_unit` (`64 KiB..1 MiB`) over real S3 RTT (M3 Decision 3 / M4).
   - Needs: Rust toolchain + `S3_*` bucket env vars (once S3-backed `BlobStore` harness is added to `snapshot_delta_bench`).
   - Command (NVMe local baseline ready today): `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`.
3. **Bare-metal x86-64 (and later bare-metal arm64) with non-nested `/dev/kvm` and `runsc` installed (pending quota increase per #229, ~15 min each):**
   - Purpose: Replace nested-WSL2 KVM timings with real bare-metal 3-column (`native | runsc --platform=kvm & systrap | rvisor KvmPlatform & SeccompTrapPlatform`) runtime + 16 MiB snapshot/restore numbers (`crates/rvisor-warden/BENCHMARKS.md`), and measure 64-thread multi-socket scaling for `spike1` and `signal_lock`.
   - Needs: Rust toolchain, `runsc` (`release-20261123.2` or newer), `/dev/kvm` read/write, `unshare -Urm` allowed.
   - Commands: `cargo build --release --bin rvisor-warden && cargo xtask bench runtime --warden-bin target/release/rvisor-warden` and `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1`.
