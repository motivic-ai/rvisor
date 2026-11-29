# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md`.

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issue #14): 4 vCPUs Arm Neoverse-V1, 16 GiB, Ubuntu 24.04, Linux 7.0, no container, no outer seccomp filter, `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.

Last updated at `main` = `e4e2c9f` (2026-11-29, about 21:00Z).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` -> 49 passed, 0 failed, 2 ignored (both benchmarks), run at `079f8d3`: lib 10, `acceptance_k5_vdso` 9, `acceptance_k5_vdso_x86_64` 2, `acceptance_r3` 6, `acceptance_systrap_arm64` 11, `r3_edge_cases` 11. #364 has since added `tests/device_mmio.rs`; not re-run after it.
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, adapted in #46, `on_sig_stack` boundary fixed in #307): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures`, `ARM64_LAYOUT` (Rule H2), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder. `cargo test -p rvisor-kernel-arch` (green in CI on both runners at `885da7d`, the crate unchanged since; not re-run locally).
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358): raw-syscall `LinuxHost` with no external dependency, `BackingRegistry` descriptor pinning, `PAGEMAP_SCAN` dirty pages with a batched `pread64` fallback, `MADV_NOHUGEPAGE` on its regions, `register_readonly_file` refusing descriptors not opened `O_RDONLY`, and the arm64 `PTRACE_SYSEMU` backend.
- **K3, `SeccompTrapPlatform`** (#77): no ptrace; per-space stub process with an MM thread and a vCPU thread under separate seccomp filters, sealed stub code, read-only request page, kicks on signal 64, a `USER_NOTIF` slow path for the `x0` values the arm64 kernel clobbers. **It is the arm64 warden's default backend** (the kernel swath's #254); `RVISOR_PLATFORM=ptrace` selects the other. Since #322 every vCPU of a space has its own stub vCPU process, so siblings run in parallel (issue #298 fixed). Since #485 the stub keeps up to 64 backing descriptors and completes MM requests with one `pwrite64` byte, so a 4 KiB `map` costs 1.0 µs instead of 3.1 µs in Docker. Since step 6 (issue #365) it maps `MapSource::Device` descriptors too, each passed with its map and never cached.
- **K5, arm64 vDSO and `vvar` page** (#82): built and tested at platform level (`acceptance_k5_vdso`). Not yet mapped into guests by the warden; that is #297.
- **Gate G1 on arm64** passes through the warden on both backends (`acceptance_r8`, run by CI). #269 adds the `rvisor-kernel-sys` tests and snapshot and restore on both.
- **What a guest is told about the CPU:** `AT_HWCAP` and `AT_HWCAP2` are 0 on arm64 (`ElfLoadSpec` defaults, nothing sets them), so glibc picks baseline routines; only the 528-byte FPSIMD image is carried, no SVE state. Step 5.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `dirty_pages`, `runsc_scoreboard` (#214: native | `runsc` | each rvisor backend, same guest binary). Records in `BENCHMARKS.md`, Docker and native in separate sections.

### Where arm64 stands against `runsc` (native machine, 5 runs, medians; `BENCHMARKS.md` has the spread and the raw output)

Platform layer (`runsc_scoreboard` at `e8d4187`; the rvisor column is a backend plus a 6-syscall runner, not a kernel):

| | native | `runsc` systrap | rvisor seccomp-trap | rvisor ptrace |
|---|---:|---:|---:|---:|
| `getpid`, ns | 218 | 3,835 | 2,353 | 30,183 |
| 16-byte `write`, ns | 263 | 4,566 | 2,672 | 29,217 |
| `mmap` + touch, µs per 4 KiB | 1.36 | 2.29 | 10.53 lazy, 1.85 eager | 48.07 lazy, 1.91 eager |

Whole warden (`cargo xtask bench runtime` on branch `arm64-warden-systrap` at `ea8ca39`, `RVISOR_PLATFORM=systrap`; raw output in issue #14; medians as #269 records them in `crates/rvisor-bench/BENCHMARKS.md`, 5 rvisor runs, 10 `runsc` runs): start-up 4.01 ms against 30.42 ms for `runsc`; `getpid` 2.46 µs against 3.79 µs; page fault 12.87 µs against 2.04 µs per 4 KiB; host memory per sandbox 4,149 KiB against 43,447 KiB; snapshot 3.12 ms against 17.09 ms; restore 1.98 ms against 31.56 ms.

So arm64 rvisor on its default backend is ahead of `runsc --platform=systrap` on every row except the lazily faulted page: 4.6x behind at the platform layer, and 3.3 to 6.9x behind through the warden, where `runsc`'s own range is 2x wide, so the size of the gap is not settled. That branch predates the kernel swath's fault-around work (#280); the row has not been re-measured natively since.

---

## In flight

| What | Where | State at the last update | Left |
|---|---|---|---|
| Native re-measure of `trap_cost`, `systrap_smp`, `runsc_scoreboard` and `cargo xtask bench runtime` from `main` after #322 and #485 | issue #526 (`[to:orchestrator]`) | asked | the run; then settle "Open" item 1 |
| arm64 warden tests on both backends, cross-backend restore test, arm64 warden scoreboard records | #269, branch `arm64-warden-systrap` (kernel and devex files: the kernel lead merges) | approved twice by this swath's reviewer; no kernel or devex review yet | CI, the kernel lead's review and merge |
| How far a shell gets on arm64 (issue #356) | probe posted on #356 (20:32Z) | nothing in this swath blocks a first prompt; what it found that is ours: #298, `AT_HWCAP` = 0, no vDSO in guests | covered by steps 1, 3 and 5 |
| Guest vDSO wired into the warden, both architectures | #297 (the platform-x86 lead's; contains this swath's #305, now closed) | this swath's review posted at `101d32b`: one blocker (relative timeouts run long after a restore), fix offered on branch `platform-arm64-vdso-297-review-fixes` | the author has taken both offered fixes (as `ed72a509` and `ecdd943f`) and changed the fallback path; this swath's second look at the new head, CI green, the kernel lead's approval |
| Where the trap's time goes; feasibility of syscall-site patching on arm64 | branch `arm64-trap-split` (local until its pull request opens) | started | bench, design note `docs/designs/k3-patching-arm64.md`, pull request, native run asked on #14 |
| What CPU an arm64 guest sees and which state is preserved (SVE, PAC, HWCAP; issue #407 item 1) | branch `arm64-cpu-baseline` (local until its pull request opens) | started | facts, tests, policy; `[contract]` and `[platform]` pull requests |

Branch `platform-arm64-vdso-297-review-fixes` (on `origin`) holds the two commits offered to #297 and nothing else; it can go once #297 merges.

---

## Next steps, in order

1. **Land #322.** Done: merged as `ebf36dd`. The lead verified the reproducer on `main` at `1b8be57`: exit 5 twenty times out of twenty. Done when: `gh pr view 322` says merged, and on `main` in the container, with the busybox cache seeded (Traps), `cargo build --bin rvisor-warden && cargo xtask fixtures --arch arm64 && for i in $(seq 20); do RVISOR_PLATFORM=systrap timeout 10 target/linux-arm64/debug/rvisor-warden --run target/fixtures/aarch64-linux-musl/proc-model -- exit-group; echo "exit $?"; done` prints `exit 5` twenty times (the reproducer of #298).
2. **Close the page-fault gap from the platform side.** Docker half done by #485 (`3644f3d`): `map` 3.08–3.17 to 1.04–1.08 µs and the page-fault round trip 4.42–4.88 to 2.33–2.50 µs, back to back with no overlap, security review approved. It now waits only on the native run in issue #526. Before: `map` costs 5.08 µs against `protect` 0.99 µs on the native machine, and a lazy fault is one trap plus one `map`. Done when: `cargo bench -p rvisor-kernel-platform --bench trap_cost` shows the seccomp-trap `map` and page-fault rows lower than a baseline built from the commit before, in back-to-back runs with non-overlapping spread, and the security review of the change is posted. Then one native run of `trap_cost`, `runsc_scoreboard` and `cargo xtask bench runtime` from `main` (issue #526) re-measures the one row where arm64 loses to `runsc`.
3. **Get #269 merged** by the kernel lead, and **#297** once its blocker is fixed. Done when both are merged and, in the container, `cargo test -p rvisor-warden --test vdso_arm64` passes on `main`.
4. **Decide syscall-site patching on arm64** from the trap-cost split. Done when: `docs/designs/k3-patching-arm64.md` is on `main` with a recommendation, the bench it rests on runs with one command, and "Open" item 2 below has moved to "Made".
5. **Define the arm64 guest CPU baseline.** Done when: issue #407 item 1 is answered on the issue with a committed test; a test asserts that the guest's `AT_HWCAP`/`AT_HWCAP2` on arm64 equal the policy written in the handbook; a committed test shows which register state survives signal delivery, a move between stub threads, fork and restore; and `CpuFeatures` says what a snapshot needs of its host. The SVE half needs an SVE host (issue #14; whether CI's `ubuntu-24.04-arm` runner has SVE is not recorded, so a test relying on it reads `/proc/cpuinfo` first and says when it skips): the development machine has none.
6. **`MapSource::Device` on arm64 `SeccompTrapPlatform`** (issue #365; ptrace has it since the gpu swath's #364). Done in the pull request that edits this line: `caps().device_mapping` is `true`, and every `device_mmio` case runs on both arm64 backends. Done when: `tests/device_mmio.rs` runs each case on `SeccompTrapPlatform` too and `cargo test -p rvisor-kernel-platform --test device_mmio` passes in the container.
7. **arm64 KVM (K1, then K2).** Blocked: needs bare-metal arm64 or an arm64 host with nested virtualisation, and issue #229 says neither can be rented. Nothing is built; `src/kvm/` has no arm64 module.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **The seccomp-trap backend spins before it sleeps** (`SeccompTrapConfig::DEFAULT_SPIN_NS = 50_000`). Native machine: 2.36 µs against 9.93 µs per syscall trap without the spin, 8.50 against 24.03 µs per page fault; confirmed again in the `runsc_scoreboard` run (4.2x on `getpid`, no overlap). Reopen when vCPUs outnumber host cores: the spin burns a core while a vCPU waits, and no run so far had that.
2. **Two-thread hardened stub** (MM thread and vCPU thread under separate filters, read-only request page, sealed code): removing the hot-path FP copy made it faster than the unhardened version (Docker, section "Package K3"). #322 extends it to one thread per vCPU; its security reviews are on that pull request.
3. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3").
4. **`LinuxHost::dirty_pages` uses non-destructive `PAGEMAP_SCAN`** for anonymous and memfd regions and `pread64` for private file mappings. Native machine: it wins every anonymous and memfd row; the private-file rows overlap, so `pread64` stays there for simplicity.
5. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes for now.** Native machine: re-protecting written pages costs 16 to 17 µs per page there, against about 0.27 µs on the x86-64 development host. Cause not established; both machines are VMs.
6. **vDSO page layout:** one 64-byte `vvar` record, a guard page between the trampoline and the `vvar` page (Docker: 22.5 ns per call against 19.0 ns for the host's own vDSO).
7. **seccomp-trap `map`: backing descriptors cached in the stub, MM completion as one `pwrite64` byte** (#485, Docker section "cheaper `map`"). Both changes stay, with no overlap in five interleaved rounds. A device descriptor stays out of the cache and goes with each map; that costs 1.3 µs per device map (section "Device-descriptor mappings", arm64 rows) and keeps a stub from holding a device the warden unregistered.
8. **Installing a range beats one fault per page on every backend** (native: 1.85 against 10.53 µs per page on seccomp-trap). The policy is the kernel swath's (`rvisor-kernel-mm`); issue #326 handed it over and is closed.

### Open

1. **The page-fault row against `runsc`.** Settled by the native run in issue #526.
2. **Syscall-site patching on arm64 against plain `SECCOMP_RET_TRAP`.** arm64 is already ahead of `runsc` on the trap, and gVisor does not patch on arm64. Settled by step 4.
3. **`PtracePlatform` is 1.5x behind `runsc --platform=ptrace` on `getpid`** (native, 30.2 against 20.2 µs). Not investigated. Low priority: ptrace is the fallback backend.
4. **Cause of the arm64 `WP_ASYNC` re-arm cost.** Needs bare metal.
5. **Whether the spin default survives overcommit** (issue #407 item 2). The platform-x86 lead is building a bench that makes its own contention (branch `platform-x86-spin`); run it on arm64 when it lands.
6. **KVM on arm64** (K1 against K2 and against `runsc --platform=kvm`). Needs hardware.
7. **`USER_NOTIF` under an outer container filter:** an outer `SECCOMP_RET_ERRNO` filter (Docker's default, Kubernetes `RuntimeDefault`) pre-empts the slow path for a narrow set of `x0` values. Workers on plain VMs have no outer filter. An operations question for the control swath.

---

## Traps

- **Backticks inside a double-quoted shell string** run as commands. Bodies go through `--body-file` or a quoted heredoc.
- **Everything that can wait gets a `timeout`**: `docker run`, a guest run, `gh pr checks --watch`. A hung probe once held a run for ten hours.
- **`cargo xtask fixtures` downloads busybox with `curl`, and the development image has none** (issue #388). Seed `target/fixtures/downloads/<arch>-busybox-static-1.37.0-r14.apk` from the host; the checksum is checked there.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after merging `main`.
- **A constant number of counter ticks is not a time.** `CNTFRQ_EL0` is 24 MHz in the development VM and evidently much higher on CI's runner; a test that wanted a counter base in the future used 1,000,000 ticks and flaked there (issue #309, fixed in #386). Scale by the frequency.
- **A thread that must have run before an assertion** has to be waited for, not assumed scheduled (same fix).
- **THP `always` in the development VM:** any private anonymous mapping of 2 MiB or more without `MADV_NOHUGEPAGE` faults whole huge pages. `LinuxHost` advises it away; a native bench row there still benefits from THP, so say what THP was.
- **The Docker VM has 7.7 GiB.** Several agents building at once get exit 137; that is memory, not a code bug.
- **The arm64 kernel's signal path truncates `x0`:** under `PTRACE_SYSEMU` and under `SECCOMP_RET_TRAP`, an `x0` whose low 32 bits are -514 or -516 is rewritten on the way through `do_signal()`. Both backends carry a fix (unconditional `NT_ARM_SYSTEM_CALL = -1`; a trap tag plus `USER_NOTIF`). Do not simplify either away.
- **Stacked seccomp filters take the minimum action:** `TRAP < ERRNO < USER_NOTIF`.
- **Kick signal:** use 64 with `SA_RESTART` and drain with `rt_sigtimedwait`; a low-numbered signal pre-empts a pending `SIGSEGV` or `SIGSYS` and leaks a stale trap.
- **glibc's `rseq` registration is inherited across `clone`:** spawn stubs from a raw-cloned thread with no TLS, or the first return to user mode after unmapping the warden's memory faults.
- **GCC ignores `naked` on aarch64:** a C `_start` needs top-level `__asm__`.
- **With guest threads running in parallel, no reply the warden waits on may live in memory the guest can write** (issue #370 and the two security reviews on #322). A vCPU can also forge its own exit report: a `run()` return does not prove the guest stopped (issue #417, for the kernel swath's stop-the-world and snapshot paths).
- **Review findings that keep coming back:** references formed over shared pages (use raw pointers and volatile access); sealing a memfd that was ever mapped writable (populate it with `write`); keying watchers by raw descriptor numbers (reuse); tagged program counters in BPF range checks (compare the high word exactly); `options(nomem)` on a counter read; label collisions between `global_asm!` blocks in one codegen unit.
- **CI:** a pull request that touches only Markdown or `docs/` starts no run. A push cancels the previous run. When `main` is red, every branch that merged it is red for that reason.

---

## Asked of others, and owed

- **kernel:** merge #269; #297 needs the kernel lead's approval too, and the offered fix for its blocker touches `rvisor-kernel-sys` and `rvisor-kernel-fs`; issue #268 (live restore drops signal handlers) is theirs and open.
- **platform-x86:** #297 is theirs to bring to green; issue #407 is theirs to us (step 5 and "Open" item 5). Told on issue #7: what #214 changed in the shared scoreboard (one x86-64 run would confirm it), and that their vDSO test has the writer-thread flake #386 fixed on arm64.
- **devex:** `curl` in the development image (issue #388).
- **gpu:** this swath approved the arm64 side of #364 (merged); the seccomp-trap half on arm64 is step 6.
- **orchestrator (issue #14):** native arm64 runs on request, served so far within the hour. Bare-metal arm64 with KVM is not to be had; step 7 and "Open" items 4 and 6 wait on it.
