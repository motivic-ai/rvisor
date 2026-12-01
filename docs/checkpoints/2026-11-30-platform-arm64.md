# Checkpoint 2026-11-30: platform-arm64

Read at `origin/main` = `d57101351fdad122598ba42ea48c544bc8776367` (`d5710135`, 2026-12-01 02:30 UTC). The `platform-arm64` swath is **drained on software**. Phase 2A (M7 perf), Phase 2B (cross-swath seams for M5/M7/M8/M10/M11) and Phase 2C (arm64 `PtracePlatform` hot path + co-pinning, `#1205`/`#1243`/`#1270`/`#1295`) are all merged. No `[platform]` arm64 or `[contract]` PRs are open, and no WIP branch exists for this swath: the lead worktree was clean at detached `origin/main`, and the worktree snapshot shows nothing unpushed for it. What is left needs hardware. First, one batched native Arm Neoverse-V1 confirmation run (`#1244`). Second, arm64 `KvmPlatform` (K1/K2) plus a bare-metal `UFFD_FEATURE_WP_ASYNC` re-measure, which need an arm64 host with `/dev/kvm`. The swath docs (`docs/roadmap/platform-arm64.md`, `docs/swaths/platform-arm64.md`) were last refreshed at `ab11aa40` (#1295 `d0a6d808`). Nothing arm64-platform has landed since then that changes them, but a fresh team should still re-check `git log origin/main -- crates/rvisor-kernel-platform crates/rvisor-kernel-arch`.

## Ownership

- **`rvisor-kernel-arch`, arm64 side** (`src/arm64.rs`, plus shared `layout`/`stack`). This is a **shared contract crate**: any change goes in a `[contract]` PR coordinated with `platform-x86`. The shared shape was agreed on issue #7 (layout, `Arch` trait, `ActiveArch`, Rule H2 `ARM64_LAYOUT`).
- **`rvisor-kernel-platform`, arm64 side**:
  - `src/ptrace/arm64.rs` (`PtracePlatform`, fallback via `RVISOR_PLATFORM=ptrace`).
  - `src/systrap/arm64.rs` (`SeccompTrapPlatform`, the arm64 warden's default).
  - Shared, co-owned with `platform-x86`: `src/host/` (`LinuxHost`, `PortableHost`, `BackingRegistry`).
  - The arm64 vDSO.
  - Future `src/kvm/arm64.rs` (not started).
- **Arm64 benchmarks and records**: `crates/rvisor-kernel-platform/BENCHMARKS.md` (and `crates/rvisor-warden/BENCHMARKS.md` for `vdso_clock`). Each record gives command, commit, machine and raw output, and never mixes machines in one comparison.
- **Contract boundaries**:
  - Both backends enforce `ARM64_LAYOUT` (Rule H2): guest maps only in `user_mappable`, stub only in `stub_reserved`, trampoline at a fixed page.
  - Live stub handover API (`export_space_live`/`commit_space_handoff`/`abort_space_handoff`/`import_space_live`/`activate_live_space`, `LiveStubExportV1`) matches x86-64 #1153 method for method. It is consumed by `rvisor-warden` over `RVHO` (kernel #1232, closed #953).
  - Facts consumed by other swaths: `arm64_host_info()` / `arm64_ami_cpu_caps_mask()` (control `rvisor-worker`, #1053) and `CpuFeatures::guest_view()` / `hwcap::GUEST` (kernel `AT_HWCAP`, snapshot `guest_cpu`).
- **Inbound requests**: issues titled `[to:platform-arm64] ...`. Handbook for other leads: `docs/swaths/platform-arm64.md`. Plans, decisions and traps: `docs/roadmap/platform-arm64.md`. Crate brief: `crates/rvisor-kernel-platform/AGENTS.md`.

## State on main

Details, numbers and PR lists are in `docs/roadmap/platform-arm64.md` ("State on `main`") and `crates/rvisor-kernel-platform/BENCHMARKS.md`. In short:

- **Whole crate:** `cargo test -p rvisor-kernel-platform` passes on arm64 Linux. In CI it runs as `Linux (arm64)` under `cargo-nextest` with `threads-required = 2` (#773). On an arm64 Mac use `cargo xtask linux-test rvisor-kernel-platform` or the `rvisor-dev:arm64` Docker wrapper:
  ```sh
  docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work \
    -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>
  ```
- **A1 arch module** (#39, #46, #307, #454, #1151): `Regs`, the 528-byte FPSIMD `FpState`, `CpuFeatures` with geometry-exact `is_superset_of`, `ARM64_LAYOUT` including the vDSO window and guard page, the 4,688-byte `rt_sigframe`, the trampoline, and the ELF64/initial-stack builder. Consumers: kernel #590, snapshot #682/#1083, worker #1053.
- **R3 `LinuxHost` + `PtracePlatform`** (#40 … #1270):
  - Host vDSO clock reads (#571). On native Neoverse-V1 they are 8.5× faster than raw syscalls.
  - `BackingRegistry` live-handover export/import (#1009) and `dup_backing_fd` (#1168).
  - `cachestat_hybrid` dirty pages (#1075). The arm64 Docker record shows 22.9× vs `seek_data` on 64 MiB `25%_strided`.
  - Uniform fault policy: `SIGBUS -> Exit::Signal` (#937); `SIGSEGV` with `SEGV_MAPERR|SEGV_ACCERR` -> `Exit::Fault` (#987).
  - Optimized `PTRACE_SYSEMU` backend (#1205 `d008222f` + #1270 `ab11aa40`): spawn-time tracer+tracee co-pinning, lazy `NT_PRFPREG`, `tpidr_el0` elision, adaptive handoff with `SPIN_MAX_LEVEL = 10`. Docker `getpid` p50 went `76.96 → 4.21 µs` (18.3×) and 1-CPU p99 went `105.42 → 7.33 µs`. Recorded in #1243 / #1295.
- **K3 `SeccompTrapPlatform`** (#77 … #1128):
  - One stub thread per vCPU (#322) and a 64-slot fd cache with a 1-byte `pwrite64` MM reply (#485).
  - `MapSource::Device` (#532).
  - M7 fork/run hot-path wave (#578, #669, #696, #718) and adaptive 50 µs spin (#565).
  - Live stub handover (#1009, #1128).
  - Fault parity plus `ESR_ELx_CM` decoding (#1030).
  - Guest PAC keys disabled (#453) and Machine Registry facts (#944).
  - Parallel test fd isolation (#567).
- **M11 readiness suite:** `tests/arm64_m11_readiness.rs` (#1143 `6a00e3f3`), 4 permanent tests.
- **K5 arm64 vDSO** wired into the warden by default (#297, #1050, #1051). Native: 31.60 ns/call vs native Linux 31.43 ns.
- **G1 / snapshot-restore / exit-group stop / M8 live handover** on arm64 run in CI (#269, #467, #561, #671, #1157).
- **Native scoreboard vs `runsc`** (#1048 at `3f9ceef4`, 4-vCPU Neoverse-V1 VM): start-up 4.8× faster, `getpid` 1.45–1.65× faster, PSS 5.1× smaller, restore 8.8× faster, vDSO 16× faster. Full table is in the roadmap and handbook.
- **Benches** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `systrap_wait`, `dirty_pages`, `cpu_features`, `runsc_scoreboard`, `device_map`, `fork_cost`, `live_handover`. Also `cargo bench -p rvisor-warden --bench vdso_clock` and `cargo xtask bench {runtime,workloads}`.

## In flight

- **Open PRs for this swath: none.** The open-PR snapshot has 7 PRs (`#1340`, `#1338`, `#1337`, `#1335`, `#1334`, `#1330`, `#736`), none `[platform]` or `[contract]`. `#1340` and `#736` are Trunk-generated `trunk-merge/...` batch PRs, not swath work.
- **WIP branches: none.** No `lead-platform-arm64` or arm64 worktree appears in the worktree snapshot with unpushed or dirty state, so no `wip/2026-11-30/*` branch is expected for this swath (verify with `git ls-remote origin 'refs/heads/wip/2026-11-30/*'`).
- **Open issue addressed to the swath:** #7 (`[to:platform-arm64]`, shared module layout and trait shape). This is a coordination thread from `platform-x86`. The layout it proposes is what landed on `main`. Verify there are no unanswered asks, then reply and close it (or leave it as the standing contract reference).
- **Hardware request in flight:** #1244 `[to:orchestrator]`, open, awaiting scheduling. See Blocked.

## Next steps

Ordered smallest first. Each can be picked up by a fresh agent.

1. **Re-baseline on your own machine.** Build `rvisor-dev:arm64` (or use a native arm64 Linux host) and run `cargo test -p rvisor-kernel-platform` plus `cargo xtask fixtures --arch arm64` at current `main`. Rebuild fixtures first (see Traps). Confirm green before touching anything.
2. **Docs hygiene PR (`[platform]`).**
   - Bump "Last updated at `main`" in both swath docs from `ab11aa40` to current `main`.
   - Note that issue #14 (old hardware-constraints thread for the Docker dev host) is **closed**, while the docs still cite it as the hardware tracker. Point hardware tracking at #229 / #1244, or reopen or replace #14.
   - Drop "storage #1277" from "Still open". That flake issue is closed.
3. **Close or answer #7** after checking that nothing in it is still unresolved (see In flight).
4. **Run #1244 yourself if you have a native arm64 Linux VM** (Neoverse-V1 or newer, SVE enabled, no container, `Seccomp: 0`, `runsc` installed). Use the copy-paste script in the #1244 body, but **`git checkout` current `main` HEAD (at least `ab11aa40`), not `c5b2f3b9`**, which the script still pins. It covers:
   - `trap_cost` + `runsc_scoreboard` ×3, with `runsc --platform=ptrace` and `--platform=systrap` columns.
   - `cargo test -p rvisor-kernel-platform --test arm64_cpu_state -- --nocapture`. Expect `after_fault = (vl, vl)` on both backends with 256-bit SVE.
   - `live_handover` ×3.
   - `dirty_pages` ×3.
   - `cargo xtask bench workloads --warden-bin target/release/rvisor-warden --iters 5` ×3, after `cargo xtask fixtures --arch arm64 --ubuntu`. This fills row 7, `bash to first prompt (pty)`.

   Record the output verbatim in `BENCHMARKS.md` with host metadata (lscpu, kernel, THP, `Seccomp:` line). Then update roadmap Open Decision 1 and Decision 8 ("pending native confirm") and close #1244.
5. **Decide `PtracePlatform`'s positioning from the #1244 data.**
   - Pre-#1205 native `getpid` was 31.3 µs vs `runsc --platform=ptrace` 19.8 µs.
   - If native post-#1270 beats `runsc` ptrace, update the handbook line "use ptrace to debug, not to measure".
6. **Hand-offs exposed by #1048** (not platform-owned; file `[to:kernel]` issues with data if none exist):
   - Ubuntu-root `workloads` setup cost of about 137 ms.
   - `process churn` at 756 ms vs `runsc` 337 ms.
7. **`USER_NOTIF` under an outer `SECCOMP_RET_ERRNO` filter** (Open item 3): only document it unless a container-deployed worker needs it. Plain-VM workers are unaffected.
8. **K1, then K2: arm64 `KvmPlatform`** (`src/kvm/arm64.rs`, large).
   - Enforce exact `ARM64_LAYOUT` so sandboxes migrate between KVM and `SeccompTrapPlatform` arm64 workers.
   - Shape it to slot into `src/kvm/mod.rs` next to `x86_64.rs`.
   - Only once hardware exists (see Blocked).
9. **Re-measure `UFFD_FEATURE_WP_ASYNC` re-protect cost on bare-metal arm64.**
   - Decision 11 currently says: no WP_ASYNC re-arm in arm64 incremental passes.
   - The basis is a native-VM cost of 16–17 µs/page vs about 0.27 µs on x86-64.
   - Revisit if bare metal is far cheaper.

## Blocked on hardware or decisions

- **#1244 `[to:orchestrator]`: one batched native Arm Neoverse-V1 run, about 8–10 min.**
  - **Hardware:** a native 4-vCPU arm64 Neoverse-V1 Linux VM (same class as the #1048 run: Ubuntu 24.04 arm64, Linux 7.0, 256-bit SVE, PAC, `runsc` installed, no container, `Seccomp: 0`). It does not need `/dev/kvm`.
  - **Settles:** roadmap Open Decision 1 (post-#1205/#1270 `PtracePlatform` vs `runsc --platform=ptrace`), the SVE lazy-FPSIMD behavior, native `live_handover` (Decision 8 is Docker-only today), native `dirty_pages` on Linux 7.0, and `workloads` row 7.
  - Latest comment (2026-11-30): run at `ab11aa40` or `main` HEAD.
- **K1/K2 arm64 KVM and bare-metal `WP_ASYNC`.**
  - **Hardware:** a **bare-metal arm64 Linux host with `/dev/kvm`**, or an arm64 VM with nested virtualization exposing `/dev/kvm`. Neither has been available.
  - **Tracking:** #229 (`[to:all]` rented hardware: "bare metal and GPU pending"). #14 is closed (see Next step 2).
  - Nothing is built yet: `src/kvm/` has no arm64 module.
- **Cross-swath asks still open:**
  - #417 `[to:kernel]`: a `Platform::run` return does not prove the guest stopped. #1157 was "Part of #417" and enabled the arm64 spinning-sibling test. Once kernel closes #417, the arm64 systrap exit-group skip can go.
  - #139 `[to:orchestrator]`: storage decisions that partly wait on arm64 hardware (storage-owned).
- **Hardware limits of the dev machines behind the recorded numbers:**
  - Docker numbers come from an Apple M3 Pro running Linux 6.12 arm64 in Docker. That VM has no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE, a 24 MHz `CNTFRQ_EL0` and THP `always`, and is shared and noisy.
  - Native numbers come from a rented 4-vCPU Neoverse-V1 VM.
  - A new team must re-measure on its own hardware and must never mix machines in one comparison.

## Traps

- **Merge only via Trunk** (#734): `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"` on reviewed, green PRs. Never `gh pr merge`, never `[skip ci]`. `Linux (arm64)` CI is the slow leg (often 15+ min), so wait for both legs.
- **Shell quoting:** backticks inside double-quoted `--body` strings run as commands. Use `--body-file` or a quoted heredoc.
- **Put a `timeout` on everything that can hang:** `docker run`, guest runs, `gh pr checks --watch`.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after every `main` merge.
- **Docker VM has 7.7 GiB.** Never run concurrent cargo builds in it; exit 137 means OOM.
- **fd-leak test isolation:** every test in `acceptance_systrap_arm64.rs` and `live_stub_handover_arm64.rs` must take `fd_shared()`, or `fd_exclusive()` for process-wide fd counting (#567). Otherwise `/proc/self/fd` assertions flake.
- **Counter ticks are not time.** Scale by `CNTFRQ_EL0` (#386); the Docker host runs at 24 MHz.
- **THP:** `LinuxHost` advises `MADV_NOHUGEPAGE`, but native bench rows still feel THP. Record the THP state with every record.
- **arm64 `x0` truncation on the signal path** when the low 32 bits are -514/-516. Both backends carry fixes: ptrace clears `NT_ARM_SYSTEM_CALL = -1` unconditionally; systrap uses a trap tag plus the `USER_NOTIF` slow path. Do not "simplify" either away.
- **Stacked seccomp filters take the minimum action** (`TRAP < ERRNO < USER_NOTIF`), so an outer container `RET_ERRNO` pre-empts the slow path for a narrow set of calls.
- **Kick signal:** use signal 64 with `SA_RESTART` and drain with `rt_sigtimedwait`.
- **glibc `rseq` is inherited across `clone`.** Spawn stubs from a raw-cloned, TLS-free thread. The #1270 co-pinning uses zero-TLS `SYS_sched_getaffinity(0)` for this reason.
- **Guest-writable memory:** with parallel guest threads, no reply the warden waits on may live in guest-writable memory (#370, #322). A `run()` return does not prove the guest stopped (#417).
- **`PtracePlatform` deadlocks:** it avoids #936's `exit_ptrace` deadlock only through its dedicated `CtrlHandle`/`ExecRunner` threads. Keep that structure.
- **Recurring review findings:**
  - references formed over shared pages (use raw pointers and volatile access)
  - sealing a memfd that was ever mapped writable
  - keying watchers by raw fd numbers
  - tagged PCs in BPF checks
  - `options(nomem)` on counter reads
  - `global_asm!` label collisions
  - dropping `Arc` guards before re-acquiring sibling locks
- **Docker / Linux < 6.13:** sealed stub code needs the `O_RDONLY` reopen path (#620, #597).
- **Known unrelated CI flakes seen on arm64 or x86 legs:** E2E `rpc.http_rvrp_consistency` TOCTOU (#1121), and the closed storage raft snapshot flake (#1277). Rerun with `gh run rerun <id> --failed` rather than chasing them in platform code.
- **#1244's script body still pins `git checkout c5b2f3b9`.** Edit it to `main` HEAD before running, or the ptrace numbers will predate #1205/#1270.
