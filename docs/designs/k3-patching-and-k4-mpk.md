# Non-KVM Syscall Acceleration: K3 Syscall-Site Patching (`usertrap`) and K4 (In-Process MPK/PKU)

**Status:** Production K3 patching is built in `SeccompTrapPlatform` and measured in the platform and in the warden beside `runsc` (section 3, "Measured"). K4 stays a prototype measurement.
**Owner swath:** `platform` (`rvisor-kernel-platform`).
**Companion benchmark:** `crates/rvisor-kernel-platform/benches/k3_patch_and_k4.rs` (`cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4`). Results: `crates/rvisor-kernel-platform/BENCHMARKS.md`, section "Without KVM".

---

## 1. Motivation

Unpatched `SeccompTrapPlatform` handles every guest `syscall` as `SECCOMP_RET_TRAP` -> host kernel builds a signal frame and delivers `SIGSYS` -> stub handler hands registers to the warden over shared memory -> `rt_sigreturn`. It measures about 1.5 µs per `getpid` at the platform layer (`BENCHMARKS.md`, `runsc_scoreboard` and `trap_cost`, where `runsc --platform=systrap` measures 2.1 µs), and 1.86 µs in the full warden against 2.79 µs for `runsc` in one `cargo xtask bench runtime` run on a busy host (issue 172; not yet recorded in a BENCHMARKS.md). How that time splits between signal delivery, the shared-memory handshake and `rt_sigreturn` has **not** been measured.

Two ways to avoid `SIGSYS` + `rt_sigreturn` without KVM:

- **K3 syscall-site patching (`usertrap`)**: rewrite hot guest syscall sites, inside the separate stub process, into a jump to stub code that speaks the shared-memory protocol directly. The guest stays in its own process.
- **K4 (in-process + MPK/PKU)**: run the guest in the warden's process and hide warden memory behind protection keys.

## 2. What the prototype measures, and what it does not

The benchmark's patched row is a hand-built stand-in, not the production design. Known limits (independent review on PR #253):

1. **Not like-for-like.** The unpatched row runs the full `SeccompTrapPlatform::run` path; the patched row is a hand-written register loop against six handlers that return constants, and there is no control run of the same prototype with patching off. So the ratio between them cannot all be credited to removing `SIGSYS`. The `runsc` row runs the full Sentry, unpatched (the guest's hot site, `mov %rdi,%rax; syscall`, is a shape gVisor's patching skips).
2. **Patching shape is unsafe for production.** The prototype relocates the instruction *after* `syscall` and jumps with `e9 rel32`. Nothing checks whether a branch targets that following instruction, and only the patching thread's saved `rip` is fixed up, so a second thread waiting at the same site would resume inside the new `jmp`.
3. **Layout.** The trampoline and its shared page sit at `0x80_0000`, ordinary guest address space outside every reserved hole of `X86_64_LAYOUT`.
4. **Weaker stub.** The prototype stub is a `fork()` of the warden: it inherits warden memory, fds and writable views of the backing memfds, its seccomp filter allows `mprotect`/`rt_sigreturn` from any address above 4 GiB, and its `SIGSYS` handler applies a patch request read from guest-writable shared memory. The production `SeccompTrapPlatform` stub has none of these properties, so the prototype's "boundary preserved" holds only for the production design below, not for the code measured.
5. **Both sides spin without bound**, so each patched vCPU burns two cores. Under heavy host load the patched row moved from 48-90 ns (quiet) to 213-1,036 ns (review runs at load average 31 on 32 threads).
6. The trampoline's `cmp` changes `rflags`; registers modified are `rax`, `rcx`, `r11` and the flags.

What it does show: once the trap is a plain jump plus a shared-memory handshake with a spinning peer, the platform floor drops from microseconds to tens or hundreds of nanoseconds on this host.

## 3. Production K3 design (built in `SeccompTrapPlatform`)

Follows gVisor's `usertrap` (`pkg/sentry/platform/systrap/usertrap/usertrap_amd64.go`). Code: `crates/rvisor-kernel-platform/src/systrap/x86_64.rs`, module docs "Syscall-site patching". It needs `FSGSBASE`. `SeccompTrapConfig::patch_threshold` (default 16 traps, `0` = off, `RVISOR_SYSTRAP_PATCH=0` for the default config) switches it.

- **What is patched.** Only the 7-byte `mov $nr, %eax; syscall` (`b8 imm32 0f 05`), with `nr <= 0xffff`, both instructions in one page, on a page the warden mapped exactly `R|X` from a backing that has no writable mapping in any space. It becomes `jmp *disp32` (`ff 24 25 disp32`) through slot `i` of the jump table at `USERTRAP_TABLE = [0x6_0000, 0x7_0000)` (`[contract]` PR #259; mapped read-only on first use). Bits 16..24 of every slot address are `0x06`, so `site + 5` holds an invalid opcode.
- **Decisions come from the warden.** It counts `SIGSYS` exits per site and patches at the threshold. It checks the site against its own mapping table (kept from `map`/`protect`/`unmap`) and against bytes it `pread`s from the backing. It never acts on a request read from guest-writable memory.
- **Stub-private copies.** The patched page is a slot of a per-space usertrap memfd (jump table, trampolines, page pool). The stub maps it from an `O_RDONLY` fd, so `VM_MAYWRITE` is clear. Backing memfds and snapshots never see patched bytes. `protect` over a patched page maps the backing back before changing protection. `map`/`unmap` over it forget it, and a failed `map`/`unmap` maps the backing back. A writable mapping of the same backing page in any space drops every copy (platform-wide index by backing page). A new copy enters that index before the other spaces are checked, so a writable mapping made during a patch still finds it. Only shared-memfd backings are patched. A private-file page may hold the guest's CoW writes, which a copy made from the file would undo.
- **Limitation: a patched page behaves as if CoW'd at patch time** (gVisor's behaviour too). Writes the warden makes into the backing in place, not through a mapping, are not seen by the copy until the page's mapping changes. Examples: kernel-mm `write_file` (`write(2)`/`pwrite(2)`) into a page-cache frame that is mapped, or a future `PTRACE_POKETEXT`. For a `MAP_PRIVATE` file mapping this is POSIX-tolerable; for `MAP_SHARED` it breaks Linux semantics. Pages the platform can see mapped writable anywhere are never patched. A "backing range written" invalidation hook that kernel-mm would call is a `[contract]` change and is tracked by the lead.
- **Patching replaces the whole page in one `mmap`, not staged in-place writes** (deviation from gVisor). The warden copies the current page, writes the jump into the copy, and has the MM thread map the copy over the old page. No thread can execute a half-written instruction. A thread that ran the old `mov` and then fetches `site + 5` from the new page hits `#UD` with `rax = nr`. gVisor's in-place stage 2 can let a thread decode `mov` with a torn immediate, which is why gVisor restarts at the site instead. With the page swap, `#UD` at `site + 5` of a patched site always means "the syscall in `rax`". That covers both the race and a guest jumping to the old `syscall` (test `systrap_x86_64_ut_jump_into_patched_site_runs_the_syscall`). Cost: one `mmap` RPC (~2 µs) per patch.
- **Per-site trampoline** (16 bytes, read+exec in the stub region): `movabs rcx, (nr << 48) | (site + 7); jmp __rvisor_stub_ut_entry`. `rcx` is dead by the syscall ABI, so the shared entry needs no other register to know the syscall and the return address. Trampoline and table slots are never reused.
- **Finding the thread.** With patching on, a guest `gs_base` of 0 is virtualised as hardware `%gs` = this thread's `VcpuShm` page. The trap path reports it as 0 and the resume path puts it back. The entry checks `rdgsbase` against the `VcpuShm` array (base from the read-only page). It saves and restores flags with `lahf`/`seto` and `add al, 0x7f; sahf`, so it needs neither the guest stack nor rflags. Any other `%gs` (a guest that called `arch_prctl(ARCH_SET_GS)` or ran `wrgsbase`) raises `#UD` at `__rvisor_stub_ut_fallback` with flags restored. The warden then decodes the syscall from `rcx`. Such guests keep working through the trap path. Known difference: a guest that runs `wrgsbase(0)` and then dereferences `%gs` sees its `VcpuShm` page after its next trap.
- **Registers.** The patched exit reports exactly what a trapped syscall reports: `rip = rcx = site + 7`, `r11 = rflags`, `rax = orig_rax = nr`, the same selectors and bases (test `systrap_x86_64_ut_patched_registers_equal_trapped_registers` compares full `UserRegs` and FP state). FP state stays in registers on the patched path: `CMD_GET_FP` is `fxsave64`, `CMD_SET_FP` is `xrstor64` with `XSTATE_BV = 3` (the frame path's semantics). Resume restores everything through a small stack at the top of the thread's own page and `jmp gs:[ut_ret]`. A new non-zero `gs_base` or `TF` resumes through `ud2`, the signal handler and `rt_sigreturn`.
- **Signals.** Signals stay unblocked on the patched path (blocking them would cost `rt_sigprocmask`). A `KICK_SIG` that lands in stub code is latched in `VcpuShm` and reported as `Exit::Kicked` with the resume registers at the next resume. `CMD_DRAIN_KICK` clears it. From the command loop's return to the guest (the latch check, both resume paths, the slow-resume `ud2`; a unit test checks the range from the asm symbols), the handler reports it at once. A latched kick while the stub thread is `RUNNING` in the command loop (a guest that jumped there) is also reported, so a guest cannot make itself unkickable. With `TF`, a `SIGTRAP` at a trampoline entry is reported at the site. Resuming with `TF` at a patched site runs its `mov` in the warden and resumes at `site + 5`, which skips the single-step stop after the `mov`.
- **Spinning.** The patched path uses the same command loop as the trap path: spin for `spin_ns`, then futex, on both sides.
- **Isolation.** The patched path executes no new syscall (only the vCPU-window `futex` the trap path already reaches). It adds no writable or executable mapping the guest can change. Every shared page stays untrusted: anything a guest forges there (exit kind, registers, the kick latch, a `%gs` aimed at another thread's `VcpuShm`); MM RPC results, including the patch swap, come back from Thread 0 over the reply channel PR #323 introduced misroutes only its space's syscalls or kills its own stub. The pool is per space.

**Measured.** Platform (`crates/rvisor-kernel-platform/BENCHMARKS.md`, `systrap_mt`, commit `00810a1`, five runs on a loaded host): single-vCPU `getpid` p50 is 2.01 µs (1.85–2.05) off and 0.58 µs (0.34–1.07) on. Eight vCPUs in one space run 0.59 M/s off and 2.52 M/s on (medians; the ranges touch at the low end). Warden (`crates/rvisor-bench/BENCHMARKS.md`, `cargo xtask bench runtime`, commit `6edcb41`, five interleaved pairs, load 19–20): the scoreboard's new libc-shaped `getpid` row (`mov $39, %eax; syscall`) measures 1,724 ns off and **350 ns** on (319–577), against `runsc --platform=systrap` 534 ns (457–693), which patches that site too. The scoreboard's original row compiles to `mov %rsi,%rax; syscall`, which neither runtime patches; it stays at about 1.8–1.9 µs for rvisor and 2.6 µs for `runsc`. The section-3 "done when" holds for patchable sites (median well below 1.86 µs). Unpatchable sites may cost slightly more with patching on (hit counting; not settled).

## 4. K4 (in-process + MPK/PKU) and its security trade-off

- **Hardware here:** Hyper-V masks PKU on this host (`CPUID(7,0).ECX PKU=0 OSPKE=0`, `SYS_pkey_alloc(0, 0)` returns `ENOSPC`), so real `WRPKRU` cost cannot be measured; the benchmark runs it automatically on a host with `OSPKE=1`. What is measured is a lower bound: the guest in-process with patched sites calling a Rust handler, saving 16 XMM registers, **without** `WRPKRU` and **without** isolation (3.6 ns). The XMM save ignores AVX upper halves, and with real keys the prototype would protect only its one state page, so a future `WRPKRU` row would measure cost, not isolation.
- **`WRPKRU` is unprivileged:** any guest JIT, native extension or ROP gadget containing `0f 01 ef` can clear the key and read or write all warden memory. Preventing that means scanning and rewriting every executable page, which breaks JITs and self-modifying code.
- **One process:** a compromised guest thread owns the whole sandbox kernel (tables, host fds, credentials), and live warden upgrade (M8) can no longer swap a separate warden process.
- **Conclusion:** not for multi-tenant hosts without an outer VM boundary.

## 5. Measurement summary (`931ae5a`, 5 quiet runs, `--release`; guest then 9,728 B)

| Runtime / mechanism | `getpid` median (min-max) | Trust boundary |
|---|---:|---|
| native Linux | 78.8 ns (78.2-79.8) | host kernel |
| `runsc --platform=systrap` (`release-20261123.2`), unpatched | 2,246.7 ns (2,140.3-2,285.6) | separate stub process, full Sentry |
| rvisor K3 unpatched (`SeccompTrapPlatform`) | 1,513.8 ns (1,456.0-1,539.7) | separate stub process |
| rvisor K3 patched, prototype (see section 2) | 78.6 ns (48.6-89.5) | prototype stub (weaker than production) |
| rvisor K4 with hardware `WRPKRU` | empty: `PKU=0 OSPKE=0` on this VM | single process |
| rvisor K4 lower bound, no `WRPKRU` | 3.6 ns (3.6-3.6) | single process, no isolation |

`scoreboard_guest.c` has changed on `main` since `931ae5a` (now 9,760 B, 16 sites patched in K4); the table is not re-measured at the new guest.

**Interim decision:** build production K3 patching (section 3) for non-KVM hosts; do not build K4 for multi-tenant hosts. Settled when the production patching lands and is measured in the warden against `runsc` in one run. Reopen K4 only for single-tenant or outer-VM deployments after a bare-metal `OSPKE=1` measurement and an explicit security sign-off.
