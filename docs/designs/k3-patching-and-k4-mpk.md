# Non-KVM Syscall Acceleration: K3 Syscall-Site Patching (`usertrap`) and K4 (In-Process MPK/PKU)

**Status:** Prototype measurement only. The decision below is **interim**: it says which direction to build, not how much it wins in the real warden.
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

## 3. Production K3 design (to build in `SeccompTrapPlatform`)

Follow gVisor's `usertrap` (`pkg/sentry/platform/systrap/usertrap/usertrap_amd64.go`):

- Patch only the 7-byte pair `mov $nr, %eax; syscall` (`b8 imm32 0f 05`) into `jmp *abs32` (`ff 24 25 <disp32>`). The jump table lives in `USERTRAP_TABLE = [0x6_0000, 0x7_0000)` inside `X86_64_LAYOUT.low_reserved` (`[contract]` PR #259): below 2 GiB, above the host's default `mmap_min_addr`, never a guest mapping. Each table slot points at per-site stub code in `stub_reserved` that knows the syscall number and return address.
- Bits 16..24 of every table address are `0x06`, an invalid opcode in 64-bit mode: a guest jumping to the old `syscall` offset (`site + 5`) executes `06` and takes `#UD`, which the platform recognises from its patch map and turns into the original syscall. Write the patch in stages with a leading `0x06` byte so racing threads fault rather than run a torn instruction.
- Patched bytes go only into stub-private copies of text pages (`MAP_PRIVATE`), so backing memfds and snapshots stay unpatched (Rule H2 portability); a later guest `mprotect(PROT_WRITE)` on a patched page drops the private copy.
- Per-thread state is found without touching guest registers or stack (gVisor uses `%gs`; it depends on the multi-vCPU stub thread model being built now).
- Patching decisions are made by the warden, never from requests read out of guest-writable memory; the vCPU thread's seccomp filter keeps `mprotect` off the vCPU thread.
- Spin with a bound and fall back to futex, as the unpatched path does.

Done when the warden's `getpid` (`cargo xtask bench runtime --warden-bin target/release/rvisor-warden`) drops well below the unpatched warden figure (1.86 µs in the one run on issue 172) with the existing acceptance tests passing, measured in the same run as `runsc`.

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
