# K3 on arm64: Syscall-Site Patching vs Plain `SECCOMP_RET_TRAP`

**Status:** measurement and feasibility note for open decision 4 in `docs/roadmap/platform-arm64.md`. Nothing here is built into `SeccompTrapPlatform`.
**Owner swath:** `platform` (arm64).
**Companion benchmark:** `crates/rvisor-kernel-platform/benches/trap_split.rs` (`cargo bench -p rvisor-kernel-platform --bench trap_split`). Results: `crates/rvisor-kernel-platform/BENCHMARKS.md`, section "arm64 trap-cost split and syscall-site patching ceiling". Every number below is from that section: an Apple M3 Pro running Linux 6.12 in Docker, a shared and busy VM. Native numbers are owed.

---

## 1. Where the arm64 trap's time goes

Five-run medians, ns per `getpid` round trip, spinning hand-off (`spin_ns = 50 us`):

| Part | ns | Share of the whole |
|---|---:|---:|
| Trap and `SIGSYS` delivery to the stub handler (K3 - K5) | 288 | 33 % |
| `rt_sigreturn` (K5) | 227 | 26 % |
| Stub handler's register work (K4 - K3) | 14 | 2 % (inside the spread) |
| Hand-off between stub and warden processes (H1) | 270 | 31 % |
| Rest of `Platform::run` and noise (F1 - K4 - H1) | 83 | 9 % (per-run -310 to 139) |
| **Whole `SeccompTrapPlatform::run` (F1)** | **882** | |
| Native `svc` (K0) | 140 | |

The seccomp filter (13 ns, a second one 4 ns) and live NEON state (16 ns) are inside the spread. The `SIGSYS` frame here holds one 528-byte `fpsimd` record and nothing else, guest FP writes or not; this CPU has no SVE, so whether an SVE host adds an `sve` record with register payload is open (the bench's K0s/K3s rows run only on SVE hosts).

So about 59 % of the trap is the kernel's signal round trip, the part patching removes; the hand-off stays.

## 2. The ceiling, and what the prototype is and is not

Row P1 is a patched site: the guest's `svc #0` replaced by `b` to a trampoline that takes the hand-off directly. It measures **274 ns against 882 ns** for the whole trap (3.2×), and is indistinguishable from the bare hand-off (H1, 270 ns).

What it is:

- the guest loop `mov x8, #172; b tramp; b loop`, the `b` standing where the `svc #0` was;
- a trampoline in the same page that uses only `x8` until it has saved everything else: `sub x8, x8, #172; cbnz x8, slow` (flags untouched), a one-register trylock (`swpal x8, x8, [x8]` with free = lock + 1 and held = lock, released with `dmb ish; stur x8, [x8, #-1]`), then `x0`-`x30`, `sp`, the return pc, `nzcv` and `tpidr_el0` into the shared register area, the same publish / wake / spin / `FUTEX_WAIT` sequence as the stub's command loop, a full restore, `mov x8, #172` and `b` back;
- a warden side that mirrors `wait_for_state_inner`, `read_exit_state`, `write_resume_cmd` and `signal_cmd_to_stub`.

What it is not:

1. **No per-thread lookup.** One thread, so the trampoline finds its register area at a fixed address (`adr`). A real one has to find the calling vCPU's area without a free register (section 3.3); that is the hard part and costs something P1 does not contain.
2. **No `Platform::run` bookkeeping.** F1 includes `run()`'s locks, kick handling and `run_gen` publication; P1's warden is a bare loop. That cost (about 83 ns here, unresolved) stays with patching.
3. **Not the real stub.** The prototype child is a fork of the bench with no seccomp filter of its own, no MM thread and no hardening; the trampoline sits in ordinary memory next to the site, which `ARM64_LAYOUT` does not allow (section 3.1).
4. **Fixed return.** It always returns to the site + 4. A syscall that changes the pc (`rt_sigreturn`, `execve`, signal delivery on return) needs another exit (section 4).
5. **Spinning on both sides,** bounded by `spin_ns` and then futex, as the real backend; under CPU pressure both cost what the real spin costs (issue 407).

With one filtered `gettid` for the lookup (about K2 = 153 ns here) and the `run()` bookkeeping, a real patched site would be about 510 ns, 40 % under F1 on this VM. That is an estimate from parts, not a measurement.

## 3. Feasibility, checked

### 3.1 Redirecting the site

AArch64 has no memory-indirect branch. A 4-byte instruction can reach another place only as `b`/`bl` (±128 MiB), or `br`/`blr` through a register that already holds the target. `adr` reaches ±1 MiB and `adrp` ±4 GiB, each needing a register.

- **Replace the `svc #0` alone with `b tramp`.** No register is touched, and a branch to the site or to the site + 4 lands on a whole instruction either way (fixed-width instructions: no torn pair as on x86-64). The trampoline must be within ±128 MiB of the site.
- **Replace the pair `mov x8, #nr; svc #0` with `movz x8, #K, lsl #32; br x8`.** That reaches `stub_reserved` (`K` in `0x7f00..0xffff`), but the return needs a register again, so `x8` would come back holding an address, and both libcs declare `x8` an input of their `svc` asm (not clobbered), so the compiler may rely on it after the call. A guest branch to the old `svc` slot would also execute `br x8` with whatever `x8` holds. And the pair is rarely adjacent: in the static busybox 1.37 (musl) binary, 54 of 246 `svc` sites have `mov x8, #imm` right before them (236 set `x8` from an immediate within 16 instructions); in a Go 1.25 binary 30 of 37, but Go's general `internal/runtime/syscall.Syscall6`, the path `read`/`write`/`epoll` take, loads `x8` from the stack (`ldr x8, [sp, #8]`). (Counts from a heuristic scan of `objdump -d` output over those binaries, fall-through path only; the scan script is not committed.)

So the shape is `svc #0` → `b`, which needs trampoline code within ±128 MiB of every patched site. `ARM64_LAYOUT` (Rule H2) has nothing there: `low_reserved` is `[0, 64 KiB)`, below a host's `vm.mmap_min_addr` (32768 in the Docker VM here) for half or all of it; static ELF text sits at `0x40_0000`, PIE executables at `default_pie_base = 0x5555_5555_0000`, libraries just below `default_mmap_top = 0x7EFE_0000_0000`, and `stub_reserved` starts at `0x7F00_0000_0000`. A trampoline page placed in free guest address space would be visible to the guest (`MAP_FIXED_NOREPLACE` would fail where Linux succeeds, hint-less `mmap` would land elsewhere) and would differ between platforms. **What would be needed:** a `[contract]` change to `rvisor-kernel-arch` adding fixed trampoline windows, reserved on every platform so guest addresses stay identical: for example 128 MiB just below `default_pie_base`, 128 MiB above `default_mmap_top` (inside the gap below `default_stack_top`), and a low window above `mmap_min_addr` within reach of `0x40_0000`. Sites outside every window stay on `SIGSYS`. Not proposed here.

### 3.2 Free registers at a syscall site

None, in general.

- **Linux arm64 syscall ABI:** number in `x8`, arguments `x0`-`x5`, result in `x0`; the kernel preserves every other register and `NZCV`.
- **musl 1.2.5** (`arch/aarch64/syscall_arch.h`): `register long x8 __asm__("x8") = n` as an input, clobbers `"memory", "cc"`. Its cancellable path (`__syscall_cp_asm`) does `mov x8, x1; ...; svc 0` and its cancellation handler compares the interrupted pc against `__cp_begin`/`__cp_end`.
- **glibc 2.41** (`sysdeps/unix/sysv/linux/aarch64/sysdep.h`): `x8` as an input, clobbers only `"memory"`, so `NZCV` may be live across a glibc `svc`; `syscall()` does `uxtw x8, w0`; `__syscall_cancel_arch` does `mov x8, x1` between `__syscall_cancel_arch_start`/`_end` labels used the same way as musl's.
- **Go** (internal ABI: `R18` reserved for the platform, `R26` closure context, `R27` assembler temporary, `R28` the current goroutine, `R29` frame pointer, `R30` link register): its syscall wrappers are leaf functions that return with `ret`, so `x30` is live after the `svc` (31 of 37 sites by the scan; 23 of 246 in busybox), which rules out `bl`. Go saves the caller's frame pointer *below* the new stack pointer (`stur x29, [sp, #-8]`, 1,996 occurrences in the Go 1.25 binary) and goroutine stacks are small with other objects next to them, so the trampoline may not write below `sp` either; AAPCS64 has no red zone.
- **`x16`/`x17`** (intra-procedure-call scratch) were dead after the `svc` on the fall-through path at 171 of 246 busybox and 34 of 37 Go sites and unknown at the rest; that is not a guarantee, and compilers allocate them freely inside a function.

What works: `x8` is free on entry by specialisation, because the trampoline is per site and knows which numbers it has seen there: `sub x8, x8, #nr; cbnz x8, slow` uses no flags, and `mov x8, #nr` puts it back. Sites with several numbers (Go's `Syscall6`) get a chain of such tests. Everything else, `NZCV` included, must be saved before use and restored, which the prototype does. With `x8` alone a trampoline can take a scratch slot with one `swpal` (LSE, ARMv8.1, present on Neoverse and Apple cores, absent on Cortex-A72-class cores; the encoding of "free" as slot + 1 and the release as `stur x8, [x8, #-1]` need no second register), which is the trick proposed in gVisor issue 13362.

### 3.3 Per-thread state when `TPIDR_EL0` belongs to the guest

This is the blocker. A scratch slot holds registers but does not say which vCPU is calling, and the warden needs that to answer the right `run()`.

- `TPIDR_EL0` is the guest's thread pointer, and guests set it without a syscall (musl's `__set_thread_area` is `msr tpidr_el0, x0`), so the warden cannot keep a table of its values current. Pure Go never writes it (no `msr tpidr_el0` in the Go 1.25 binary; its `clone` passes no TLS), so every thread of a Go guest carries the same value. Giving each guest thread a distinct value at `clone` would break Linux semantics (a child without `CLONE_SETTLS` inherits its parent's value), and a guest can read it.
- `TPIDRRO_EL0` is written only by the kernel. `TPIDR2_EL0` exists only with SME and belongs to the SME lazy-save ABI. There is no counterpart of x86-64's spare `%gs`.
- After pull request #322 every vCPU of a space is its own thread group in one shared `mm`, so no address differs per thread; the signal path finds its slot from `sp` on the slot's own sigaltstack, which a branch-entered trampoline does not have.

Ways out, each with a cost: (a) a `TPIDR_EL0`-keyed table refreshed by the warden on every slow trap, falling back to `svc` on a miss or a duplicate; it never helps pure Go. (b) After saving registers into a scratch slot, branch (now with registers to spare) to stub code in `stub_reserved` that issues `gettid` from inside the filter's allowed window and maps the tid to the vCPU; robust for every guest, one filtered `svc` (about 153 ns here) per syscall, and its return path is a `br` to a per-site epilogue `mov x8, #nr; b site + 4` in the trampoline window. (c) A host kernel interface to set `TPIDRRO_EL0`, which does not exist.

### 3.4 Threads at, or jumping into, a patched site

- **Writing the patch.** `svc` and `b` are both in the Arm architecture's list of instructions that may be modified while other threads execute them, so a single aligned 4-byte store is seen as either the old or the new instruction (from the architecture manual's concurrent modification rule; not tested here). Another thread then runs the old `svc` (the normal trap, still correct) or the new `b`. The instruction cache still needs `dc cvau` / `ic ivau` / `dsb ish` / `isb`; writing through `/proc/<stub>/mem` with forced copy-on-write lets the kernel do that maintenance and keeps the backing `memfd` untouched (to verify when built).
- **A thread parked in the warden** from the old path has pc = site + 4 and resumes after the site, unaffected.
- **A branch to the site** executes `b tramp`, where the `x8` test sends any number the trampoline does not know to the slow path; a branch to site + 4 is unchanged.
- **Inside the trampoline:** a host signal (`KICK_SIG`, from #322's kick) can land before the registers are saved; the stub handler must recognise a pc in a trampoline window and neither report those registers as guest state nor resume the guest there. Trampoline pages can be retired only after every vCPU of the space has passed a `run()` boundary since the site was unpatched.
- **What the guest sees** is unchanged where the warden reports it: the trampoline saves pc = site + 4 and `x8` = the number, exactly what the `SIGSYS` path reports, so the warden's signal and restart emulation (and musl's and glibc's cancellation pc ranges) behave the same. Guest code that reads its own text through its mapping would see `b` instead of `svc`, as on x86-64.

### 3.5 Snapshots stay unpatched

The stub maps guest memory `MAP_SHARED` from the backing `memfd`s (`MAP_SHARED_FIXED` in `systrap/arm64.rs`), so a patch written there would land in the snapshot and in every space sharing the region. Patched text pages must be remapped `MAP_PRIVATE` in the stub before the write, only for pages no guest mapping can write; a later `mprotect(PROT_WRITE)` or a shared writable mapping of the page unpatches it first. The trampoline windows are not guest regions, the reported registers are the unpatched ones (3.4), so a snapshot taken on a patched stub restores on any platform as an unpatched guest.

### 3.6 Why gVisor does not do it on arm64

`~/proj/gvisor/pkg/sentry/platform/systrap/usertrap/usertrap_arm64.go` only says patching "is not supported on arm64". The reason is written down by a gVisor maintainer in gVisor issue 13362 ("Missing systrap system call patching on ARM64", opened 2026-06-04): after the jump "the stub thread won't be able to find its thread stack which it can use to save the current context's state. On x86 we use the GS register, which is basically unused by userspace applications on Linux ... We don't have a similar hack for ARM." The thread then works through `x8` specialisation, the `swpa` trylock table and a `TPIDR_EL0` hash; the maintainer calls the last "a deal breaker for Go processes" and asks for per-runtime hit-rate measurements before any of it; the issue was still open, with no implementation, at its last comment (2026-09-16).

## 4. Recommendation

**Do not build it now.** The ceiling is real (608 ns of 882 saved at the platform layer on this VM, an estimated 370 ns with a robust per-thread lookup), but the arm64 version needs a `[contract]` layout change, a per-thread lookup that costs a syscall or fails for Go, a private-text remap in the stub, trampoline-aware signal handling, and a second exit path for syscalls that change the pc. That is far more than the x86-64 version, for a win of uncertain size end to end.

What would have to be true first:

1. **Native split.** `trap_split` on native arm64 (requested on GitHub) shows the kernel part still dominating there. The rented Neoverse-V1 machine had a 230 ns native `svc` and a 2.36 µs trap, so the split there may look different.
2. **It matters end to end.** A warden-level profile (`cargo xtask bench runtime` on `SeccompTrapPlatform`) shows the platform trap is a large share of a syscall-heavy guest's cost once the warden's own dispatch is counted.
3. **#322 is on `main`,** so the lookup is designed against the real multi-vCPU stub.

If those hold, the smallest production shape is: patch only `svc #0` to `b` for hot sites (warden-chosen after N traps, never on request from guest memory) whose page lies in a new fixed trampoline window of `ARM64_LAYOUT`; per-site trampoline with `x8` specialisation; `swpal` scratch slot; `gettid` lookup in stub code in the vCPU filter's window; return by `br` to the per-site epilogue `mov x8, #nr; b site + 4`; `rt_sigreturn` from a stub-built frame (K5, about 227 ns here) when the warden changes the pc; private remap of patched pages; everything else stays on `SIGSYS`. Start with static non-PIE guests, where the text is a few MiB from a low window.
