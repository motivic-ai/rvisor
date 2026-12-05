//! Linux x86-64 `SECCOMP_RET_TRAP` (`SeccompTrapPlatform`) execution backend.
//!
//! Architecture overview:
//! - Each guest `SpaceId` owns an isolated stub child process: Thread 0 (MM
//!   thread, serves map/protect/unmap and clones vCPU threads) plus one vCPU
//!   thread per concurrently running vCPU, up to `MAX_VCPU_THREADS`. Its
//!   entire footprint (sealed RX PIC text, read-only `MmReqPage`, RW
//!   `ProcShm`, per-thread RW `VcpuShm` pages, per-thread 60 KiB
//!   `sigaltstack`s each above a guard page, MM stack, `PROT_NONE` gaps) lives strictly inside
//!   `X86_64_LAYOUT.stub_reserved`. All mappings outside the stub window are
//!   unmapped before seccomp installation and guest entry.
//! - Stub processes are forked by a process-lifetime raw-cloned spawner thread
//!   (`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS(0)`)
//!   with all maskable signals blocked and `rseq == NULL`. Zero compiled Rust
//!   code executes in the post-clone child before pivoting to the PIC stub
//!   entry inside `stub_reserved`.
//! - The shared PIC stub code `memfd` is sealed with
//!   `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` before any stub
//!   maps it `MAP_SHARED | PROT_READ | PROT_EXEC`, so Linux clears `VM_MAYWRITE`
//!   and rejects any guest `mprotect(..., PROT_WRITE)` attempt with `EACCES`.
//!   The per-space `MmReqPage` (MM RPC arguments, immutable `has_fsgsbase` and
//!   `spin_tsc`, and every in-memory argument of the vCPU-thread boot path) is
//!   mapped `PROT_READ` only in the stub via an `O_RDONLY` fd (`VM_MAYWRITE`
//!   cleared) and `PROT_READ | PROT_WRITE` in the warden.
//! - The PIC stub text is partitioned into three strictly ordered regions:
//!   1. Bootstrap-only (`[__rvisor_stub_code_start .. __rvisor_stub_mm_start)`):
//!      Thread 0 before any filter exists; never allowed by a runtime filter.
//!   2. MM-thread runtime (`[__rvisor_stub_mm_start .. __rvisor_stub_vcpu_start)`).
//!   3. vCPU-thread runtime (`[__rvisor_stub_vcpu_start .. __rvisor_stub_code_end)`).
//! - Seccomp filters are per thread, inherited at `clone`, and can only be added to.
//!   Thread 0 installs the MM-thread filter at bootstrap: `[mm_start + 2 .. vcpu_start)`
//!   allows `{futex, mmap, mprotect, munmap, recvmsg, close, dup3, exit_group,
//!   sigaltstack, rt_sigsuspend}`, `pwrite64` on the reply fd, `clone` with exactly `VCPU_CLONE_FLAGS` and
//!   `prctl(PR_SET_SECCOMP)`; `[vcpu_start + 2 .. code_end)` allows only
//!   `{rt_sigreturn, futex, rt_sigtimedwait, exit_group}` (plus `arch_prctl` without
//!   `FSGSBASE`) and kills the process otherwise; everything else traps, which on
//!   Thread 0 (every signal blocked) kills the process.
//! - vCPU threads are created only by Thread 0:
//!   - Slot 0 is cloned in `__rvisor_stub_entry` right after `BOOT_SIG` and `PR_SET_NO_NEW_PRIVS`
//!     (with its guard page already `PROT_NONE` from child bootstrap and zero guest code mapped),
//!     so its `sigaltstack`, self-`tkill(gettid(), BOOT_SIG)`, `rt_sigsuspend`, and standalone
//!     vCPU BPF JIT run in parallel with Thread 0's `munmap`, `SIG_DFL` resets, remaining 7
//!     `rt_sigaction`s, and `mm_bpf` JIT. It installs `standalone_vcpu_bpf` (equivalent to
//!     `mm_bpf` + `vcpu_bpf`) before publishing `STATE_STUB_READY`. `StubProcess::spawn` adopts
//!     slot 0 without sending `BOOT_SIG` or waiting for `STATE_STUB_READY`; `ensure_slot0_ready`
//!     waits for `STATE_STUB_READY` before slot 0's first `run` or before `create_thread` spawns
//!     slot 1+. This holds for every stub, including restored spaces: every stub starts from `spawn`.
//!   - Slots 1+ are cloned on demand via `CMD_CLONE_VCPU` (a warden RPC through the RO page),
//!     inheriting the MM-thread filter. The new thread runs register- and RO-page-only code:
//!     `sigaltstack`, then `rt_sigsuspend` until the warden's process-directed `BOOT_SIG`
//!     (blocked on every other thread) enters the signal handler, which installs `vcpu_bpf`
//!     (lazily populated in the RO page on first slot 1+ creation) to withdraw the MM-window
//!     permissions.
//! - The signal handler finds its thread's `VcpuShm` slot from `rsp`: the kernel
//!   always delivers onto the thread's own altstack, and a guard page under each one
//!   keeps every frame inside its 64 KiB stride, so `(rsp - altstack array) >> 16` is
//!   the slot, independent of guest-writable memory and guest registers. Slot 1+ creation
//!   completes only once `/proc/<pid>/task/<tid>/status` reports the thread's vCPU filter.
//! - `destroy_address_space` unmaps the whole guest range on Thread 0 (so no frame stays
//!   mapped once it returns) and sends `SIGKILL`, but does not wait for the stub to die:
//!   every later `new_address_space` / `destroy_address_space` reaps, without blocking, the
//!   killed stubs that have exited. It reaps synchronously instead when a concurrent call
//!   still holds the stub, a step fails, or more than `MAX_DYING_STUBS` would be left
//!   unreaped. Platform drop reaps them all.
//! - `run` leases a vCPU thread (preferring the one holding this vCPU's FP state, which
//!   is lock-free) and holds only that thread while guest code runs. MM RPCs take a
//!   separate lock and go to Thread 0, so they never wait on a running vCPU; Linux
//!   `mprotect`/`munmap` flush the TLB of every CPU running the mm before returning,
//!   so no vCPU thread can observe the old mapping once the RPC returns. Every MM RPC
//!   completes with one byte Thread 0 `pwrite64`s from a sealed-code table into a reply
//!   memfd that the stub never maps (`pwrite64` is allowed only on that fd and only from
//!   the MM window, which vCPU threads cannot use), so running guest code can neither
//!   complete an RPC early nor forge its result; `mm_ack_seq` / `mm_ret` in RW shared
//!   memory only drive spinning and wakeups.
//! - Backing fds are sent to the stub once and kept at warden-chosen fd numbers
//!   (`CMD_MMAP_INSTALL` / `CMD_MMAP_FD`); the stub always receives `SCM_RIGHTS` on
//!   fd 0 and never trusts the fd number in its guest-writable cmsg buffer. A device
//!   descriptor (`MapSource::Device`) is never cached: it goes with each `CMD_MMAP`,
//!   which maps fd 0 and closes it, so a stub never holds one after its `map` returns
//!   (a `recvmsg` that fails or returns 0 kills the stub).
//! - Asynchronous kicks use `KICK_SIG = 64` (`SIGRTMAX`), strictly above every
//!   synchronous trap signal (`SIGILL=4 .. SIGSYS=31`), sent with `tgkill` to the
//!   kicked vCPU's own thread (tid read from `/proc/<pid>/task`, never from shared
//!   memory), and `.Lst_cmd_drain_kick_loop` drains queued kicks before the thread
//!   is released to another vCPU.
//! - Warden and stub exchange registers, signal/fault metadata, FP state (on
//!   demand only, never on the hot `run` path), and memory-mapping RPCs over
//!   raw-pointer-accessed shared memory using a Dekker-ordered spin-before-
//!   futex handshake (`FUTEX_WAIT` / `FUTEX_WAKE`, zero `ptrace` on hot path).
//!   With `SeccompTrapConfig::adaptive` the warden decides every spin from warden
//!   memory (`SpinBackoff`) and tells the stub per request whether to spin on its
//!   next wait (`spin_hint` / `mm_spin_hint`); a guest that rewrites a hint changes only
//!   whether a thread of its own stub (a vCPU thread or Thread 0) spins, never past
//!   `spin_tsc`.
//! - Syscall-site patching (`usertrap`, needs `FSGSBASE`, `SeccompTrapConfig::patch_threshold`):
//!   a `mov $nr, %eax; syscall` (`b8 imm32 0f 05`, both in one page, page mapped exactly
//!   `R|X` from a backing with no writable alias) that traps `patch_threshold` times
//!   becomes `jmp *disp32` (`ff 24 25 disp32`) through a slot of the read-only jump table
//!   at `USERTRAP_TABLE`. The slot points at a 16-byte per-site trampoline in the stub
//!   region (`movabs rcx, (nr << 48) | (site + 7); jmp __rvisor_stub_ut_entry`). Every
//!   decision comes from the warden's own mapping table and the backing bytes it `pread`s.
//!   - The patch lives only in a stub-private copy of the page (a slot of the per-space
//!     usertrap memfd, mapped from an `O_RDONLY` fd), swapped in with one `mmap` on the
//!     MM thread. A thread that ran the old `mov` and then fetches `site + 5` from the new
//!     page hits `0x06` (`#UD`) with `rax = nr`; the warden turns `#UD` at `site + 5` of a
//!     patched site into the syscall in `rax` (also when the guest jumps there). Backing
//!     memfds and snapshots never see patched bytes. `protect` over a patched page puts the
//!     backing back first; `map`/`unmap` over it forget it; a writable mapping of the same
//!     backing page in any space drops every copy (`UtIndex`, entered before the other
//!     spaces are checked). Only shared-memfd backings are patched: a private-file page may
//!     hold the guest's CoW writes, which a copy made from the file would undo.
//!   - Limitation (as in gVisor): a patched page behaves as if the guest's page had been
//!     CoW'd at patch time. Writes the warden makes into the backing in place, not through
//!     a mapping, are not seen by the copy until the page's mapping changes. Known cases:
//!     (1) kernel-mm `write_file` (`write(2)`) and `ftruncate`'s end-of-file tail zeroing
//!     into a mapped page-cache frame, and a future `PTRACE_POKETEXT`. These need a
//!     `Platform` hook that kernel-mm calls (issue 360). Kernel writes through `copy_out`
//!     and `zero_user` are not affected: before writing an executable page that the
//!     writing space has installed without write (fork or a live snapshot write-protected
//!     it), or a `MAP_SHARED` one it has not installed, kernel-mm takes a write fault, and
//!     its `protect` or writable `map` drops the copy.
//!   - Identity: 64-bit Linux has no per-thread descriptor (`set_thread_area` is
//!     compat-only, the LDT is per mm), so a guest `gs_base` of 0 is virtualised as
//!     "hardware `%gs` = this thread's `VcpuShm`". `__rvisor_stub_ut_entry` checks
//!     `rdgsbase` against the `VcpuShm` array (from the RO page) without touching rflags
//!     (`lahf`/`seto`, restored with `add al, 0x7f; sahf`) or the guest stack; any other
//!     `%gs` (arch_prctl or `wrgsbase`) raises `#UD` at `__rvisor_stub_ut_fallback` and the
//!     warden decodes the syscall from `rcx`. A guest that does `wrgsbase(0)` and then
//!     dereferences `%gs` sees its `VcpuShm` after its next trap.
//!   - The patched path saves registers exactly as a trap reports them (`rcx` = return
//!     `rip`, `r11` = rflags, `orig_rax` = `rax` = `nr`), publishes `EXIT_SYSCALL_PATCHED`
//!     and runs the same bounded-spin-then-futex command loop with `r13 = 0` (FP state is
//!     in registers: `CMD_GET_FP` is `xsave64`, `CMD_SET_FP` is `xrstor64`; see the FP
//!     state item below). Resume restores everything with a short stack at the top of the
//!     thread's own page and `jmp gs:[ut_ret]`; a non-virtual `gs_base` or `TF` resumes
//!     through `ud2` -> signal handler -> `rt_sigreturn` instead.
//!   - Signals are unblocked on the patched path. `KICK_SIG` landing in stub code is
//!     latched in `VcpuShm::ut_kick` and reported as `Exit::Kicked` at the next resume (or
//!     cleared by `CMD_DRAIN_KICK`); from the command loop's return to the guest (the latch
//!     check, both resume paths, the slow-resume `ud2`) the handler reports it at once with
//!     the warden's resume registers. A synchronous signal at a trampoline entry (only `TF`)
//!     is reported at the site; resuming with `TF` at a patched site runs its `mov` in the
//!     warden and resumes at `site + 5`.
//!   - All shared pages stay untrusted: a guest can forge anything there (including a
//!     `%gs` aimed at another thread's `VcpuShm`), which only misroutes its space's
//!     syscalls or kills its own stub. The patched path adds no syscall:
//!     it only reaches the vCPU-window `futex` the trap path already uses.
//! - FP state is the standard-format XSAVE image of `crate::xsave` (the stub's own signal
//!   frame layout, capped at `FP_BUF_MAX` bytes), moved through `VcpuShm::fp_buf` only
//!   at start-up, vCPU switches and `set_fp_state`/`get_fp_state`. `CMD_GET_FP` copies the
//!   frame's first `fp_size` bytes (patched mode: `xsave64` with `fp_user_mask`);
//!   the warden then zeroes every component whose `xstate_bv` bit is clear. `CMD_SET_FP`
//!   copies only the `fp_ranges` holding x87, SSE, AVX, AVX-512 and APX registers into the
//!   frame, merges `xstate_bv` within `fp_guest_mask` and clamps MXCSR, so the frame's
//!   `_fpx_sw_bytes`, header and every other component (PKRU) stay as the kernel wrote
//!   them (patched mode: the stub cleans the header and `xrstor64`s with RFBM =
//!   `fp_guest_mask`). Sizes, masks and ranges come from the read-only page. A thread
//!   racing `fp_buf` or the frame can still fault its own stub.

mod abi;
mod bpf;
mod handover;
mod platform;
mod pool;
mod quiesce;
mod spawner;
mod stub;
mod stub_asm;
mod stub_rpc;
mod usertrap;

#[cfg(test)]
mod tests;

pub use super::common::{
    LIVE_STUB_ARCH_X86_64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubSlotV1,
};
pub use handover::{
    LIVE_STUB_FD_COUNT, LiveStubExportV1, LiveStubUtMapV1, StagedLiveSpace, stub_abi_digest,
};
pub use platform::{SeccompTrapPlatform, StubLayout};
pub use usertrap::UsertrapStats;
