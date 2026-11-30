# Kernel Swath Roadmap (Phase 2)

Owns: `rvisor-kernel-table`, `rvisor-kernel-frames`, `rvisor-kernel-task`, `rvisor-kernel-mm`, `rvisor-kernel-fs`, `rvisor-kernel-sys`, `rvisor-warden`, `rvisor-warden-control`, `rvisor-warden-guestfs`, `rvisor-warden-snapshot`.
Baseline `origin/main` for this refresh: `0b9d1242` (2026-11-30; aligned with `#792` and the 2026-11-30 architecture updates in `design-notes/{contracts,milestones,README}.md`).

---

## State on `main`

- **R1 + S2 (`rvisor-kernel-table`, PR #61, #127, #344):** Columnar `Table<K>`, 64-bit generation-parity `Handle<K>`, `Plain`/`define_plain!`, 4 column kinds, 3 guard forms, `RowLock`/`GlobalLock`/`ShardedLock` + `LockLevel` order checker, `QuiescenceDomain`, `SparseRadixArray`, `AtomicCellMap`, `ChainedHashTable`, `DeferredPool`/`DeferredList`, lazy zero-fill of new table chunks (#344), `RVTB0001` table dump/restore, `MAP_PRIVATE` base mapping, `PAGEMAP_SCAN` (`vec_len <= 512`), `/proc/self/pagemap` fallback, `UFFD_FEATURE_WP_ASYNC` incremental dirty tracking (verified on Linux 6.18.58 x86-64 and native arm64 Linux 7.0, #252).
- **R2 (`rvisor-kernel-frames`, PR #35, #187):** `ExtentPool` over `Host` (`with_min_slab_pages(512)` 2 MiB slabs), `RangeRefCounts` (`RangeMapVec`), `SeqCst` software `DirtyPageSet` + `mark_slice_dirty`, non-faulting guest load/CAS/copy primitives.
- **R4 + R6 + F7 + F10 + S3 + S5 (`rvisor-kernel-task`, PR #78, #112, #164, #187, #237, #591, #697):** Task/thread-group tables, ownership word, `RestartRecord`, Host clocks + absolute-deadline sleep, intrusive `WaitTable` (`Interruptible`/`Short`), signal queues/masks/nested `SignalHandlers`, multi-thread groups, futex (`FUTEX_WAIT`/`WAKE`/`CMP_REQUEUE`/robust list), process tree/reaping, two-phase `StopTheWorldCoordinator` (#150), `ClockRebase`, lock-free O(1) `advance_sandbox_epoch_past`/`sync_sandbox_epoch`, G1 Decision 2 task-model benchmark (#591), and `RVPT0001` multi-process/multi-thread `TaskTables` snapshot capture/restore (#697).
- **R5 + F3 (`rvisor-kernel-mm`, PR #76, #118, #187, #332, #498, #579):** Address spaces, `SortedVec` `VmaIndex`, Rule H2 layout + immutable trampoline page, imprecise `Access::UNKNOWN` CoW faults, anonymous fault-around `16/512` + `CaptureOptions::discard_zero_pages` (#332), `brk`, anonymous `mmap`/`munmap`/`mprotect`, F3 `FileContent` + `SortedPrunedVec` `ReverseMap` + `SIGBUS` vs `SIGSEGV` delivery (#579) + `copy_out` unshared WP exec page faulting (#498, part of #360) + `write_protect_address_space` + `mark_slice_dirty`.
- **M2 VFS + IPC + Locks + Snapshot (`rvisor-kernel-fs`, PR #115, #128, #148, #215, #279, #335, #372, #375, #376, #378, #551, #590, #593, #639, #643, #680):** Per-FS columnar VFS core, lock-free path walk + seqlock validation, mount table, open file descriptions, `FdTable`, `AttrFileStore` (`show`/`store`/`notify`), pipes (`F11`), FIFOs/`mknodat` (#376), PTY + line discipline (`F6`), `EpollRegistry`/`poll_fds`/`select_fds`/`EventFd` (`F8`, lazy clone epoch rescan settled by #639), `TmpFs` (promoted to `FileContent` on `mmap`, #378), `DevFs` (`W1`) + GPU character-device seams (#279, #335, #375, #593/#452), `ExtentFs` (`F2`) with direct unmodified blob reads (#551), `ProcFs` (`W2`, including `/proc/<pid>/task/<tid>/comm` #643 and arm64 `AT_HWCAP` `/proc/cpuinfo` #590), `SysFs`, `CgroupFs` (`W5`), `fcntl` record/OFD locks + `flock` (#372), and `RVFS0001` VFS snapshot capture/restore (#680).
- **Syscalls + Dual-Arch Runtime (`rvisor-kernel-sys`, PR #49, #104, #167, #183, #404, #466, #573, #579, #590):** Build-time dual-arch dispatch tables (`163` syscalls on x86-64, `136` on arm64 at `b6310933`), static ELF64 loader, `execveat` + `#!` scripts (#404), wait flags + `RLIMIT_DATA` + `noexec` (#573), x86-64 full XSAVE across signal handlers (#466), arm64 `AT_HWCAP`/`AT_HWCAP2` (#590), Rule H2 `rt_sigreturn` + syscall restart, `RunLoopServices`, live arm64 & x86-64 tests.
- **Control (`rvisor-warden-control`, PR #25, #44, #117, #396):** Listening Unix socket `WardenControlServer`, wire handshake, spec-only `StartColdBoot`, `StartFromManifest`, `Snapshot`, bounded framing, atomic `ExitJournal`, monotonic `LeaseFence` + `RenewLease`, console attach/output path through API/worker (#396).
- **Guest interface (`rvisor-warden-guestfs`, PR #143):** `/run/rvisor` attribute files (`events`, `maintenance`, `hold`, `signal`, `meta/*`, `snapshot`, `fork`, `lifetime`) over F1 `AttrFileStore`.
- **Snapshot & M8 Handover (`rvisor-warden-snapshot`, PR #187, #467, #622, #660, #671, #682, #785):** Full/Delta STW snapshot engine, persistent CoW `ExtentTree` (Issue #100 parent-independent GC), false-dirt filtering, `BlobProfile` + contiguous `WarmPageCache`, post-restore warm bulk-mapping (`RestoreOptions::bulk_map_preloaded = true`, #622), `RestoreMode::{Resume, Clone}`, `SchemaRegistry`, `PassScheduler`, snapshot fidelity (#467: signal state, stop-mode snapshots stay stopped, truthful captured parts, private file pages point-in-time), manifest `guest_cpu` compatibility & arm64 PAC capture guard (#682, part of #457), S3 + NVMe parameter sweep harness (#660), and M8 live blue-green handover `RVHO` (#671: `SCM_RIGHTS` transfer, single-commit protocol, crash injection, schema-upgrade corpus; pre-commit orphan race at `GreenAfterReadyBeforeCommit` fixed in `#785`, Closes #780).
- **Warden (`rvisor-warden`, PR #163, #187, #217, #265, #269, #273, #276, #299, #551, #582, #612, #633, #640, #673, #715):** Direct (`--run`, `--rootfs`, `--nic-socket`) and control-socket modes (`--control-socket`, `--blob-dir`, `--pager-socket`, `--exit-journal`), `SeccompTrapPlatform` default on both x86-64 and arm64 (#217, #254, #269, #322, #323), KVM x86-64 AVX/AVX2/AVX-512 XSAVE pass-through (#715), RVIM image mounted as `/` via `ExtentFs` (#273, #551) and booted through the worker pager with working-set prefetch (#582), `NetSubsystem` + optional switch NIC attached in the warden (#265), live snapshot vs task exit race fix (#612), multi-threaded Rust `std` workload test (#633), M3 Decision 2 idle warden pool vs fresh spawn benchmark (#640), and M4 pager pin-set re-declaration + per-sandbox mapping budget (#673).
- **Docs (`docs/swaths/kernel.md`):** Refreshed alongside this roadmap at `a5f2e658`.

---

## Backlog Drain Gate (Priority 0 — Before Any New Phase 2 Implementation)

Per `#792` (owner direction), all open kernel PRs drain oldest-first through CI, review, and Trunk Merge Queue before any new Phase 2 implementation PR starts:

### Already Queued / Testing in Trunk Merge Queue
- **PR #500** (`kernel-shell-bench`): Three-column `native | runsc | rvisor` stock Ubuntu `bash -i` start-up-to-prompt benchmark (`crates/rvisor-warden/tests/shell_runsc_bench.rs` + `BENCHMARKS.md`).

### Remaining Open Kernel PRs (Oldest First)
1. **PR #422** (`kernel-console-tty`): `rvisor-warden --tty` guest pty console, controlling terminal, and job control.
2. **PR #430** (`kernel-ubuntu-userland`): Stock `ubuntu:24.04` userland under the warden (dynamic init boot, `MAP_DENYWRITE` on arm64 #423, `pselect6`/`select`, `/proc/self` + `/dev/fd` fixes).
3. **PR #470** (`kernel-conform-proc`): Conformance (`capget`/`capset`, CPU-time clocks, `rusage`, `setitimer`, `/proc/<pid>/fd` links & `fdinfo`, `/proc/self/maps`).
4. **PR #601** (`kernel-vfs-startup-bench`): VFS start-up cost benchmark and packed per-chunk table slabs.
5. **PR #623** (`kernel-fs-debts`): VFS & snapshot review debts (lock guard, `O_PATH` FIFO `fstat`, `unlink(".")`, STW FIFO open, restored `job_id`).
6. **PR #652** (`kernel-step8-guestfs-passes`): Wire `/run/rvisor` snapshot transactions, `PassScheduler` background passes, and X1/X2/X3 audits.
7. **PR #721** (`kernel-file-fault-around`): Resident file fault-around in `handle_file_fault` + fork+exec benchmark (evicted from Trunk on `KernelConfig.guest_cpu` field added by `#590`; 1-line merge fix).

---

## Phase 2 Roadmap (Next Steps, in Order After Backlog Drains)

1. **Complete `rvisor shell` in control-socket mode and terminal follow-ups (`#694`, `#554`, `#356`, `#391`).**
   - Thread `ColdBootSpec::tty` (after `#409`) through `ResolvedColdBoot` (`crates/rvisor-warden/src/image.rs`) and `control.rs` into `SandboxFsConfig::with_tty`, and handle `WardenControlMessage::ConsoleResize { rows, cols }` via `resize_tty` (`#694`).
   - Land terminal/session follow-ups from `#422`'s review (`#554`): `session_clear_tty`, `kill_orphaned_pgrp`, `TIOCGPTPEER`/`TIOCSTI`/`TIOCVHANGUP`.
   - Re-run `shell_runsc_bench` on `main` (including an RVIM image-root row alongside `--rootfs`) and record in `crates/rvisor-warden/BENCHMARKS.md`.
   - Done when: `rvisor shell --image ubuntu` reaches an interactive PTY prompt with window resize and job control end-to-end, `cargo test -p rvisor-warden` covers control-socket PTY + resize, and `#694`, `#554`, `#391` are closed.

2. **Cross-swath kernel seams for Storage (M9), Network (M8), Platform (x86-64 CPU baseline), GPU (M10), and Data (`#719`, `#800`, `#809`, `#636`, `#448`, `#478`, `#300`).**
   - **Platform x86-64 CPU baseline (`#809`):** Wire `rvisor_kernel_platform::host_cpu_features().guest_view()` and `host.is_superset_of(recorded)` into `crates/rvisor-warden/src/cpu_snapshot.rs` (unblocked now that `#625` is on `main`).
   - **Storage M9 (`#719`):** Add optional fallible lock-free `FsBacking` mutation hooks (`rvisor-kernel-fs`) so RPC-backed `VolumeFs` (`#717`) can issue volume namespace RPCs outside `LockLevel::DentryRow` write guards without violating lock-order or dropping errors.
   - **Network M8 (`#800`):** `#265` and `#722` are now on `main`; integrate `StandbyWardenShmNic` and `Tls13RecordLayer` standby guards + TCP table schema snapshots into `RVHO` blue-green handover (`rvisor-warden-snapshot/src/handover.rs`), and wire the `/etc/resolv.conf` copy-up seam cleanly with `ExtentFs`.
   - **GPU M10 (`#448`, `#478`, `#636`):** Complete kernel review/sign-off and merge coordination for GPU's `#477` (device `mmap`), `#489` (warden GPU device nodes), `#594` (`DeviceIo` copy_in/copy_out), and `#627` (`pin_backing` + `fork_cow`).
   - **Data (`#300`):** Review/land open data PR `#596` (`GuestFs::add_custom_node`) so the data swath can serve `/run/rvisor/data` attributes.
   - Done when: `#809`, `#719`, `#800`, `#636`, `#448`, `#478`, and `#300` are closed with passing integration tests on `main`.

3. **2026-11-30 Warden lifecycle & worker-upgrade seams (`design-notes/contracts.md` §§5, 9; `milestones.md` M5/M8).**
   - **Hardcoded per-job host directory & reattach:** Support binding the warden control socket inside the deterministic per-job host directory (`/run/rvisor/jobs/<job_id>/`) and cleanly accepting control-socket reconnects from a newly upgraded or restarted `rvisor-worker` (`Active -> Upgrading -> Active`, U5) without disturbing running guest tasks.
   - **Nested per-job cgroups (`job-<id>/warden` vs `job-<id>/guest`):** Ensure warden-managed child stub processes / guest tasks and `/sys/fs/cgroup` reporting cooperate cleanly with the two-level nested cgroup v2 hierarchy managed by `rvisor-worker`.
   - **Exact monotonic `vN` binary versioning:** Report the warden's monotonic `vN` version in control handshakes and snapshot manifests (`minimum_warden_build`) for CD rollouts and compatibility enforcement (U6).
   - **Direct interactive attach tickets:** Support verifying/accepting worker- or edge-brokered direct interactive attach streams to the warden control/PTY endpoint (`contracts.md` §5, C8).
   - Done when: reconnect/reattach survival tests pass in `rvisor-warden-control`/`rvisor-warden`, `vN` version gating is enforced on restore, and control's U5/C6 worker tests pass against `rvisor-warden`.

4. **Snapshot completeness & fidelity closure (`#659`, `#449`, `#417`).**
   - Carry open `/run/rvisor/*` FDs (including in-flight `snapshot`/`fork` transaction FDs), signal registrations, and holds across snapshot/restore (`#659`, follow-up to `#652`).
   - Preserve anonymous `MAP_SHARED` memory sharing across multiple address spaces on snapshot/restore (`#449`).
   - Coordinate with platform on proving vCPUs are stopped inside STW (`#417`, `[contract]` update + runtime assertion).
   - Wire `RVFS0001` (`#680`) and `RVPT0001` (`#697`) into live `rvisor-warden` snapshot/restore so multi-process, multi-thread, and modified-TmpFs/ExtentFs sandboxes round-trip without refusal, and populate `/proc/self/{comm,cmdline,exe,limits}` on restore.
   - Done when: `FsSnapshotGuard` and `LiveSnapshotState` refusals are lifted for multi-process + VFS state, `#659`, `#449`, and `#417` are closed, and the known-losses table in `docs/swaths/kernel.md` is empty.

5. **vDSO follow-ups, three-column conformance, and bare-metal / S3 hardware runs (`#440`, `#441`, `#446`, `#447`, `#660`, `#229`).**
   - Once platform's vDSO PR (`#297`) lands, close kernel follow-ups: rebase `sysinfo`/`times`/`/proc/uptime`/`/proc/stat` onto the rebased clock (`#440`), serve raw `clock_gettime` from vvar parameters (`#441`), tighten vDSO guard-page validation (`#446`), and guard `freeze_for_snapshot`/`thaw` against panics (`#447`).
   - Run full three-column (`native | runsc | rvisor`) gVisor conformance tiers 0 -> 1 -> 2 (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`) and record the matrix in `crates/rvisor-conformance/BENCHMARKS.md`; drive top failure clusters to green.
   - Run `#660`'s S3 + NVMe parameter sweep harness on real NVMe + AWS S3 (`RVISOR_S3_BUCKET`) and bare-metal KVM / arm64 hardware when scheduled (`#229`), settling `blob_cap` and `fetch_unit` for WAN S3.

6. **M8 U4/U8 schema lifecycle & M11 live-migration kernel prep.**
   - Add-then-switch schema activation state per manifest (U4) and offline template schema upgrade entry point (U8) in `rvisor-warden-snapshot`.
   - Peer-range lazy pull / chained move residue tracking and pre-copy background pass support in `rvisor-warden-snapshot` (M11).
   - Kernel-side readiness for green-thread worker-pool multiplexing (per `#591`'s trigger conditions: `>64` parked guest threads or K2 ring-0) and M10 GPU checkpoint headroom / `D12b` broker standby attach.

---

## Decisions

### Made (Committed Benchmarks on `main`)

- **Extent range refcounts -> `RangeMapVec`:** Settled by `crates/rvisor-kernel-frames/BENCHMARKS.md` (`32 B` unfragmented 16 MiB vs `17,184 B` `SparseChunked`; `4.5 ns` vs `747.2 ns` fork; `0.20 ns` residency check).
- **Platform dispatch -> object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId`:** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`+0.797 ns/call` over generics, negligible vs `µs`-scale traps, preserves Rule H1).
- **Columnar tables + per-FS `ChainedHashTable` + per-table column padding:** Settled by `crates/rvisor-kernel-table/BENCHMARKS.md` (`76.7×–181.9×` over `Arc<RwLock>` at 32T; pad lock & hot pin columns for `15.9×–23.7×`, keep base-image `DentryPin`/`Inode` dense). Reopen on 64-thread multi-socket or 128-byte-cache-line bare-metal arm64 runs.
- **Table dirty-page tracking -> `MAP_PRIVATE` base + `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (`vec_len <= 512`) with `/proc/self/pagemap` fallback:** Settled by `crates/rvisor-kernel-table/BENCHMARKS.md` (`3.2–39.6 µs` atomic scan+re-arm for 16 MiB on Linux 6.18.58 x86-64; verified on native arm64 Linux 7.0, #252).
- **R6 signal locking -> Option B nested `LockLevel::ThreadGroupSignal (80) -> LockLevel::SignalHandlers (90)` + bitset fast path for standard signals `1..=31`:** Settled by `crates/rvisor-kernel-task/BENCHMARKS.md` (`2.34×–3.37×` faster on shared `CLONE_SIGHAND` at 4–16T, `14.5×` 16T disjoint speedup, `0.39 ns` 16T lock-free `has_deliverable_signal`; native arm64 Neoverse-V1 run in #252 keeps the ranking under sharing).
- **R5 VMA lookup -> derived `SortedVec` (`VmaIndex`); F3 reverse map -> `SortedPrunedVec` (`ReverseMap`):** Settled by `crates/rvisor-kernel-mm/BENCHMARKS.md`.
- **2 MiB `ExtentPool` slabs (`with_min_slab_pages(512)`) + contiguous `WarmPageCache` batching (`fetch_unit_pages = 64`):** Settled by `crates/rvisor-warden/BENCHMARKS.md`.
- **Persistent CoW `ExtentTree` + `parent_manifest` inline outside `IndexEnvelope::refs` + false-dirt filtering + `BlobProfile`:** Settled by `crates/rvisor-warden-snapshot/BENCHMARKS.md` (false-dirt filtering cuts delta write amp from `1.250×–1.272×` to `1.000×–1.018×`; `DEFAULT_PRELOAD_MAX_GAP_BYTES = 0` local, `WAN_PRELOAD_MAX_GAP_BYTES = 64 KiB` opt-in).
- **Anonymous demand-zero faults -> fault-around (`16/512`) + `CaptureOptions::discard_zero_pages`:** Settled by `crates/rvisor-kernel-mm/BENCHMARKS.md` (#332).
- **ExtentFs unmodified image reads -> direct reads + `LocalDirStore` fd cache (#551):** Settled by `crates/rvisor-warden/BENCHMARKS.md` (adapter 64 KiB fetch `5.1–7.1 µs -> 1.0–3.7 µs`, first 4 MiB guest pass avoids filling sandbox frames).
- **Post-restore warm bulk-mapping vs demand faulting (`SnapshotExtentBacking`, #622) -> bulk-map preloaded extents by default (`RestoreOptions::bulk_map_preloaded = true`):** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`snapshot_runsc_bench`, 3 back-to-back runs at `3e81daef`): full 16 MiB verify drops from `478.38–510.78 ms` to `29.57–30.11 ms` on `Ptrace` (`16.2×–17.1×` faster, beating `runsc` `35.07–41.00 ms`) and `92.63–97.19 ms` to `47.64–59.47 ms` on `KVM` (`1.63×–1.95×` faster) with `0` `page_in_calls` / `pages_faulted`; cold lazy restore unaffected (`5.31–5.53 ms` to `RESUMED`). Reopen if bare-metal non-nested KVM or arm64 runs change the trade-off.
- **Task model (G1 Decision 2, #591) -> 1:1 host OS threads for `N <= ~64` (and `PtracePlatform`), green-thread fixed worker pool (`P` threads) for high-concurrency guests (`N > 64`, mandatory above `QuiescenceDomain::MAX_REGISTERED_THREADS = 256`) and K2 ring-0:** Settled by `crates/rvisor-kernel-task/BENCHMARKS.md` (`task_model` at `6f035a6a`: green STW `0.10–0.37 ms` up to `N = 10,000` vs `10.2–55.5 ms` for OS threads at `N = 64..255`; `2.05 KiB/task` vs `11.50 KiB/task` PSS; warm wake `360–451 ns`).
- **Epoll clone reset (M3 S5b, #639) -> Alternative B: lazy `epoll` rescan on O(1) `WaitTable::sandbox_epoch` bump:** Settled by `crates/rvisor-kernel-fs/BENCHMARKS.md` (`epoll_clone_reset`: `20–80 ns` STW critical path across `N = 1..10,000`, `~300×–40,500×` faster than eager socket reset + wake, and lower wake-to-first-event latency in every configuration).
- **Pre-started warden pool vs fresh spawn (M3 Decision 2, #640) -> small per-worker pool (4–16 idle wardens) with fresh-spawn fallback:** Settled by `crates/rvisor-warden/BENCHMARKS.md` (`warden_spawn_vs_pool` at `a51b8051`: saves `0.99–1.34 ms` p50 (`24–31%`) and `~2.0 ms` p95 (`37–38%`) on clone restore at `~512 KiB` PSS per idle warden, `~4–8 MiB` for 8–16 wardens).
- **x86-64 full XSAVE across signals (#466):** Accepted on `main` (`crates/rvisor-warden/BENCHMARKS.md` `signal_cost`: systrap within noise, ptrace `+~10 µs` accepted for correctness).

### Open / Pending Real Hardware

- **Blob cap (`2/4/8/16 MiB`) & fetch unit (`64 KiB..1 MiB`) over real WAN S3 + NVMe (M3 Decision 3 / M4):** Sweep harness landed in `#660` (`crates/rvisor-warden-snapshot/BENCHMARKS.md` has `LocalDirStore` + loopback `MockS3` numbers; AWS S3 column awaits real bucket + NVMe hardware run under `#229`).
- **VFS start-up cost (packed per-chunk table slabs):** Implemented & benchmarked in PR `#601` (in backlog drain).
- **Owner product/security questions still open:** (a) image-local IDs vs raw table images for F2/F4 (proceeding with image-local IDs); (b) lazy zeroing of `MADV_WIPEONFORK` memory on clone (M3 Decision 1); (c) strict transparent STW restarts vs guest-visible short transfers on blocking syscalls (currently full `RestartRecord`).

---

## Traps

- **Backticks inside double-quoted shell strings (`gh ... --body "..."`, `git commit -m "..."`):** Bash executes backticked tokens as commands (`x86_64` opens an interactive subshell and hangs). Always use `--body-file` or `<<'EOF'`.
- **Commands without timeouts hang indefinitely:** Always wrap `gh pr checks --watch`, `gh run watch`, `runsc`, `unshare`, `docker run`, conformance runs, and benchmark runs in `timeout <secs> ...`.
- **Per-process `cargo nextest` isolation:** CI runs `cargo nextest` (each test in its own process). Every integration test that touches `rvisor_kernel_core::host()` or `Table` MUST install its own host handle (`router_host()` / `init_host`) rather than relying on another test in the same binary having initialized it (caught in `#773` and `#601`).
- **Buffered handover transport orphan race (`#780` / `#785`):** On buffered transports (`mpsc`, `SOCK_STREAM`), Blue cannot infer Green processed `Commit` from `send_message(&Commit)` returning `Ok`. Green must verify `lease_fence` and send an explicit `CommitReceived` ack before resuming, and abort cleanly if sending the ack fails.
- **Linux 6.18.58 `PAGEMAP_SCAN` kernel bug:** Passing `vec_len > 512` when `>512` regions match double-counts the tail. Every `PAGEMAP_SCAN` caller MUST cap `vec_len <= 512` (enforced in `rvisor-kernel-table`).
- **Host & environment limits (x86-64 WSL2 Linux `6.18.58.1-microsoft-standard-WSL2`, 16C/32T, 78 GiB RAM):**
  - `/dev/kvm` is nested AMD-V: valid for correctness, NOT realistic bare-metal KVM timings.
  - Native `arm64` execution, 128-byte cache lines, arm64 Dekker `SeqCst` fences, and arm64 Linux 6.10+ dirty tracking cannot be verified locally (`CI/Linux (arm64)` covers functional tests without KVM).
  - `runsc release-20261123.2` rejects `--rootless` with `create`/`restore`; unprivileged OCI checkpoint/restore requires `unshare -Urm` with file-redirected stdio.
  - `ExtentPool::new()` without `with_min_slab_pages(512)` hits `EMFILE` at 4 MiB; `rvisor-warden` uses 2 MiB slabs.
  - x86-64 `PtracePlatform` has `vcpu_thread_movable == false`: `new_vcpu`, `run`, and `destroy_vcpu` MUST stay on the same OS thread.
- **Recurring review/audit bug classes in kernel crates:**
  - *Lock order & `held_lock_count() == 0`:* Never hold `OrderedLock` across `Platform` calls, blocking `Host`/blob/RPC I/O, `AttrNotifier::notify`, `WaitQueue` wakes, or `Condvar::wait`.
  - *STW & blocking syscalls:* Persist absolute `Deadline` or phase in `RestartRecord`; never put `RDHUP` in `OUT`-only wake masks; return `EAGAIN` if `wait_queues` is empty.
  - *VFS eviction & overlay races:* Keep materialized base dentries pinned across `unlink`/`rename` locks; re-check whiteouts under `parent_guard`; consult `FileContentHost::has_dirty_pages` before evicting base files; block guest namespace mutations on virtual mounts.
  - *Dual-column & dual-arch ABI traps:* Mutate `blocked_mask` only through `TaskTables::set_blocked_mask`; watch `aarch64` vs `x86_64` ABI differences (`struct stat` 128 B vs 144 B, packed `epoll_event` on x86-64 only, `O_DIRECTORY`/`O_NOFOLLOW` constants, `SA_RESTORER`).
  - *Merge queue hygiene:* Queue PRs with `/trunk merge` (not `gh pr merge` and never `[skip ci]`). Always delete `target/` after local worktree verification to protect host disk space.

---

## Asked of Others & Hardware Runs

### Waiting on Other Swaths / Orchestrator
- **control:** `ColdBootSpec::tty` (`#409`) and `WardenControlMessage::ConsoleResize` `[contract]` PR for `#694`/`#356`; worker-side cgroup v2 (`job-<id>/warden` vs `job-<id>/guest`) and hardcoded `/run/rvisor/jobs/<job_id>/` contract alignment for Phase 2 Step 3.
- **platform:** `#297` (vDSO) landing on `main` to unblock `#440`/`#441`/`#446`/`#447`, plus `#417` (`[contract]` + vCPU-stopped STW proof).
- **storage:** `#583` (ExtentFs overlay export, part of `#619`; `#582` already merged).
- **data:** `#596` (`GuestFs::add_custom_node` for `#300`, ready for kernel review/coordination).

### Hardware Requests (`#229`, closed fleet runs `#526`, `#533`, `#537`, `#550`, `#710`)
- **Done:** Native arm64 Linux 7.0 (`#252`, Neoverse-V1 4-vCPU: `UFFD_FEATURE_WP_ASYNC`/`PAGEMAP_SCAN`, `spike1`, `signal_lock`). Fleet hardware runs `#526` (S3/NVMe storage), `#533` (arm64 bare-metal platform), `#537` (x86-64 bare-metal platform), `#550` (multi-node control/network), and `#710` (GPU) have completed for peer swaths.
- **Still needed for kernel:**
  1. **Real NVMe + AWS S3 run of `#660`** (`RVISOR_S3_BUCKET=... cargo test --release -p rvisor-warden-snapshot --test s3_nvme_param_sweep -- --ignored --nocapture --test-threads=1`) to fill the empty AWS S3 column in `crates/rvisor-warden-snapshot/BENCHMARKS.md` and settle `blob_cap`/`fetch_unit` for WAN S3.
  2. **Bare-metal x86-64 & arm64 with non-nested `/dev/kvm` and `runsc`** for quiet three-column runtime, `shell_runsc_bench`, `snapshot_runsc_bench`, and 64-thread `spike1`/`signal_lock`/`task_model` runs.
