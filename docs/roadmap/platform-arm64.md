# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md`.

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issues #14, #474): 4 vCPUs Arm Neoverse-V1, 16 GiB, Ubuntu 24.04, Linux 7.0, SVE at 256 bits, PAC, no container, no outer seccomp filter, `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.

Last updated at `main` = `681a1881` (2026-11-30, about 01:55Z).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` -> 67 passed, 0 failed, 2 ignored (both benchmarks) in `rvisor-dev:arm64`.
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, #46, #307, #454): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures` with `hwcap::GUEST` / `hwcap2::GUEST` and `CpuFeatures::guest_view()` (#454), `ARM64_LAYOUT` (Rule H2), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder.
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358, #364): raw-syscall `LinuxHost` with no external dependency, `BackingRegistry` descriptor pinning, `PAGEMAP_SCAN` dirty pages with a batched `pread64` fallback, `MADV_NOHUGEPAGE`, `register_readonly_file`, `MapSource::Device` on ptrace (#364), and the arm64 `PTRACE_SYSEMU` backend.
- **K3, `SeccompTrapPlatform`** (#77, #322, #453, #485):
  - **Concurrent vCPUs per address space (#322):** one stub thread per vCPU slot under separate MM/vCPU/no-clone seccomp filters, sealed stub code, read-only `MmReqPage` and `SlotRo`, kicks on signal 64, `USER_NOTIF` slow path for kernel-clobbered `x0` values. Fixes #298 on arm64 (verified 20/20 on `proc-model -- exit-group`). **Default arm64 warden backend** (#254); `RVISOR_PLATFORM=ptrace` selects the fallback.
  - **Cheaper `map` (#485):** 64-slot stub backing-fd cache plus a 1-byte `pwrite64` MM reply into an unmapped memfd. In Docker on the M3 Pro, 4 KiB `map` p50 dropped from 3.1 to 1.0 µs and the page-fault round trip from 4.5 to 2.4 µs. Native re-measurement requested in #526.
  - **Guest pointer-auth keys disabled (#453):** `PR_PAC_SET_ENABLED_KEYS` disables address keys in every stub so snapshots stay portable across host processes; `host_cpu_features()`, `guest_pac_keys_disabled()`, `tests/arm64_cpu_state.rs`, `benches/cpu_features.rs`, and `docs/designs/arm64-cpu-baseline.md`.
- **Trap-cost split and syscall-site patching study (#450):** `benches/trap_split.rs` and `docs/designs/k3-patching-arm64.md` landed. Decision: do not build arm64 syscall-site patching now; native confirmation requested in #526.
- **K5, arm64 vDSO and `vvar` page** (#82): built and tested at platform level (`acceptance_k5_vdso`). Warden wiring is #297.
- **Gate G1 and snapshot/restore on arm64** (#269, compile break after #273 fixed in #561): `rvisor-warden` G1 and cross-backend live snapshot/restore tests run on both backends in CI, with native three-column warden scoreboard recorded in `crates/rvisor-bench/BENCHMARKS.md`.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `dirty_pages`, `cpu_features`, `runsc_scoreboard` (#214). Records in `crates/rvisor-kernel-platform/BENCHMARKS.md`, Docker and native in separate sections.

### Where arm64 stands against `runsc` (native Neoverse-V1 VM, 5 runs, medians; pre-#485)

Platform layer (`runsc_scoreboard` at `e8d4187`; rvisor column is a backend plus a 6-syscall runner):

| | native | `runsc` systrap | rvisor seccomp-trap | rvisor ptrace |
|---|---:|---:|---:|---:|
| `getpid`, ns | 218 | 3,835 | 2,353 | 30,183 |
| 16-byte `write`, ns | 263 | 4,566 | 2,672 | 29,217 |
| `mmap` + touch, µs per 4 KiB | 1.36 | 2.29 | 10.53 lazy, 1.85 eager | 48.07 lazy, 1.91 eager |

Whole warden (`cargo xtask bench runtime` on `ea8ca39`, `RVISOR_PLATFORM=systrap`; `crates/rvisor-bench/BENCHMARKS.md`, 5 rvisor / 10 `runsc` runs): start-up 4.01 ms vs 30.42 ms; `getpid` 2.46 µs vs 3.79 µs; page fault 12.87 µs vs 2.04 µs per 4 KiB; host memory per sandbox 4,149 KiB vs 43,447 KiB; snapshot 3.12 ms vs 17.09 ms; restore 1.98 ms vs 31.56 ms. Native re-run after #322 + #485 + #280 is queued on #526.

---

## In flight

| What | Where | State | Left |
|---|---|---|---|
| Fix arm64 CI fd-count failure (#544, #553) | **#567** (`arm64-fix-fd-leak`) | **enqueued in merge queue**; both CI checks green; non-author lead review posted (authored by Opus 5.5 subagent); 10/10 parallel Docker runs + 30/30 exact `before=8 after=8` | merge through queue (closes #544, #553) |
| Native Neoverse-V1 record for arm64 guest CPU baseline (issue #474) | **#518** (`arm64-cpu-native`) | ready for review; approved twice by reviewer; optional nits fixed (`88712e60`); `main` merged cleanly (`56cc754a`); CI running | queue once CI green (closes #474) |
| `MapSource::Device` on arm64 `SeccompTrapPlatform` (part of #365) | **#532** (draft, `arm64-systrap-device`, stacked on #503) | security review done (`no blocker, no major`); both review nits addressed (hostile-sibling race test pushed as `fcb550a8`, verified in Docker) | wait for #503 (in merge queue) and #567 to merge, merge `main` (add `fd_shared()` to new test), mark ready, queue |
| Adaptive hand-off spin on arm64 (`systrap_wait`, issue #407 item 2) | **#565** (draft, `arm64-adaptive-spin`, stacked on #515) | independent Opus 5.5 review **APPROVE** at `610c7fb4`; all 6 minors + nits fixed (`b3d21ee7`); **both CI checks green**; numbers posted on #407 | wait for #515 (`platform-x86-spin`) to merge, merge `main`, re-verify in Docker, mark ready, queue, then request native `systrap_wait` run |
| `LinuxHost` vDSO clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME`; #479) | **#571** (`arm64-linuxhost-vdso-clock`) | implemented with zero new deps (`extern "C" clock_gettime` + raw fallback), unit tested, 3-run `trap_cost` record in `BENCHMARKS.md` (>9.3x faster: 16.0–16.2 vs 149–154 ns) | `platform-x86` independent review (shared `src/sys/mod.rs` + `src/host/linux.rs`), merge `main` after #567 so arm64 CI clears the pre-#567 flake, queue (closes #479) |
| arm64 `fork_cost` bench + eager slot 0 + single-thread `StubKeeper` | **#578** (draft, `arm64-fork-cost`) | implemented, tested (67/67 passed + new keeper test), 3-round interleaved A/B in `BENCHMARKS.md` (-22% to -23% end-to-end `rvisor-warden systrap` fork cost); two-thread reaper variant measured and discarded | independent review (blocked on Opus 5.5 third-party quota per #563/#564, or `platform-x86` review), merge `main` after #567 (`fd_shared()` on new test), mark ready, queue |
| Guest vDSO wired into the warden, both architectures | **#297** (platform-x86 lead's) | `main` (including #561) merged at `38154b0f`; CI running | once #297 merges, re-record arm64 `vdso_clock` bench on `main` (closes #443) and delete `platform-arm64-vdso-297-*` branches |
| Native Neoverse-V1 runs (post-#485 page fault + SMP + `trap_split`; clean PAC keys A/B) | issues **#526**, **#537** | open with orchestrator | record results in `BENCHMARKS.md` when served |

---

## Next steps, in order

1. **Drain the merge queue for #567 and #518.** Done when both are merged on `main` (#544, #553, #474 closed) and stale branches deleted.
2. **Land #532 (`MapSource::Device` on arm64 systrap)** right after #503 and #567 merge. Done when #532 merges and `cargo test -p rvisor-kernel-platform --test device_mmio` passes on `main` for both ptrace and systrap.
3. **Land #571 (`LinuxHost` vDSO clocks, closes #479)** once `platform-x86` reviews it and #567 is merged in.
4. **Land #565 (`arm64-adaptive-spin`, closes #407)** right after #515 merges, then request a native Neoverse-V1 `systrap_wait` run.
5. **Review and land #578 (`arm64-fork-cost`: eager slot 0 + `StubKeeper`)** once independent review completes (Opus 5.5 quota reset or `platform-x86` review) and #567 is merged in.
6. **Re-record arm64 `vdso_clock` bench after #297 merges** (closes #443).
7. **Record native Neoverse-V1 results from #526 and #537** in `BENCHMARKS.md` (re-measuring the lazy page-fault gap vs `runsc`, `trap_split` with SVE, and clean PAC keys on/off A/B).
8. **arm64 KVM (K1, then K2).** Blocked: needs bare-metal arm64 or an arm64 host with nested virtualisation; issue #229 says neither can be rented. Nothing is built; `src/kvm/` has no arm64 module.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **Adaptive hand-off spin on arm64 seccomp-trap** (#565, stacked on #515): `SeccompTrapConfig::adaptive_spin_ns(50_000)` with stub-RO `mm_spin_hint` / `spin_hint`. Docker `systrap_wait`: 1 CPU tight 102.1 → 2.1 µs, fault 206.3 → 8.0 µs; 2 CPU fault 90.2 → 5.3 µs median across 5 runs (one 58.1 µs outlier); free-CPU `tight`/`mm`/`split`/`fault` stay at 0.9 / 2.6 µs. Probe-hint variant measured and discarded for x86-64 parity and simplicity.
2. **One stub thread per vCPU + 64-slot fd cache + 1-byte `pwrite64` MM reply** (#322, #485): Docker 4 KiB `map` p50 3.1 → 1.0 µs, fault round trip 4.5 → 2.4 µs. `MapSource::Device` descriptors are passed per map and never cached (#532: +1.3 µs on rare device maps vs keeping unregistered device fds out of the stub).
3. **Do not build arm64 syscall-site patching now** (#450, `docs/designs/k3-patching-arm64.md`): arm64 `SIGSYS` traps already beat `runsc` on native Neoverse-V1 (2.35 vs 3.83 µs), and the multi-threaded patched ceiling saves at most ~41% on Docker VM. First revisit condition: native `trap_split` in #526.
4. **arm64 guest CPU baseline** (#453, #454, #518, `docs/designs/arm64-cpu-baseline.md`): advertise only stateless ISA features (`hwcap::GUEST`/`hwcap2::GUEST`: CRC32 56x, SHA-256 7.9x on Neoverse-V1), never SVE/PAC/BTI/MTE/`HWCAP_CPUID`; disable guest PAC address keys in every stub for snapshot portability.
5. **Host vDSO clock reads in `LinuxHost`** (#571, #479): `extern "C"` `clock_gettime(2)` with raw-syscall error fallback beats raw `SYS_clock_gettime` by >9.3x across `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, and `CLOCK_REALTIME` (16.0–16.2 vs 149–154 ns in Docker) with zero new dependencies and exact kernel epochs.
6. **Single-thread `StubKeeper` + eager slot 0 for arm64 `fork_cost`** (#578): cuts end-to-end `rvisor-warden systrap` `fork+exit+wait` by 22–23% (895 → 700 µs at 0 dirty, 998 → 768 µs at 1024 dirty, 3 interleaved rounds, non-overlapping spreads). A two-thread keeper+reaper variant was measured and discarded (slower due to kernel lock contention).
7. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3").
8. **`LinuxHost::dirty_pages` uses non-destructive `PAGEMAP_SCAN`** for anonymous and memfd regions and `pread64` for private file mappings (native Neoverse-V1).
9. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes for now** (native VM re-protect cost 16–17 µs/page vs ~0.27 µs on x86-64).
10. **vDSO page layout:** one 64-byte `vvar` record, guard page between trampoline and `vvar` (Docker: 22.5 ns vs 19.0 ns host vDSO).
11. **Installing a range beats one fault per page on every backend** (native: 1.85 vs 10.53 µs/page on seccomp-trap; policy handed to kernel in #326).

### Open

1. **The page-fault row against `runsc` after #485 and #280** (waiting on native run #526).
2. **Native `trap_split` with SVE** (first revisit condition for arm64 syscall-site patching; waiting on #526).
3. **Clean native A/B of guest PAC keys on vs off** (waiting on #537).
4. **Adaptive spin on native arm64** (`wblock` regression and 1-CPU `fault` gap on bare-metal futex wake-up latency; after #565 lands).
5. **`PtracePlatform` is 1.5x behind `runsc --platform=ptrace` on `getpid`** (native, 30.2 vs 20.2 µs; low priority fallback).
6. **Cause of arm64 `WP_ASYNC` re-arm cost & KVM on arm64 (K1/K2):** blocked on bare-metal / nested-virt arm64 hardware (#14, #229).
7. **`USER_NOTIF` under an outer container filter:** outer `SECCOMP_RET_ERRNO` pre-empts the slow path for a narrow set of `x0` values; workers on plain VMs are unaffected.

---

## Traps

- **Merge queue on `main`:** queue green, reviewed PRs via REST with no body params: `gh api -X PUT repos/motivic-ai/rvisor/pulls/<n>/merge-async` and poll `.details.uuid` until `enqueued` (do NOT pass `-f merge_method=squash`; `gh pr merge` fails because auto-merge is disabled; see #562). Never use `[skip ci]`.
- **Backticks inside a double-quoted shell string** run as commands. Bodies go through `--body-file` or a quoted heredoc.
- **Everything that can wait gets a `timeout`**: `docker run`, a guest run, `gh pr checks --watch`.
- **`cargo xtask fixtures` downloads busybox with `curl`, and the development image has none** (issue #388). Seed `target/fixtures/downloads/<arch>-busybox-static-1.37.0-r14.apk` from the host.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after merging `main`.
- **Every test in `acceptance_systrap_arm64.rs` must acquire `fd_shared()`** (or `fd_exclusive()` for process-wide fd counting; #567) so parallel tests never perturb `/proc/self/fd` leak assertions.
- **A constant number of counter ticks is not a time.** Scale by `CNTFRQ_EL0` (#386).
- **THP `always` in the development VM:** `LinuxHost` advises `MADV_NOHUGEPAGE`; native bench rows still benefit from THP, so record THP state.
- **The Docker VM has 7.7 GiB.** Avoid running multiple concurrent cargo builds in Docker (exit 137 = OOM).
- **The arm64 kernel's signal path truncates `x0`** when low 32 bits are -514 or -516: both backends carry a fix (`NT_ARM_SYSTEM_CALL = -1`; trap tag + `USER_NOTIF`). Do not simplify either away.
- **Stacked seccomp filters take the minimum action:** `TRAP < ERRNO < USER_NOTIF`.
- **Kick signal:** use 64 with `SA_RESTART` and drain with `rt_sigtimedwait`.
- **glibc's `rseq` registration is inherited across `clone`:** spawn stubs from a raw-cloned thread with no TLS.
- **With guest threads running in parallel, no reply the warden waits on may live in memory the guest can write** (#370, #322). A `run()` return does not prove the guest stopped (#417).
- **Review findings that keep coming back:** references formed over shared pages (use raw pointers and volatile access); sealing a memfd ever mapped writable; keying watchers by raw fd numbers; tagged PCs in BPF checks; `options(nomem)` on counter reads; label collisions between `global_asm!` blocks.

---

## Asked of others, and owed

- **kernel:** wire `CpuFeatures::guest_view()` into `AT_HWCAP`/`AT_HWCAP2` (#457); #268 (live restore drops signal handlers); #417 (stop-the-world / snapshot trust boundary); #423 (Ubuntu arm64 `MAP_DENYWRITE`/`pselect6`/`setitimer`, being addressed in #430).
- **platform-x86:** independent review of **#571** (`LinuxHost` vDSO clocks, #479); land #503 (unblocks #532), #515 (unblocks #565), #297 (unblocks #443); remaining #7 items.
- **gpu:** **#435** reviewed and **APPROVED** by `platform-arm64`'s Opus 5.5 reviewer at `ded73ae`; arm64 systrap `MapSource::Device` is ready in **#532**.
- **devex:** `curl` in the development image (#388).
- **orchestrator:** native arm64 runs in **#526** and **#537**; third-party Opus 5.5 subagent quota exhaustion tracked in #563/#564 (blocking fresh Opus 5.5 reviews of newly authored PRs like #578 until reset or guidance); bare-metal / nested-virt arm64 KVM remains unavailable (#14, #229).
