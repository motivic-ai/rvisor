//! Linux x86-64 `SECCOMP_RET_TRAP` (`SeccompTrapPlatform`) execution backend.
//!
//! Architecture overview:
//! - Each guest [`SpaceId`] owns an isolated stub child process: Thread 0 (MM
//!   thread, serves map/protect/unmap and clones vCPU threads) plus one vCPU
//!   thread per concurrently running vCPU, up to [`MAX_VCPU_THREADS`]. Its
//!   entire footprint (sealed RX PIC text, read-only [`MmReqPage`], RW
//!   [`ProcShm`], per-thread RW [`VcpuShm`] pages, per-thread 60 KiB
//!   `sigaltstack`s each above a guard page, MM stack, `PROT_NONE` gaps) lives strictly inside
//!   [`X86_64_LAYOUT.stub_reserved`]. All mappings outside the stub window are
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
//!   The per-space [`MmReqPage`] (MM RPC arguments, immutable `has_fsgsbase` and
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
//!   sigaltstack, rt_sigsuspend}`, `pwrite64` on the reply fd, `clone` with exactly [`VCPU_CLONE_FLAGS`] and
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
//! - The signal handler finds its thread's [`VcpuShm`] slot from `rsp`: the kernel
//!   always delivers onto the thread's own altstack, and a guard page under each one
//!   keeps every frame inside its 64 KiB stride, so `(rsp - altstack array) >> 16` is
//!   the slot, independent of guest-writable memory and guest registers. Slot 1+ creation
//!   completes only once `/proc/<pid>/task/<tid>/status` reports the thread's vCPU filter.
//! - `destroy_address_space` unmaps the whole guest range on Thread 0 (so no frame stays
//!   mapped once it returns) and sends `SIGKILL`, but does not wait for the stub to die:
//!   every later `new_address_space` / `destroy_address_space` reaps, without blocking, the
//!   killed stubs that have exited. It reaps synchronously instead when a concurrent call
//!   still holds the stub, a step fails, or more than [`MAX_DYING_STUBS`] would be left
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
//!   memory ([`SpinBackoff`]) and tells the stub per request whether to spin on its
//!   next wait (`spin_hint` / `mm_spin_hint`); a guest that rewrites a hint changes only
//!   whether a thread of its own stub (a vCPU thread or Thread 0) spins, never past
//!   `spin_tsc`.
//! - Syscall-site patching (`usertrap`, needs `FSGSBASE`, `SeccompTrapConfig::patch_threshold`):
//!   a `mov $nr, %eax; syscall` (`b8 imm32 0f 05`, both in one page, page mapped exactly
//!   `R|X` from a backing with no writable alias) that traps `patch_threshold` times
//!   becomes `jmp *disp32` (`ff 24 25 disp32`) through a slot of the read-only jump table
//!   at [`USERTRAP_TABLE`]. The slot points at a 16-byte per-site trampoline in the stub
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
//!     "hardware `%gs` = this thread's [`VcpuShm`]". `__rvisor_stub_ut_entry` checks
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
//!   frame layout, capped at [`FP_BUF_MAX`] bytes), moved through `VcpuShm::fp_buf` only
//!   at start-up, vCPU switches and `set_fp_state`/`get_fp_state`. `CMD_GET_FP` copies the
//!   frame's first `fp_size` bytes (patched mode: `xsave64` with `fp_user_mask`);
//!   the warden then zeroes every component whose `xstate_bv` bit is clear. `CMD_SET_FP`
//!   copies only the `fp_ranges` holding x87, SSE, AVX, AVX-512 and APX registers into the
//!   frame, merges `xstate_bv` within `fp_guest_mask` and clamps MXCSR, so the frame's
//!   `_fpx_sw_bytes`, header and every other component (PKRU) stay as the kernel wrote
//!   them (patched mode: the stub cleans the header and `xrstor64`s with RFBM =
//!   `fp_guest_mask`). Sizes, masks and ranges come from the read-only page. A thread
//!   racing `fp_buf` or the frame can still fault its own stub.

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{
    SI_KERNEL, SIG_SETMASK, SIGBUS, SIGFPE, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP,
};
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, Timespec};
use rvisor_kernel_arch::x86_64::{
    FpState, USER_CS, USER_DS, USERTRAP_TABLE, UserRegs, X86_64_LAYOUT, eflags,
    is_canonical_user_addr,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, ExtentRun, GuestRange, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use super::SeccompTrapConfig;
use crate::host::{BackingRegistry, OwnedFd, RegionKind};
use crate::ptrace::{
    prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range,
};
use crate::sys;
use crate::xsave::HostXsave;

// ---------------------------------------------------------------------------
// Stub virtual address layout inside X86_64_LAYOUT.stub_reserved
// ---------------------------------------------------------------------------

/// Base of `X86_64_LAYOUT.stub_reserved` (`[0x7f00_0000_0000, 0x8000_0000_0000)` = 1 TiB).
const STUB_RESERVED_START: u64 = X86_64_LAYOUT.stub_reserved.start;
/// 256 MiB stride (`1 << 28`) across the 1 TiB `stub_reserved` window (4096 aligned slots).
const STUB_BASE_STEP_SHIFT: u32 = 28;
const STUB_BASE_STEP: u64 = 1u64 << STUB_BASE_STEP_SHIFT;
const STUB_BASE_SLOTS: u64 = 4096;
const STUB_BASE_SLOT_MASK: u64 = STUB_BASE_SLOTS - 1;
/// Probe across every 256 MiB slot in `stub_reserved` before giving up.
const STUB_BASE_PROBES: u64 = STUB_BASE_SLOTS;

/// Maximum number of vCPU stub threads in one stub process.
const MAX_VCPU_THREADS: u64 = 256;

/// Sealed read+exec PIC stub code mapping (`+0x00000..+0x04000`).
const STUB_CODE_OFFSET: u64 = 0x0_0000;
const STUB_CODE_SIZE: u64 = 0x0_4000;
/// Stub read-only MM request & immutable config page (`+0x04000..+0x05000`).
const MM_REQ_OFFSET: u64 = 0x0_4000;
const MM_REQ_SIZE: usize = 0x0_1000;
/// Warden-only mapping of the MM reply memfd (never mapped in the stub).
const MM_REPLY_SIZE: usize = 0x1000;
/// 4 KiB `PROT_NONE` guard (`+0x05000`), then the 32 KiB MM-thread stack (`+0x06000..+0x0e000`),
/// followed by a 4 KiB `PROT_NONE` guard (`+0x0e000`).
const STUB_MM_STACK_OFFSET: u64 = 0x0_6000;
const STUB_MM_STACK_SIZE: u64 = 0x0_8000;
const STUB_MM_STACK_TOP: u64 = STUB_MM_STACK_OFFSET + STUB_MM_STACK_SIZE;
/// RW process-wide shared page: MM response channel and MM-thread BPF template (`+0x0f000..+0x10000`).
/// Sits immediately before [`VCPU_SHM_OFFSET`] so both share a single `rw_shm_fd` memfd mapping.
const PROC_SHM_OFFSET: u64 = 0x0_f000;
const PROC_SHM_SIZE: usize = 0x0_1000;
/// Per-thread RW shared pages, one 4 KiB [`VcpuShm`] per vCPU slot (`+0x10000..+0x110000`).
const VCPU_SHM_OFFSET: u64 = 0x1_0000;
const VCPU_SHM_STRIDE: u64 = 0x1000;
const VCPU_SHM_SIZE: usize = (MAX_VCPU_THREADS * VCPU_SHM_STRIDE) as usize;
/// Consolidated RW shared-memory memfd size (`ProcShm` + `VcpuShm` array, `+0x0f000..+0x110000`).
const RW_SHM_SIZE: usize = PROC_SHM_SIZE + VCPU_SHM_SIZE;
/// Per-thread 64 KiB strides (4 KiB guard + 60 KiB `sigaltstack`), slot `i` at
/// `+ALTSTACK_OFFSET + i * ALTSTACK_STRIDE`,
/// above a 64 KiB `PROT_NONE` gap. The signal handler derives its slot from `rsp`.
const ALTSTACK_OFFSET: u64 = 0x12_0000;
const ALTSTACK_SHIFT: u32 = 16;
const ALTSTACK_STRIDE: u64 = 1 << ALTSTACK_SHIFT;
const ALTSTACK_ARRAY_SIZE: u64 = MAX_VCPU_THREADS * ALTSTACK_STRIDE;
/// `PROT_NONE` page at the bottom of every altstack stride (the altstack is the 60 KiB above).
const ALTSTACK_GUARD: u64 = 0x1000;
/// Per-site usertrap trampolines (`UT_SLOT_BYTES` each), above a 64 KiB `PROT_NONE` gap.
/// Mapped read+exec from the per-space usertrap memfd on the first patch.
const UT_TRAMP_OFFSET: u64 = ALTSTACK_OFFSET + ALTSTACK_ARRAY_SIZE + 0x1_0000;
/// Total virtual footprint of one stub process inside `stub_reserved`.
const STUB_REGION_SIZE: u64 = UT_TRAMP_OFFSET + UT_TRAMP_SIZE;

// ---------------------------------------------------------------------------
// Syscall-site patching (`usertrap`)
// ---------------------------------------------------------------------------

/// One 8-byte jump-table slot per patched site in [`USERTRAP_TABLE`].
const UT_SLOTS: u64 = (USERTRAP_TABLE.end - USERTRAP_TABLE.start) / 8;
/// Per-site trampoline: `movabs rcx, (nr << 48) | (site + 7)` + `jmp rel32 ut_entry` + pad.
const UT_SLOT_BYTES: u64 = 16;
const UT_TRAMP_SIZE: u64 = UT_SLOTS * UT_SLOT_BYTES;
/// Pages of stub-private patched text one space can hold at once.
const UT_POOL_PAGES: u64 = 512;
/// Usertrap memfd layout: jump table, trampolines, then the patched-page pool.
const UT_MEM_TRAMP_OFF: u64 = USERTRAP_TABLE.end - USERTRAP_TABLE.start;
const UT_MEM_POOL_OFF: u64 = UT_MEM_TRAMP_OFF + UT_TRAMP_SIZE;
const UT_MEM_SIZE: u64 = UT_MEM_POOL_OFF + UT_POOL_PAGES * 4096;
/// Stub fd number of the usertrap memfd (below the backing-fd cache).
const UT_FD: u64 = 15;
/// Top of the patched path's small stack inside the thread's own [`VcpuShm`] page.
const UT_STACK_TOP: u64 = VCPU_SHM_STRIDE;
/// Largest FP image `VcpuShm::fp_buf` holds: x87 through AVX-512, PKRU and AMX `XTILECFG`
/// (2816 bytes) fit; components ending above it are left out of the image.
const FP_BUF_MAX: usize = 3072;
/// Entries of `MmReqPage::fp_ranges` (`HostXsave::guest_ranges`).
const FP_RANGES: usize = 6;
/// `test r11, imm32` mask: zero iff `r11` is a page offset inside the `VcpuShm` array.
const UT_SHM_OFF_MASK: i64 = !((MAX_VCPU_THREADS - 1) << 12) as i64;
/// Highest syscall number a patched site may carry (encoded in bits 48..64 of `rcx`).
const UT_MAX_NR: u32 = 0xffff;
const UT_RET_MASK: u64 = (1 << 48) - 1;

const _: () = {
    assert!(USERTRAP_TABLE.start >> 16 == 0x06 && (USERTRAP_TABLE.end - 1) >> 16 == 0x06);
    assert!(UT_SHM_OFF_MASK as i32 as i64 == UT_SHM_OFF_MASK);
    assert!(MAX_VCPU_THREADS.is_power_of_two());
};

/// Exclusive 47-bit Linux x86-64 `TASK_SIZE_MAX` (`(1 << 47) - 4096`).
const LINUX_TASK_SIZE_MAX: u64 = 0x0000_7fff_ffff_f000;

/// Fixed file descriptor number inside the stub process for the Unix socketpair.
const STUB_SOCK_FD: i32 = 3;
/// Fixed stub fd of the MM reply memfd: Thread 0 `pwrite64`s each MM status byte into it.
/// The stub never maps it, so guest code cannot write it.
const STUB_REPLY_FD: i32 = 4;

/// Raw-cloned spawner thread stack size (16 KiB).
const SPAWNER_STACK_SIZE: usize = 16 * 1024;
/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`.
const CLONE_THREAD_FLAGS: usize = sys::CLONE_VM
    | sys::CLONE_FS
    | sys::CLONE_FILES
    | sys::CLONE_SIGHAND
    | sys::CLONE_THREAD
    | sys::CLONE_SETTLS;
/// Exact flags the MM thread uses to clone vCPU threads (`fs_base` stays `0`, exit signal `0`);
/// the MM-thread filter allows `clone` with these flags only.
const VCPU_CLONE_FLAGS: usize =
    sys::CLONE_VM | sys::CLONE_FS | sys::CLONE_FILES | sys::CLONE_SIGHAND | sys::CLONE_THREAD;

// Exhaustively verify every candidate slot inside `X86_64_LAYOUT.stub_reserved` at compile time:
// - strictly within `stub_reserved` and below `LINUX_TASK_SIZE_MAX`,
// - high 32 bits constant across `[code_start, code_end]` (so seccomp `ip_lo` never wraps 32 bits!),
// - guard pages strictly non-overlapping inside `STUB_REGION_SIZE`.
const _: () = {
    assert!(STUB_CODE_OFFSET == 0);
    assert!(STUB_CODE_OFFSET + STUB_CODE_SIZE == MM_REQ_OFFSET);
    assert!(MM_REQ_OFFSET + (MM_REQ_SIZE as u64) + 0x1000 == STUB_MM_STACK_OFFSET);
    assert!(STUB_MM_STACK_TOP + 0x1000 == PROC_SHM_OFFSET);
    assert!(PROC_SHM_OFFSET + (PROC_SHM_SIZE as u64) == VCPU_SHM_OFFSET);
    assert!(RW_SHM_SIZE == PROC_SHM_SIZE + VCPU_SHM_SIZE);
    assert!(VCPU_SHM_OFFSET + (VCPU_SHM_SIZE as u64) + 0x1_0000 == ALTSTACK_OFFSET);
    assert!(ALTSTACK_OFFSET.is_multiple_of(ALTSTACK_STRIDE));
    assert!(STUB_REGION_SIZE <= STUB_BASE_STEP);
    assert!(UT_TRAMP_OFFSET.is_multiple_of(0x1000));
    assert!(MAX_VCPU_THREADS <= 0xf_ffff);
    assert!(STUB_BASE_SLOTS.is_power_of_two());
    assert!(
        STUB_BASE_SLOTS * STUB_BASE_STEP
            == X86_64_LAYOUT.stub_reserved.end - X86_64_LAYOUT.stub_reserved.start
    );

    let mut slot = 0u64;
    while slot < STUB_BASE_SLOTS {
        let cand = STUB_RESERVED_START + (slot << STUB_BASE_STEP_SHIFT);
        let code_start = cand + STUB_CODE_OFFSET;
        let code_end = code_start + STUB_CODE_SIZE;
        assert!(cand >= X86_64_LAYOUT.stub_reserved.start);
        assert!(cand + STUB_REGION_SIZE <= X86_64_LAYOUT.stub_reserved.end);
        assert!(cand + STUB_REGION_SIZE <= LINUX_TASK_SIZE_MAX);
        assert!((code_start >> 32) == ((code_end - 1) >> 32));
        assert!((code_start >> 32) == (code_end >> 32));
        assert!((code_start as u32) < (code_end as u32));
        slot += 1;
    }
};

// ---------------------------------------------------------------------------
// Shared-memory state machine & command opcodes
// ---------------------------------------------------------------------------

const STATE_BOOTING: u32 = 0;
const STATE_STUB_READY: u32 = 1;
const STATE_WARDEN_CMD: u32 = 2;
const STATE_STUB_RUNNING: u32 = 3;
const STATE_STUB_EXIT: u32 = 4;
const STATE_STUB_DEAD: u32 = 5;

/// Sentinel stored in `shm.mm_ack_seq` before Thread 0 finishes installing its MM seccomp filter.
const MM_ACK_BOOTING: u32 = u32::MAX;

// vCPU-thread commands (in `ShmControl::cmd`).
const CMD_RESUME: u32 = 1;
const CMD_GET_FP: u32 = 5;
const CMD_SET_FP: u32 = 6;
const CMD_DRAIN_KICK: u32 = 7;

// MM-thread commands (in RO `MmReqPage::mm_cmd`).
const CMD_MMAP: u32 = 2;
const CMD_MPROTECT: u32 = 3;
const CMD_MUNMAP: u32 = 4;
const CMD_CLONE_VCPU: u32 = 8;
const CMD_MMAP_INSTALL: u32 = 9;
const CMD_MMAP_FD: u32 = 10;
const CMD_CLOSE: u32 = 11;

const EXIT_SYSCALL: u32 = 1;
const EXIT_FAULT: u32 = 2;
const EXIT_SIGNAL: u32 = 3;
const EXIT_KICKED: u32 = 4;
/// A syscall that entered through a patched site (no `SIGSYS`).
const EXIT_SYSCALL_PATCHED: u32 = 5;

// ---------------------------------------------------------------------------
// Linux x86-64 ABI / syscall / BPF / sealing / ucontext constants
// ---------------------------------------------------------------------------

const SYS_SENDMSG: usize = 46;
const SYS_SOCKETPAIR: usize = 53;
const SYS_PPOLL: usize = 271;
const SYS_PRLIMIT64: usize = 302;
const SYS_PIDFD_SEND_SIGNAL: usize = 424;
const SYS_PIDFD_OPEN: usize = 434;

const MFD_ALLOW_SEALING: usize = 0x0002;
const F_ADD_SEALS: usize = 1033;
const F_SEAL_SEAL: usize = 0x0001;
const F_SEAL_SHRINK: usize = 0x0002;
const F_SEAL_GROW: usize = 0x0004;
const F_SEAL_WRITE: usize = 0x0008;

const MAP_FIXED_NOREPLACE: u32 = 0x10_0000;
const MAP_RESERVE_FLAGS: u32 = (MAP_PRIVATE | MAP_ANONYMOUS) | MAP_FIXED_NOREPLACE;
const MAP_SHARED_FIXED: u32 = MAP_SHARED | MAP_FIXED;
const MAP_ANON_FIXED: u32 = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
const MAP_NORESERVE: u32 = 0x4000;
const MAP_ANON_FIXED_NORESERVE: u32 = MAP_ANON_FIXED | MAP_NORESERVE;
const PROT_R: u32 = PROT_READ;
const PROT_RX: u32 = PROT_READ | PROT_EXEC;
const PROT_RW: u32 = PROT_READ | PROT_WRITE;

const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;
const SOCK_CLOEXEC: usize = 0x8_0000;
const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_PEEK: usize = 0x0002;
const MSG_DONTWAIT: usize = 0x0040;
const MSG_PEEK_DONTWAIT: u32 = (MSG_PEEK | MSG_DONTWAIT) as u32;
const MSG_NOSIGNAL: usize = 0x4000;

const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;

/// Per-iteration futex timeout (50 ms) so warden periodically checks stub liveness
/// and re-issues `FUTEX_WAKE` if a hostile guest cleared `mm_sleeping`/`stub_sleeping`.
const FUTEX_POLL_NS: i64 = 50_000_000;
/// Hard deadline (500 ms) for bounded internal stub RPCs (`STATE_STUB_READY`,
/// `mm_ack_seq`). Internal RPCs normally finish in ~2 µs; exceeding 500 ms
/// indicates a compromised or wedged stub, which warden kills and reaps fail-closed.
const INTERNAL_RPC_TIMEOUT_NS: u64 = 500_000_000;
/// Longest range one `CMD_MUNMAP` or `CMD_MPROTECT` carries. Linux takes time in proportion to
/// the pages and mappings a range holds, and one RPC over several GiB outlasts the deadline
/// above.
const MM_RANGE_RPC_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The pieces a range goes to the stub in: ascending, back to back, none longer than
/// [`MM_RANGE_RPC_MAX_BYTES`], and one empty piece for an empty range.
fn mm_range_pieces(addr: u64, len: u64) -> impl Iterator<Item = (u64, u64)> {
    let mut done = 0;
    let mut sent_any = false;
    core::iter::from_fn(move || {
        if sent_any && done == len {
            return None;
        }
        sent_any = true;
        let piece = (len - done).min(MM_RANGE_RPC_MAX_BYTES);
        let at = addr + done;
        done += piece;
        Some((at, piece))
    })
}

/// Adaptive spin: after `n` consecutive timed-out spins a waiter skips spinning for
/// its next `2^min(n, SPIN_MAX_LEVEL) - 1` waits.
const SPIN_MAX_LEVEL: u32 = 10;

const RLIMIT_NOFILE: usize = 7;
const FALLBACK_MAX_FD_CAP: u64 = 65_536;

const AT_NULL: usize = 0;
const AT_HWCAP2: usize = 26;
const HWCAP2_FSGSBASE: usize = 1 << 1;

/// x86-64 page fault trap vector (`#PF`).
const X86_TRAP_PF: u64 = 14;
/// x86-64 `#PF` error code bit 1: fault caused by a write access.
const X86_PF_WRITE: u64 = 1 << 1;
/// x86-64 `#PF` error code bit 4: fault caused by an instruction fetch (NX).
const X86_PF_INSTR: u64 = 1 << 4;

/// Linux `si_code` for seccomp-generated `SIGSYS`.
const SYS_SECCOMP: i32 = 1;

/// Asynchronous vCPU kick signal (`SIGRTMAX = 64`).
///
/// Using `SIGRTMAX (64)` ensures every synchronous fault/trap signal
/// (`SIGILL=4`, `SIGTRAP=5`, `SIGBUS=7`, `SIGFPE=8`, `SIGSEGV=11`, `SIGSYS=31`)
/// has BOTH `SYNCHRONOUS_MASK` priority AND a strictly lower signal number than
/// `KICK_SIG`, so an asynchronous kick can never preempt a synchronous fault or
/// syscall trap.
const KICK_SIG: i32 = 64;
const KICK_SIG_MASK: u64 = 1u64 << ((KICK_SIG - 1) as u32);

/// Process-directed signal that starts a freshly cloned vCPU thread (`SIGRTMAX - 1`).
///
/// Blocked on every thread except a new vCPU thread waiting in `rt_sigsuspend`, so the
/// kernel can deliver it only there. Guest code cannot send signals, and the handler
/// dispatches on the kernel-supplied signal number, never on shared memory.
const BOOT_SIG: i32 = 63;
const BOOT_SIG_MASK: u64 = 1u64 << ((BOOT_SIG - 1) as u32);
/// `rt_sigsuspend` mask of a booting vCPU thread: only `BOOT_SIG` unmasked.
const ONLY_BOOT_UNMASKED: u64 = !BOOT_SIG_MASK;

/// Bitmask of the 7 signals trapped by the stub while guest code executes:
/// `SIGILL(4) | SIGTRAP(5) | SIGBUS(7) | SIGFPE(8) | SIGSEGV(11) | SIGSYS(31) | KICK_SIG(64)`.
const TRAPPED_SIGMASK: u64 = (1u64 << (SIGILL - 1))
    | (1u64 << (SIGTRAP - 1))
    | (1u64 << (SIGBUS - 1))
    | (1u64 << (SIGFPE - 1))
    | (1u64 << (SIGSEGV - 1))
    | (1u64 << (SIGSYS - 1))
    | KICK_SIG_MASK;

/// `ucontext.uc_sigmask` loaded atomically on `rt_sigreturn`: unmasks ONLY the
/// 7 trapped signals and keeps all other maskable signals blocked so non-trapped
/// signals can never invoke unmapped or unexpected dispositions.
const GUEST_BLOCKED_SIGMASK: u64 = !TRAPPED_SIGMASK;

/// Bitmask of signals skipped in `.Lst_reset_sig_loop`:
/// - `SIGKILL (9)` and `SIGSTOP (19)` cannot be caught or changed.
/// - `TRAPPED_SIGMASK | BOOT_SIG_MASK` (`{4, 5, 7, 8, 11, 31, 63, 64}`) are
///   immediately overwritten by `.Lst_install_sigact`.
const RESET_SIG_SKIP_MASK: u64 =
    TRAPPED_SIGMASK | BOOT_SIG_MASK | (1u64 << (SIGKILL - 1)) | (1u64 << (19 - 1));

const _: () = {
    // Enforce signal-number ordering so every synchronous trap signal beats KICK_SIG.
    assert!(KICK_SIG == 64);
    assert!(TRAPPED_SIGMASK & BOOT_SIG_MASK == 0);
    assert!(RESET_SIG_SKIP_MASK.count_ones() == 10);
    assert!(KICK_SIG > SIGSYS);
    assert!(SIGSYS > SIGSEGV);
    assert!(SIGSEGV > SIGFPE);
    assert!(SIGFPE > SIGBUS);
    assert!(SIGBUS > SIGTRAP);
    assert!(SIGTRAP > SIGILL);
};

// Linux x86-64 `ucontext_t` byte offsets (verified against uapi/asm/ucontext.h & sys/ucontext.h).
const UC_R8: usize = 40;
const UC_R9: usize = 48;
const UC_R10: usize = 56;
const UC_R11: usize = 64;
const UC_R12: usize = 72;
const UC_R13: usize = 80;
const UC_R14: usize = 88;
const UC_R15: usize = 96;
const UC_RDI: usize = 104;
const UC_RSI: usize = 112;
const UC_RBP: usize = 120;
const UC_RBX: usize = 128;
const UC_RDX: usize = 136;
const UC_RAX: usize = 144;
const UC_RCX: usize = 152;
const UC_RSP: usize = 160;
const UC_RIP: usize = 168;
const UC_EFL: usize = 176;
const UC_CSGSFS: usize = 184;
const UC_ERR: usize = 192;
const UC_TRAPNO: usize = 200;
const UC_FPREGS: usize = 224;
const UC_SIGMASK: usize = 296;

// Classic BPF & seccomp constants (`uapi/linux/filter.h`, `uapi/linux/seccomp.h`).
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
const SECCOMP_DATA_IP_LO: u32 = 8;
const SECCOMP_DATA_IP_HI: u32 = 12;
const SECCOMP_DATA_ARG0_LO: u32 = 16;
const SECCOMP_DATA_ARG0_HI: u32 = 20;
const SECCOMP_DATA_ARG3_LO: u32 = 40;
const SECCOMP_DATA_ARG3_HI: u32 = 44;
const SECCOMP_DATA_ARG4_LO: u32 = 48;
const SECCOMP_DATA_ARG4_HI: u32 = 52;

const MAX_BPF_INSNS: usize = 64;
/// Maximum instructions in the standalone slot-0 vCPU BPF filter (16 with `arch_prctl`).
const MAX_SLOT0_VCPU_BPF_INSNS: usize = 16;

const SYS_RECVFROM_NR: u32 = 45;
const SYS_CLONE_NR: u32 = 56;
const SYS_PWRITE64_NR: u32 = 18;
const SYS_PRCTL_NR: u32 = 157;
const PR_SET_SECCOMP: u32 = 22;

/// Minimal syscall allowlist for the vCPU thread when `FSGSBASE` is active
/// (no `mmap`, `mprotect`, `munmap`, `recvmsg`, `close`, or `arch_prctl`).
const VCPU_ALLOWED_SYSCALLS_FSGSBASE: &[u32] = &[
    15,  // rt_sigreturn
    202, // futex
    128, // rt_sigtimedwait (drain raced KICK_SIG)
    231, // exit_group
];

/// Minimal syscall allowlist for the vCPU thread when `FSGSBASE` is unavailable
/// (adds `arch_prctl` only for TLS base switching; still zero MM/fd syscalls).
const VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE: &[u32] = &[
    15,  // rt_sigreturn
    202, // futex
    128, // rt_sigtimedwait (drain raced KICK_SIG)
    158, // arch_prctl
    231, // exit_group
];

/// Syscalls the MM-thread filter allows from `[mm_start+2..vcpu_start)`, besides `clone`
/// (exact [`VCPU_CLONE_FLAGS`]), `pwrite64(STUB_REPLY_FD)` (MM status replies) and
/// `prctl(PR_SET_SECCOMP)`. `sigaltstack` and
/// `rt_sigsuspend` serve the vCPU-thread boot path, which runs MM-window code before its
/// own filter is installed.
const MM_ALLOWED_SYSCALLS: &[u32] = &[
    202, // futex
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    47,  // recvmsg
    3,   // close
    231, // exit_group
    131, // sigaltstack (new vCPU thread, argument in the RO page)
    130, // rt_sigsuspend (new vCPU thread waits for BOOT_SIG, mask in the RO page)
    292, // dup3 (move a received backing fd to its warden-chosen cache slot)
];

// ---------------------------------------------------------------------------
// Kernel ABI structs & shared-memory control layout
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct SockFprog {
    len: u16,
    _pad: [u16; 3],
    filter: u64,
}

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
    _pad1: c_int,
}

#[repr(C, align(8))]
struct CmsgFdBuf {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
    fd: c_int,
    _pad: c_int,
}

#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

/// Warden-writable, stub-read-only page (`MM_REQ_SIZE = 4 KiB`) mapped
/// `MAP_SHARED | PROT_READ` (via an `O_RDONLY` fd so `VM_MAYWRITE` is cleared)
/// in the stub process at `stub_base + MM_REQ_OFFSET`.
///
/// Holding MM RPC arguments (`mm_seq`, `mm_cmd`, `mm_arg0..4`), immutable
/// stub config (`has_fsgsbase`, `spin_tsc`), and every in-memory argument of
/// the vCPU-thread boot path (`clone_ss`, `boot_sigmask`, the
/// vCPU filter) here guarantees untrusted guest code can never forge an MM
/// request, tamper with spin timeouts, or race a booting thread's arguments.
/// Accessed exclusively through raw pointers — never `&MmReqPage` or
/// `&mut MmReqPage`.
#[repr(C, align(4096))]
struct MmReqPage {
    mm_seq: AtomicU32,
    mm_cmd: u32,
    has_fsgsbase: u32,
    /// Non-zero when syscall-site patching is on: a guest `gs_base` of 0 is then
    /// virtualised as "hardware `%gs` = this thread's `VcpuShm`".
    ut_on: u32,
    spin_tsc: u64,
    mm_arg0: u64,
    mm_arg1: u64,
    mm_arg2: u64,
    mm_arg3: u64,
    mm_arg4: u64,
    mm_arg5: u64,
    boot_sigmask: u64,
    clone_ss: StackT,
    _pad1: u64,
    vcpu_bpf_fprog: SockFprog,
    vcpu_bpf_filters: [SockFilter; MAX_BPF_INSNS],
    /// `stub_base + VCPU_SHM_OFFSET`: the patched entry checks `%gs` against it.
    ut_shm_base: u64,
    /// The host enables `XSAVE`: FP images carry an XSAVE header.
    has_xsave: u32,
    /// Hardware `MXCSR_MASK`: `CMD_SET_FP` clamps MXCSR with it.
    mxcsr_mask: u32,
    /// Image size `CMD_GET_FP` copies (at most [`FP_BUF_MAX`]).
    fp_size: u32,
    _pad_fp: u32,
    /// Components of an image (patched-mode `xsave64` RFBM).
    fp_user_mask: u64,
    /// Components `CMD_SET_FP` loads from `fp_buf`.
    fp_guest_mask: u64,
    /// `(offset, len)` byte ranges `CMD_SET_FP` copies into the frame.
    fp_ranges: [[u32; 2]; FP_RANGES],
    /// Relative timeout (`struct timespec`) for MM-thread `FUTEX_WAIT` lifeline probing.
    /// Both zero when transferable lifeline is disabled (`PR_SET_PDEATHSIG` mode).
    lifeline_tv_sec: i64,
    lifeline_tv_nsec: i64,
    /// OS PID of the stub process, written by Blue before returning from `spawn()` and
    /// cross-checked by Green during `import_space_live`.
    stub_pid: u32,
}

/// Linux `stack_t`.
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct StackT {
    ss_sp: u64,
    ss_flags: i32,
    _pad: i32,
    ss_size: u64,
}

/// Process-wide RW page shared by warden and stub (MM response channel, MM-thread
/// bootstrap filter, fatal-error report). Untrusted once guest code runs.
///
/// Accessed exclusively through raw pointers — never `&ProcShm`.
#[repr(C, align(4096))]
struct ProcShm {
    // Cache line 0 (0x000..0x040)
    proc_state: AtomicU32,
    _pad0: u32,
    stub_base: u64,
    stub_err: i64,
    _pad1: [u64; 5],

    // Cache line 1: MM-thread response channel (0x040..0x080)
    mm_ack_seq: AtomicU32,
    mm_sleeping: AtomicU32,
    mm_warden_sleeping: AtomicU32,
    /// Non-zero: Thread 0 spins (up to `spin_tsc`) before sleeping for the next request.
    /// Written by the warden with each request; a guest that rewrites it changes only
    /// whether Thread 0 spins.
    mm_spin_hint: AtomicU32,
    mm_ret: i64,
    mm_err: i64,
    _pad_mm1: [u64; 4],

    // MM-thread seccomp program, installed at bootstrap before any guest code exists.
    mm_bpf_fprog: SockFprog,
    mm_bpf_filters: [SockFilter; MAX_BPF_INSNS],

    // Standalone vCPU seccomp program for slot 0, patched at bootstrap and installed by
    // slot 0 in parallel with Thread 0's bootstrap before any guest code exists.
    slot0_vcpu_bpf_fprog: SockFprog,
    slot0_vcpu_bpf_filters: [SockFilter; MAX_SLOT0_VCPU_BPF_INSNS],
}

/// Per-vCPU-thread RW page shared by warden and stub (one per slot). Untrusted.
///
/// Accessed exclusively through raw pointers — never `&VcpuShm`.
#[repr(C, align(4096))]
struct VcpuShm {
    // Cache line 0: synchronization & cached bases (0x000..0x040)
    state: AtomicU32,
    stub_sleeping: AtomicU32,
    warden_sleeping: AtomicU32,
    cmd: u32,
    /// Like `ProcShm::mm_spin_hint`, for this thread's wait after its next exit.
    spin_hint: AtomicU32,
    _reserved: u32,
    cached_fs_base: u64,
    cached_gs_base: u64,
    rpc_ret: i64,
    stub_err: i64,
    _pad_hdr: u64,
    /// Patched-mode resume target (`jmp gs:[ut_ret]`).
    ut_ret: u64,
    /// Set by the signal handler when `KICK_SIG` lands in patched-mode stub code.
    ut_kick: u32,
    _pad_ut: u32,
    _pad_line1: [u64; 6],

    // Cache line 2: signal / fault details (0x080..0x0c0)
    sig_exit_kind: u32,
    sig_signo: i32,
    sig_code: i32,
    _pad_sig0: u32,
    sig_addr: u64,
    sig_err: u64,
    sig_trapno: u64,
    _pad_sig1: [u64; 3],

    // Guest general registers (0x0c0..0x198, 216 bytes)
    regs: UserRegs,
    _pad_after_regs: [u8; 0x200 - (0x0c0 + UserRegs::SIZE)],

    // XSAVE image transfer buffer (0x200..0xe00). The patched path's stack ends the page.
    fp_buf: [u8; FP_BUF_MAX],
}

/// Request block shared between callers and the raw-cloned process-lifetime
/// stub spawner thread (`__rvisor_systrap_spawner_loop`).
#[repr(C)]
struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    state: AtomicU32,
    warden_pid: i32,
    code_fd: i32,
    mm_req_fd: i32,
    rw_shm_fd: i32,
    parent_sock_fd: i32,
    child_sock_fd: i32,
    reply_fd: i32,
    max_fd_fallback: u32,
    /// Non-zero when transferable lifeline mode is enabled (`handover_lifeline_ns > 0`):
    /// skip `PR_SET_PDEATHSIG(SIGKILL)` so the stub survives Blue warden exit after Commit.
    skip_pdeathsig: u32,
    probe_start_slot: u64,
    entry_off: u64,
    result: isize,
}

const _: () = {
    assert!(core::mem::size_of::<SockFilter>() == 8);
    assert!(core::mem::size_of::<SockFprog>() == 16);
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(core::mem::size_of::<CmsgFdBuf>() == 24);
    assert!(core::mem::size_of::<MmReqPage>() == MM_REQ_SIZE);
    assert!(offset_of!(MmReqPage, mm_seq) == 0x000);
    assert!(offset_of!(MmReqPage, mm_cmd) == 0x004);
    assert!(offset_of!(MmReqPage, has_fsgsbase) == 0x008);
    assert!(offset_of!(MmReqPage, spin_tsc) == 0x010);
    assert!(offset_of!(MmReqPage, mm_arg0) == 0x018);
    assert!(offset_of!(MmReqPage, boot_sigmask) == 0x048);
    assert!(offset_of!(MmReqPage, clone_ss) == 0x050);
    assert!(offset_of!(MmReqPage, vcpu_bpf_fprog) == 0x070);
    assert!(core::mem::size_of::<StackT>() == 24);

    assert!(core::mem::size_of::<ProcShm>() == PROC_SHM_SIZE);
    assert!(offset_of!(ProcShm, proc_state) == 0x000);
    assert!(offset_of!(ProcShm, mm_ack_seq) == 0x040);
    assert!(offset_of!(ProcShm, mm_spin_hint) == 0x04c);
    assert!(offset_of!(ProcShm, mm_bpf_fprog) == 0x080);
    assert!(offset_of!(ProcShm, slot0_vcpu_bpf_fprog) == 0x290);
    assert!(offset_of!(ProcShm, slot0_vcpu_bpf_filters) == 0x2a0);
    assert!(offset_of!(MmReqPage, lifeline_tv_nsec) == offset_of!(MmReqPage, lifeline_tv_sec) + 8);
    assert!(core::mem::size_of::<VcpuShm>() == VCPU_SHM_STRIDE as usize);
    assert!(offset_of!(VcpuShm, state) == 0x000);
    assert!(offset_of!(VcpuShm, spin_hint) == 0x010);
    assert!(offset_of!(VcpuShm, rpc_ret) == 0x028);
    assert!(offset_of!(VcpuShm, stub_err) == 0x030);
    assert!(offset_of!(VcpuShm, sig_exit_kind) == 0x080);
    assert!(offset_of!(VcpuShm, regs) == 0x0c0);
    assert!(offset_of!(VcpuShm, fp_buf) == 0x200);
    assert!(offset_of!(VcpuShm, ut_ret) == 0x040);
    assert!(offset_of!(VcpuShm, fp_buf) + FP_BUF_MAX + 512 <= VCPU_SHM_STRIDE as usize);
    assert!(offset_of!(MmReqPage, ut_on) == 0x00c);

    assert!(offset_of!(SpawnRequest, state) == 0);
    assert!(offset_of!(SpawnRequest, warden_pid) == 4);
    assert!(offset_of!(SpawnRequest, code_fd) == 8);
    assert!(offset_of!(SpawnRequest, mm_req_fd) == 12);
    assert!(offset_of!(SpawnRequest, rw_shm_fd) == 16);
    assert!(offset_of!(SpawnRequest, parent_sock_fd) == 20);
    assert!(offset_of!(SpawnRequest, child_sock_fd) == 24);
    assert!(offset_of!(SpawnRequest, reply_fd) == 28);
    assert!(offset_of!(SpawnRequest, max_fd_fallback) == 32);
    assert!(offset_of!(SpawnRequest, skip_pdeathsig) == 36);
    assert!(offset_of!(SpawnRequest, probe_start_slot) == 40);
    assert!(offset_of!(SpawnRequest, entry_off) == 48);
    assert!(offset_of!(SpawnRequest, result) == 56);
    assert!(core::mem::size_of::<SpawnRequest>() == 64);
};

unsafe extern "C" {
    static __rvisor_stub_code_start: u8;
    static __rvisor_stub_ut_entry: u8;
    static __rvisor_stub_ut_fallback: u8;
    static __rvisor_stub_ut_tail: u8;
    static __rvisor_stub_ut_slow_resume: u8;
    static __rvisor_stub_ut_tail_end: u8;
    static __rvisor_stub_entry: u8;
    static __rvisor_stub_mm_start: u8;
    static __rvisor_stub_vcpu_start: u8;
    static __rvisor_stub_code_end: u8;
    fn __rvisor_systrap_spawner_loop() -> !;
}

// ---------------------------------------------------------------------------
// Position-independent x86-64 stub machine code (copied into sealed memfd)
// ---------------------------------------------------------------------------
//
// Everything between `__rvisor_stub_code_start` and `__rvisor_stub_code_end` is
// copied verbatim into the sealed `code_memfd` and mapped `MAP_SHARED | PROT_READ | PROT_EXEC`
// at `stub_base + 0x00000` inside `X86_64_LAYOUT.stub_reserved`. Every memory
// reference inside this blob is strictly RIP-relative or relative to `rbx`
// (`stub_base`) / `r12` (`shm`), with zero references to warden symbols, GOT
// entries, TLS, or stack canaries.

global_asm!(
    ".pushsection .text.rvisor_systrap_stub,\"ax\",@progbits",
    ".balign 16",
    ".globl __rvisor_stub_code_start",
    "__rvisor_stub_code_start:",

    // =======================================================================
    // SECTION 1: Bootstrap-only code (`__rvisor_stub_code_start .. __rvisor_stub_mm_start`)
    // Runs on Thread 0 before any filter exists; never allowed by any runtime filter.
    // =======================================================================

    // -----------------------------------------------------------------------
    // __rvisor_stub_entry(rdi = stub_base)
    // Entered on Thread 0's `STUB_MM_STACK` immediately after pure-asm child
    // bootstrap. Clears `%fs`/`%gs`, blocks all maskable signals, unmaps all
    // warden memory outside `[stub_base, stub_base + STUB_REGION_SIZE)`,
    // resets signals 1..=64 to `SIG_DFL`, installs `rt_sigaction` for the 7
    // trapped signals plus `BOOT_SIG`, then installs Thread 0's MM-thread
    // seccomp filter and jumps into `__rvisor_stub_mm_start` (which eagerly
    // clones slot 0 before entering the MM loop; slots 1+ are cloned on demand
    // via `CMD_CLONE_VCPU`).
    // -----------------------------------------------------------------------
    ".globl __rvisor_stub_entry",
    "__rvisor_stub_entry:",
    "cld",
    "mov rbx, rdi",
    "lea r12, [rbx + {PROC_SHM_OFFSET}]",
    "lea r15, [rbx + {MM_REQ_OFFSET}]",

    // 1. Zero hardware fs_base / gs_base in pure asm (never touches compiled Rust code).
    "mov eax, 158",                 // SYS_ARCH_PRCTL
    "mov edi, 0x1002",              // ARCH_SET_FS
    "xor esi, esi",
    "syscall",
    "mov eax, 158",                 // SYS_ARCH_PRCTL
    "mov edi, 0x1001",              // ARCH_SET_GS
    "xor esi, esi",
    "syscall",

    // 2. Block all maskable signals before unmapping parent VMAs.
    //    Thread 0 keeps ALL maskable signals blocked for its entire lifetime;
    //    slot 0 inherits this all-blocked mask at `clone`.
    "sub rsp, 64",
    "mov qword ptr [rsp + 32], -1",
    "mov eax, 14",                  // SYS_RT_SIGPROCMASK
    "mov edi, 2",                   // SIG_SETMASK
    "lea rsi, [rsp + 32]",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    // 3. Install `BOOT_SIG` handler + `PR_SET_NO_NEW_PRIVS` ONCE before cloning slot 0,
    //    then immediately clone slot 0 so its `sigaltstack` + self-`tkill(BOOT_SIG)` +
    //    standalone vCPU BPF JIT run in parallel with Thread 0's `munmap`, `SIG_DFL`
    //    resets, remaining 7 `rt_sigaction`s, and `mm_bpf` JIT.
    "lea rax, [rip + __rvisor_stub_sighandler]",
    "mov qword ptr [rsp + 0], rax",
    "mov qword ptr [rsp + 8], 0x0c000004",
    "lea rax, [rip + __rvisor_stub_sigrestorer]",
    "mov qword ptr [rsp + 16], rax",
    "mov qword ptr [rsp + 24], -1",
    "mov edi, {BOOT_SIG}",          // SIGRTMAX - 1 (63)
    "call .Lst_install_sigact",

    "mov eax, 157",                 // SYS_PRCTL
    "mov edi, 38",                  // PR_SET_NO_NEW_PRIVS (inherited by slot 0)
    "mov esi, 1",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "mov eax, 56",                  // SYS_CLONE (slot 0)
    "mov edi, {VCPU_CLONE_FLAGS}",
    "lea rsi, [rbx + {ALTSTACK_SLOT0_TOP}]",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jz .Lst_entry_slot0_child",
    "js .Lst_boot_fatal",
    "mov rbp, rax",                 // save slot0_tid across Thread 0's remaining bootstrap

    // 4. Unmap [0, stub_base) and [stub_base + STUB_REGION_SIZE, LINUX_TASK_SIZE_MAX).
    //    Slot 0 only accesses addresses inside `[stub_base, stub_base + STUB_REGION_SIZE)`.
    "mov eax, 11",                  // SYS_MUNMAP
    "xor edi, edi",
    "mov rsi, rbx",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "lea rdi, [rbx + {STUB_REGION_SIZE}]",
    "mov rsi, {TASK_SIZE_MAX}",
    "sub rsi, rdi",
    "jbe .Lst_entry_upper_done",
    "mov eax, 11",                  // SYS_MUNMAP
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    ".Lst_entry_upper_done:",

    // 5. Reset all non-installed signals in 1..=64 to SIG_DFL so no inherited warden
    //    signal handler pointers remain in the kernel table. Skip SIGKILL(9), SIGSTOP(19),
    //    BOOT_SIG(63) (already installed), and the 7 signals installed below (`RESET_SIG_SKIP_MASK`).
    "mov qword ptr [rsp + 0], 0",
    "mov qword ptr [rsp + 8], 0",
    "mov qword ptr [rsp + 16], 0",
    "mov qword ptr [rsp + 24], 0",
    "mov r14, {RESET_SIG_SKIP_MASK}",
    "xor r13d, r13d",
    ".Lst_reset_sig_loop:",
    "cmp r13d, 64",
    "jae .Lst_reset_sig_done",
    "bt r14, r13",
    "jc .Lst_reset_sig_next",
    "mov eax, 13",                  // SYS_RT_SIGACTION
    "lea edi, [r13 + 1]",
    "mov rsi, rsp",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    ".Lst_reset_sig_next:",
    "inc r13d",
    "jmp .Lst_reset_sig_loop",
    ".Lst_reset_sig_done:",

    // 6. Install process-wide rt_sigaction for SIGSYS(31), SIGSEGV(11), SIGBUS(7),
    //    SIGFPE(8), SIGILL(4), SIGTRAP(5), and KICK_SIG(64 = SIGRTMAX).
    //    sa_flags = SA_SIGINFO(0x4) | SA_ONSTACK(0x08000000) | SA_RESTORER(0x04000000)
    //    sa_mask  = -1 (blocks all maskable signals, including KICK_SIG, for the entire
    //               duration of __rvisor_stub_sighandler and __rvisor_stub_sigrestorer).
    "lea rax, [rip + __rvisor_stub_sighandler]",
    "mov qword ptr [rsp + 0], rax",
    "mov qword ptr [rsp + 8], 0x0c000004",
    "lea rax, [rip + __rvisor_stub_sigrestorer]",
    "mov qword ptr [rsp + 16], rax",
    "mov qword ptr [rsp + 24], -1",

    "mov edi, 31",                  // SIGSYS
    "call .Lst_install_sigact",
    "mov edi, 11",                  // SIGSEGV
    "call .Lst_install_sigact",
    "mov edi, 7",                   // SIGBUS
    "call .Lst_install_sigact",
    "mov edi, 8",                   // SIGFPE
    "call .Lst_install_sigact",
    "mov edi, 4",                   // SIGILL
    "call .Lst_install_sigact",
    "mov edi, 5",                   // SIGTRAP
    "call .Lst_install_sigact",
    "mov edi, {KICK_SIG}",          // SIGRTMAX (64)
    "call .Lst_install_sigact",

    // 7. Thread 0 (MM thread): install the MM-thread seccomp filter and jump into the MM loop.
    "mov eax, 157",                 // SYS_PRCTL
    "mov edi, 22",                  // PR_SET_SECCOMP
    "mov esi, 2",                   // SECCOMP_MODE_FILTER
    "lea rdx, [r12 + {OFF_MM_BPF_FPROG}]",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",

    "add rsp, 64",
    "jmp __rvisor_stub_mm_start",

    // Bootstrap slot-0 vCPU thread (Section 1, runs concurrently with Thread 0 before any
    // filter is active on slot 0): install `sigaltstack`, queue `BOOT_SIG` directly on
    // itself via `tkill(gettid(), BOOT_SIG)`, and enter `__rvisor_stub_sighandler` via
    // `rt_sigsuspend` -> `.Lst_vcpu_boot` (which installs `standalone_vcpu_bpf`).
    ".Lst_entry_slot0_child:",
    "sub rsp, 32",
    "lea rax, [rbx + {ALTSTACK_SLOT0_SP}]",
    "mov qword ptr [rsp + 0], rax",                 // ss_sp
    "mov qword ptr [rsp + 8], 0",                   // ss_flags = 0, _pad = 0
    "mov qword ptr [rsp + 16], {ALTSTACK_SLOT_SIZE}", // ss_size
    "mov eax, 131",                                 // SYS_SIGALTSTACK
    "mov rdi, rsp",
    "xor esi, esi",
    "syscall",
    "test rax, rax",
    "jnz .Lst_entry_slot0_die",
    "mov eax, 186",                                 // SYS_GETTID
    "syscall",
    "mov rdi, rax",
    "mov esi, {BOOT_SIG}",
    "mov eax, 200",                                 // SYS_TKILL(tid, BOOT_SIG)
    "syscall",
    "test rax, rax",
    "jnz .Lst_entry_slot0_die",
    "mov eax, 130",                                 // SYS_RT_SIGSUSPEND
    "lea rdi, [r15 + {OFF_BOOT_SIGMASK}]",
    "mov esi, 8",
    "syscall",
    ".Lst_entry_slot0_die:",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "mov edi, 125",
    "syscall",
    "ud2",

    // Helper: install KernelSigAction at [rsp + 8] (caller's [rsp]) for signo in edi.
    ".Lst_install_sigact:",
    "mov eax, 13",                  // SYS_RT_SIGACTION
    "lea rsi, [rsp + 8]",
    "xor edx, edx",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "js .Lst_boot_fatal",
    "ret",

    // MM reply bytes: entry i = i + 1 (sealed, read-only data; see `.Lst_mm_reply`).
    ".Lst_status_table:",
    ".set .Lst_status_idx, 1",
    ".rept 255",
    ".byte .Lst_status_idx",
    ".set .Lst_status_idx, .Lst_status_idx + 1",
    ".endr",

    // Thread 0 pre-filter fatal error path (still in Section 1, r12 = ProcShm).
    ".Lst_boot_fatal:",
    "mov qword ptr [r12 + {OFF_PROC_STUB_ERR}], rax",
    "mov eax, {STATE_STUB_DEAD}",
    "xchg dword ptr [r12 + {OFF_PROC_STATE}], eax",
    "mov eax, 202",                 // SYS_FUTEX wake mm_ack_seq
    "lea rdi, [r12 + {OFF_MM_ACK_SEQ}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 231",                 // SYS_EXIT_GROUP
    "mov edi, 127",
    "syscall",
    "ud2",

    // =======================================================================
    // SECTION 2: MM-thread runtime (`__rvisor_stub_mm_start .. __rvisor_stub_vcpu_start`)
    // Executed by Thread 0 under the MM-thread filter, and by a freshly cloned vCPU
    // thread (same filter, inherited) until it installs its own vCPU filter.
    // Registers: rbx = stub_base, r12 = ProcShm (RW), r15 = mm_req (RO), r14d = last_seq.
    // Requests and their arguments come only from registers and the RO page; RW memory
    // (`mm_spin_hint`) only decides whether Thread 0 spins before it sleeps.
    // =======================================================================
    ".balign 16",
    ".globl __rvisor_stub_mm_start",
    "__rvisor_stub_mm_start:",
    "xor r14d, r14d",               // last_seq = 0 (matches initial mm_req.mm_seq = 0)
    // Slot 0 was already cloned in `__rvisor_stub_entry` before `munmap` / `rt_sigaction`;
    // publish its tid (`rbp`) in `mm_ret`, reply 0 on `STUB_REPLY_FD`, and enter the MM loop.
    "mov rax, rbp",
    "jmp .Lst_mm_ok",

    ".Lst_mm_wait_start:",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_dispatch",

    // Spin phase (reads immutable spin_tsc from stub-RO MmReqPage), only when the
    // warden's `mm_spin_hint` for this wait is set.
    "mov r8, qword ptr [r15 + {OFF_MM_SPIN_TSC}]",
    "test r8, r8",
    "jz .Lst_mm_futex_loop",
    "cmp dword ptr [r12 + {OFF_MM_SPIN_HINT}], 0",
    "je .Lst_mm_futex_loop",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "add r8, rax",
    ".Lst_mm_spin_outer:",
    "mov ecx, 16",
    ".Lst_mm_spin_inner:",
    "pause",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_dispatch",
    "dec ecx",
    "jnz .Lst_mm_spin_inner",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "sub rax, r8",
    "js .Lst_mm_spin_outer",

    // Futex sleep phase on RO `mm_req.mm_seq` (Dekker-ordered against warden).
    ".Lst_mm_futex_loop:",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_dispatch",
    "mov edx, 1",
    "xchg dword ptr [r12 + {OFF_MM_SLEEPING}], edx",
    "mov eax, dword ptr [r15 + {OFF_MM_SEQ}]",
    "cmp eax, r14d",
    "jne .Lst_mm_clear_sleep_dispatch",
    "mov eax, 202",                 // SYS_FUTEX
    "lea rdi, [r15 + {OFF_MM_SEQ}]",
    "xor esi, esi",                 // FUTEX_WAIT (shared, read-only uaddr)
    "mov edx, r14d",                // expected == last_seq
    "mov r8, qword ptr [r15 + {OFF_MM_LIFELINE_SEC}]",
    "or r8, qword ptr [r15 + {OFF_MM_LIFELINE_NSEC}]",
    "xor r10d, r10d",               // NULL timeout when lifeline disabled
    "lea r9, [r15 + {OFF_MM_LIFELINE_SEC}]",
    "test r8, r8",
    "cmovnz r10, r9",               // &lifeline_ts when lifeline enabled
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov dword ptr [r12 + {OFF_MM_SLEEPING}], 0",
    "cmp rax, -14",                 // -EFAULT (fail closed if kernel rejects RO futex)
    "je .Lst_mm_fatal",
    "cmp rax, -110",                // -ETIMEDOUT -> probe lifeline socket
    "jne .Lst_mm_futex_loop",
    // Lifeline probe: recvfrom(STUB_SOCK_FD=3, rsp_scratch, 1, MSG_PEEK|MSG_DONTWAIT, NULL, NULL).
    // Never reads from `rsp_scratch` (stack is RW to guest).
    "sub rsp, 16",
    "mov eax, 45",                  // SYS_RECVFROM
    "mov edi, {STUB_SOCK_FD}",
    "mov rsi, rsp",
    "mov edx, 1",
    "mov r10d, {MSG_PEEK_DONTWAIT}",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "add rsp, 16",
    "test rax, rax",
    "jz .Lst_mm_lifeline_eof",      // 0 (EOF): all warden copies of parent_sock closed
    "jg .Lst_mm_futex_loop",        // >0: queued message, peer alive
    "cmp rax, -11",                 // -EAGAIN: peer alive, no message queued
    "je .Lst_mm_futex_loop",
    "cmp rax, -4",                  // -EINTR: retry
    "je .Lst_mm_futex_loop",
    ".Lst_mm_lifeline_eof:",
    "mov eax, 231",                 // SYS_EXIT_GROUP
    "xor edi, edi",
    "syscall",
    "ud2",

    ".Lst_mm_clear_sleep_dispatch:",
    "mov dword ptr [r12 + {OFF_MM_SLEEPING}], 0",

    ".Lst_mm_dispatch:",
    "mov r14d, eax",                // latch new sequence number in register
    "mov eax, dword ptr [r15 + {OFF_MM_CMD}]",
    "cmp eax, {CMD_MMAP}",
    "je .Lst_mm_cmd_mmap",
    "cmp eax, {CMD_MPROTECT}",
    "je .Lst_mm_cmd_mprotect",
    "cmp eax, {CMD_MUNMAP}",
    "je .Lst_mm_cmd_munmap",
    "cmp eax, {CMD_CLONE_VCPU}",
    "je .Lst_mm_cmd_clone",
    "cmp eax, {CMD_MMAP_INSTALL}",
    "je .Lst_mm_cmd_mmap",
    "cmp eax, {CMD_MMAP_FD}",
    "je .Lst_mm_cmd_mmap_fd",
    "cmp eax, {CMD_CLOSE}",
    "je .Lst_mm_cmd_close",
    "mov rax, -22",                                 // -EINVAL
    "jmp .Lst_mm_err",

    // --- CMD_CLONE_VCPU: clone a vCPU thread ---
    // The child inherits the MM-thread filter, the all-blocked signal mask, NO_NEW_PRIVS,
    // and fs_base = gs_base = 0.
    ".Lst_mm_cmd_clone:",
    "mov eax, 56",                                  // SYS_CLONE
    "mov edi, {VCPU_CLONE_FLAGS}",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG0}]",     // child sp = top of its altstack
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jz .Lst_mm_clone_child",
    "jns .Lst_mm_ok",
    "jmp .Lst_mm_err",

    // New vCPU thread: register + RO-page-only path. Wait in `rt_sigsuspend` for the
    // warden's process-directed BOOT_SIG, which enters `__rvisor_stub_sighandler` on the
    // new altstack and continues at `.Lst_vcpu_boot`.
    ".Lst_mm_clone_child:",
    "mov eax, 131",                                 // SYS_SIGALTSTACK
    "lea rdi, [r15 + {OFF_CLONE_SS}]",
    "xor esi, esi",
    "syscall",
    "test rax, rax",
    "jnz .Lst_mm_child_die",
    "mov eax, 130",                                 // SYS_RT_SIGSUSPEND
    "lea rdi, [r15 + {OFF_BOOT_SIGMASK}]",
    "mov esi, 8",
    "syscall",
    ".Lst_mm_child_die:",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "mov edi, 125",
    "syscall",
    "ud2",

    // vCPU thread boot, entered from the signal handler on BOOT_SIG (rbx = stub_base,
    // r12 = this thread's VcpuShm). Slot 0 (cloned before `mm_bpf`) installs its
    // standalone vCPU filter from ProcShm; slots 1+ stack `vcpu_bpf` from the RO page
    // on top of the inherited `mm_bpf`.
    ".Lst_vcpu_boot:",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], 0",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], 0",
    "lea rdx, [rbx + {MM_REQ_VCPU_FPROG}]",
    "lea rax, [rbx + {VCPU_SHM_OFFSET}]",
    "cmp r12, rax",
    "jne 1f",
    "lea rdx, [rbx + {PROC_SHM_SLOT0_BPF_FPROG}]",
    "1:",
    "mov eax, 157",                                 // SYS_PRCTL
    "mov edi, 22",                                  // PR_SET_SECCOMP
    "mov esi, 2",                                   // SECCOMP_MODE_FILTER
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jnz .Lst_vcpu_boot_fatal",
    "jmp .Lst_sig_bootstrap_done",

    ".Lst_vcpu_boot_fatal:",
    "mov qword ptr [r12 + {OFF_STUB_ERR}], rax",
    "mov eax, {STATE_STUB_DEAD}",
    "xchg dword ptr [r12 + {OFF_STATE}], eax",
    "mov eax, 202",                                 // SYS_FUTEX wake state
    "lea rdi, [r12 + {OFF_STATE}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "mov edi, 124",
    "syscall",
    "ud2",

    // --- CMD_MMAP: recvmsg(fd=3) SCM_RIGHTS fd, mmap, close(fd) ---
    ".Lst_mm_cmd_mmap:",
    "sub rsp, 128",
    ".Lst_mm_mmap_recv:",
    "mov rdi, rsp",
    "xor eax, eax",
    "mov ecx, 14",
    "rep stosq",
    "lea rax, [rsp + 104]",
    "mov qword ptr [rsp + 64], rax",                // iov.iov_base
    "mov qword ptr [rsp + 72], 1",                  // iov.iov_len = 1
    "lea rax, [rsp + 64]",
    "mov qword ptr [rsp + 16], rax",                // msg.msg_iov
    "mov qword ptr [rsp + 24], 1",                  // msg.msg_iovlen = 1
    "lea rax, [rsp + 80]",
    "mov qword ptr [rsp + 32], rax",                // msg.msg_control
    "mov qword ptr [rsp + 40], 24",                 // msg.msg_controllen = CMSG_SPACE(4)

    "mov eax, 47",                                  // SYS_RECVMSG
    "mov edi, {STUB_SOCK_FD}",
    "mov rsi, rsp",
    "mov edx, 0x40000000",                          // MSG_CMSG_CLOEXEC
    "syscall",
    "cmp rax, -4",                                  // -EINTR
    "je .Lst_mm_mmap_recv",
    "test rax, rax",
    "jle .Lst_mm_mmap_recv_err",

    "cmp qword ptr [rsp + 40], 20",                 // msg_controllen >= CMSG_LEN(4)
    "jb .Lst_mm_mmap_bad_cmsg",
    "cmp qword ptr [rsp + 80], 20",                 // cmsg_len >= CMSG_LEN(4)
    "jb .Lst_mm_mmap_bad_cmsg",
    "cmp dword ptr [rsp + 88], 1",                  // cmsg_level == SOL_SOCKET
    "jne .Lst_mm_mmap_bad_cmsg",
    "cmp dword ptr [rsp + 92], 1",                  // cmsg_type == SCM_RIGHTS
    "jne .Lst_mm_mmap_bad_cmsg",
    // Guest code cannot create fds and bootstrap closed 0..=2, so SCM_RIGHTS always
    // lands on fd 0. Use 0, never the fd number in the guest-writable cmsg buffer.
    "cmp dword ptr [rsp + 96], 0",
    "jne .Lst_mm_mmap_bad_cmsg",
    "add rsp, 128",
    "cmp dword ptr [r15 + {OFF_MM_CMD}], {CMD_MMAP_INSTALL}",
    "je .Lst_mm_install",

    // CMD_MMAP: map fd 0, then close it.
    "mov eax, 9",                                   // SYS_MMAP
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",     // addr (from RO MmReqPage)
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",     // len
    "mov rdx, qword ptr [r15 + {OFF_MM_ARG2}]",     // prot
    "mov r10, qword ptr [r15 + {OFF_MM_ARG3}]",     // flags
    "xor r8d, r8d",                                 // fd 0
    "mov r9,  qword ptr [r15 + {OFF_MM_ARG4}]",     // offset
    "syscall",
    "mov r13, rax",
    "mov eax, 3",                                   // SYS_CLOSE(0)
    "xor edi, edi",
    "syscall",
    "mov rax, r13",
    "jmp .Lst_mm_done_addr",

    // CMD_MMAP_INSTALL: move fd 0 to the warden-chosen cache fd `mm_arg5`, then map it.
    ".Lst_mm_install:",
    "mov eax, 292",                                 // SYS_DUP3(0, mm_arg5, 0)
    "xor edi, edi",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG5}]",
    "xor edx, edx",
    "syscall",
    "mov r13, rax",
    "mov eax, 3",                                   // SYS_CLOSE(0)
    "xor edi, edi",
    "syscall",
    "test r13, r13",
    "jns .Lst_mm_cmd_mmap_fd",
    "mov rax, r13",
    "jmp .Lst_mm_err",

    // CMD_MMAP_FD: map the cached fd `mm_arg5`.
    ".Lst_mm_cmd_mmap_fd:",
    "mov eax, 9",                                   // SYS_MMAP
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",
    "mov rdx, qword ptr [r15 + {OFF_MM_ARG2}]",
    "mov r10, qword ptr [r15 + {OFF_MM_ARG3}]",
    "mov r8,  qword ptr [r15 + {OFF_MM_ARG5}]",
    "mov r9,  qword ptr [r15 + {OFF_MM_ARG4}]",
    "syscall",
    "jmp .Lst_mm_done_addr",

    // CMD_CLOSE: drop the cached fd `mm_arg5`.
    ".Lst_mm_cmd_close:",
    "mov eax, 3",                                   // SYS_CLOSE
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG5}]",
    "syscall",
    "jmp .Lst_mm_done_zero",

    // The msghdr lives on a guest-writable stack: a failed `recvmsg` may leave the fd
    // queued (the next request would get it) and an empty one may install it on fd 0.
    // Either way the socket is out of step with the requests, so die.
    ".Lst_mm_mmap_recv_err:",
    "jmp .Lst_mm_fatal",

    ".Lst_mm_mmap_bad_cmsg:",
    "add rsp, 128",
    "mov eax, 3",                                   // SYS_CLOSE(0), in case an fd arrived
    "xor edi, edi",
    "syscall",
    "mov rax, -5",                                  // -EIO
    "jmp .Lst_mm_err",

    // --- CMD_MPROTECT ---
    ".Lst_mm_cmd_mprotect:",
    "mov eax, 10",                                  // SYS_MPROTECT
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",
    "mov rdx, qword ptr [r15 + {OFF_MM_ARG2}]",
    "syscall",
    "jmp .Lst_mm_done_zero",

    // --- CMD_MUNMAP ---
    ".Lst_mm_cmd_munmap:",
    "mov eax, 11",                                  // SYS_MUNMAP
    "mov rdi, qword ptr [r15 + {OFF_MM_ARG0}]",
    "mov rsi, qword ptr [r15 + {OFF_MM_ARG1}]",
    "syscall",

    // --- Completion. The authoritative result is one byte Thread 0 `pwrite64`s into the
    // reply memfd (STUB_REPLY_FD, never mapped in the stub), taken from a sealed-code table
    // and selected by a register: guest code can neither write that file nor change the
    // byte. Byte = status + 1 with status 0 = success, 1..=253 = errno, 254 = any other
    // failure; 0 means "no reply yet". `mm_ret` / `mm_ack_seq` in RW ProcShm are hints.
    ".Lst_mm_done_zero:",                           // success iff rax == 0
    "test rax, rax",
    "jz .Lst_mm_ok",
    "jmp .Lst_mm_err",
    ".Lst_mm_done_addr:",                           // success iff rax == mm_arg0
    "cmp rax, qword ptr [r15 + {OFF_MM_ARG0}]",
    "je .Lst_mm_ok",
    ".Lst_mm_err:",                                 // rax = -errno
    "mov qword ptr [r12 + {OFF_MM_RET}], rax",
    "mov r13, rax",
    "neg r13",
    "lea rcx, [r13 - 1]",
    "cmp rcx, 252",
    "jbe .Lst_mm_reply",
    "mov r13d, 254",
    "jmp .Lst_mm_reply",
    ".Lst_mm_ok:",
    "mov qword ptr [r12 + {OFF_MM_RET}], rax",
    "xor r13d, r13d",
    ".Lst_mm_reply:",
    "mov eax, 18",                                  // SYS_PWRITE64(STUB_REPLY_FD, &table[r13], 1, 0)
    "mov edi, {STUB_REPLY_FD}",
    "lea rsi, [rip + .Lst_status_table]",
    "add rsi, r13",
    "mov edx, 1",
    "xor r10d, r10d",
    "syscall",

    ".Lst_mm_publish_ack:",
    "mov eax, r14d",
    "xchg dword ptr [r12 + {OFF_MM_ACK_SEQ}], eax",
    "cmp dword ptr [r12 + {OFF_MM_WARDEN_SLEEPING}], 0",
    "je .Lst_mm_wait_start",
    "mov eax, 202",                                 // SYS_FUTEX
    "lea rdi, [r12 + {OFF_MM_ACK_SEQ}]",
    "mov esi, 1",                                   // FUTEX_WAKE (shared)
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "jmp .Lst_mm_wait_start",

    ".Lst_mm_fatal:",
    "mov qword ptr [r12 + {OFF_MM_ERR}], rax",
    "mov qword ptr [r12 + {OFF_PROC_STUB_ERR}], rax",
    "mov eax, {STATE_STUB_DEAD}",
    "xchg dword ptr [r12 + {OFF_PROC_STATE}], eax",
    "mov eax, 202",                                 // SYS_FUTEX wake mm_ack_seq
    "lea rdi, [r12 + {OFF_MM_ACK_SEQ}]",
    "mov esi, 1",
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "mov edi, 126",
    "syscall",
    "ud2",

    // =======================================================================
    // SECTION 3: vCPU-thread runtime (`__rvisor_stub_vcpu_start .. __rvisor_stub_code_end`)
    // Executed by every vCPU thread under the MM-thread filter plus the vCPU filter.
    // Allowed syscalls ONLY: rt_sigreturn(15), futex(202), rt_sigtimedwait(128),
    // exit_group(231) (plus arch_prctl(158) ONLY when FSGSBASE is unavailable).
    // ZERO mmap/mprotect/munmap/recvmsg/close syscalls exist in this window.
    // Registers: rbx = stub_base, r12 = this thread's VcpuShm, r13 = ucontext_t*.
    // =======================================================================
    ".balign 16",
    ".globl __rvisor_stub_vcpu_start",
    "__rvisor_stub_vcpu_start:",

    // -----------------------------------------------------------------------
    // __rvisor_stub_sigrestorer: exact SA_RESTORER trampoline inside vCPU window
    // -----------------------------------------------------------------------
    "__rvisor_stub_sigrestorer:",
    "mov eax, 15",                  // SYS_RT_SIGRETURN
    "syscall",
    "ud2",

    // -----------------------------------------------------------------------
    // __rvisor_stub_sighandler(edi = signo, rsi = siginfo, rdx = ucontext)
    // Always executes on `sigaltstack` with all maskable signals blocked by
    // `sa_mask = -1`, so `r13` (`ucontext_t*`) is always valid and `KICK_SIG`
    // can never interrupt stub execution.
    // -----------------------------------------------------------------------
    ".balign 16",
    "__rvisor_stub_sighandler:",
    "cld",
    "lea rbx, [rip + __rvisor_stub_code_start]",
    "mov r13, rdx",                 // ucontext_t*
    "mov r14, rsi",                 // siginfo_t*
    "mov r15d, edi",                // signo

    // This thread's VcpuShm slot = (rsp - altstack array) >> ALTSTACK_SHIFT. The kernel
    // always delivers onto this thread's own altstack, so `rsp` identifies the thread.
    "mov r12, rsp",
    "sub r12, rbx",
    "sub r12, {ALTSTACK_OFFSET}",
    "shr r12, {ALTSTACK_SHIFT}",
    "cmp r12, {MAX_VCPU_THREADS}",
    "jae .Lst_sig_bad_stack",
    "shl r12, 12",
    "lea r12, [rbx + r12 + {VCPU_SHM_OFFSET}]",

    // First entry of a new thread? Dispatch on the kernel-supplied signal number, never
    // on shared memory. A guest that somehow receives BOOT_SIG reaches `prctl` in the MM
    // window, which its vCPU filter traps while SIGSYS is blocked: the process dies.
    "cmp r15d, {BOOT_SIG}",
    "je .Lst_vcpu_boot",
    "cmp r15d, {KICK_SIG}",
    "je .Lst_sig_kick",
    "cmp r15d, 4",                                  // SIGILL
    "jne .Lst_sig_guest_trap",
    "lea rax, [rip + __rvisor_stub_ut_slow_resume]",
    "cmp qword ptr [r13 + {UC_RIP}], rax",
    "je .Lst_sig_resume_guest",                     // patched-mode resume via rt_sigreturn
    "jmp .Lst_sig_guest_trap",

    // KICK_SIG inside patched-mode stub code (signals are unblocked there). In the fast
    // resume tail the warden's resume registers are still intact in shm: report the kick
    // with them. Anywhere else in the stub, latch it for the patched path to report.
    ".Lst_sig_kick:",
    "mov rax, qword ptr [r13 + {UC_RIP}]",
    "lea rcx, [rip + __rvisor_stub_ut_tail]",
    "cmp rax, rcx",
    "jb 1f",
    "lea rcx, [rip + __rvisor_stub_ut_tail_end]",
    "cmp rax, rcx",
    "jb .Lst_sig_ut_tail_kick",
    "1:",
    "lea rcx, [rip + __rvisor_stub_vcpu_start]",
    "cmp rax, rcx",
    "jb 2f",
    "lea rcx, [rip + __rvisor_stub_code_end]",
    "cmp rax, rcx",
    "jb .Lst_sig_kick_latch",
    "2:",
    "lea rcx, [rbx + {UT_TRAMP_OFFSET}]",
    "sub rax, rcx",
    "cmp rax, {UT_TRAMP_SIZE}",
    "jae .Lst_sig_guest_trap",
    ".Lst_sig_kick_latch:",
    "mov dword ptr [r12 + {OFF_UT_KICK}], 1",
    "ret",

    ".Lst_sig_ut_tail_kick:",
    "mov dword ptr [r12 + {OFF_UT_KICK}], 0",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_KICKED}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_bad_stack:",
    "ud2",

    ".Lst_sig_bootstrap_done:",
    "mov edi, {STATE_STUB_READY}",
    "call .Lst_publish_and_wake_warden",
    "call .Lst_stub_cmd_loop",
    "jmp .Lst_sig_resume_guest",

    // --- Normal guest trap (SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG) ---
    ".Lst_sig_guest_trap:",
    // Save GPRs from ucontext_t (r13) -> shm.regs (r12 + OFF_REGS).
    "mov rax, qword ptr [r13 + {UC_R15}];    mov qword ptr [r12 + {OFF_REGS_R15}], rax",
    "mov rax, qword ptr [r13 + {UC_R14}];    mov qword ptr [r12 + {OFF_REGS_R14}], rax",
    "mov rax, qword ptr [r13 + {UC_R13}];    mov qword ptr [r12 + {OFF_REGS_R13}], rax",
    "mov rax, qword ptr [r13 + {UC_R12}];    mov qword ptr [r12 + {OFF_REGS_R12}], rax",
    "mov rax, qword ptr [r13 + {UC_RBP}];    mov qword ptr [r12 + {OFF_REGS_RBP}], rax",
    "mov rax, qword ptr [r13 + {UC_RBX}];    mov qword ptr [r12 + {OFF_REGS_RBX}], rax",
    "mov rax, qword ptr [r13 + {UC_R11}];    mov qword ptr [r12 + {OFF_REGS_R11}], rax",
    "mov rax, qword ptr [r13 + {UC_R10}];    mov qword ptr [r12 + {OFF_REGS_R10}], rax",
    "mov rax, qword ptr [r13 + {UC_R9}];     mov qword ptr [r12 + {OFF_REGS_R9}], rax",
    "mov rax, qword ptr [r13 + {UC_R8}];     mov qword ptr [r12 + {OFF_REGS_R8}], rax",
    "mov rax, qword ptr [r13 + {UC_RAX}];    mov qword ptr [r12 + {OFF_REGS_RAX}], rax",
    "mov rax, qword ptr [r13 + {UC_RCX}];    mov qword ptr [r12 + {OFF_REGS_RCX}], rax",
    "mov rax, qword ptr [r13 + {UC_RDX}];    mov qword ptr [r12 + {OFF_REGS_RDX}], rax",
    "mov rax, qword ptr [r13 + {UC_RSI}];    mov qword ptr [r12 + {OFF_REGS_RSI}], rax",
    "mov rax, qword ptr [r13 + {UC_RDI}];    mov qword ptr [r12 + {OFF_REGS_RDI}], rax",
    "mov rax, qword ptr [r13 + {UC_RIP}];    mov qword ptr [r12 + {OFF_REGS_RIP}], rax",
    "mov rax, qword ptr [r13 + {UC_EFL}];    mov qword ptr [r12 + {OFF_REGS_EFLAGS}], rax",
    "mov rax, qword ptr [r13 + {UC_RSP}];    mov qword ptr [r12 + {OFF_REGS_RSP}], rax",

    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 0]; mov qword ptr [r12 + {OFF_REGS_CS}], rax",
    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 2]; mov qword ptr [r12 + {OFF_REGS_GS}], rax",
    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 4]; mov qword ptr [r12 + {OFF_REGS_FS}], rax",
    "movzx eax, word ptr [r13 + {UC_CSGSFS} + 6]; mov qword ptr [r12 + {OFF_REGS_SS}], rax",
    "mov qword ptr [r12 + {OFF_REGS_DS}], 0x2b",
    "mov qword ptr [r12 + {OFF_REGS_ES}], 0x2b",

    // Capture live fs_base/gs_base (reads immutable has_fsgsbase from RO MmReqPage).
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_sig_read_cached_bases",
    "rdfsbase rax",
    "mov qword ptr [r12 + {OFF_REGS_FS_BASE}], rax",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "rdgsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    // Patching on: hardware %gs = this thread's VcpuShm is the guest's gs_base 0.
    "cmp rax, r12",
    "jne 1f",
    "cmp dword ptr [rbx + {MM_REQ_UT_ON}], 0",
    "je 1f",
    "xor eax, eax",
    "1:",
    "mov qword ptr [r12 + {OFF_REGS_GS_BASE}], rax",
    "jmp .Lst_sig_bases_done",
    ".Lst_sig_read_cached_bases:",
    "mov rax, qword ptr [r12 + {OFF_CACHED_FS_BASE}]",
    "mov qword ptr [r12 + {OFF_REGS_FS_BASE}], rax",
    "mov rax, qword ptr [r12 + {OFF_CACHED_GS_BASE}]",
    "mov qword ptr [r12 + {OFF_REGS_GS_BASE}], rax",
    ".Lst_sig_bases_done:",

    // Save siginfo & fault details.
    "mov dword ptr [r12 + {OFF_SIG_SIGNO}], r15d",
    "mov eax, dword ptr [r14 + 8]",                 // si_code
    "mov dword ptr [r12 + {OFF_SIG_CODE}], eax",
    "mov rax, qword ptr [r14 + 16]",                // si_addr
    "mov qword ptr [r12 + {OFF_SIG_ADDR}], rax",
    "mov rax, qword ptr [r13 + {UC_ERR}]",
    "mov qword ptr [r12 + {OFF_SIG_ERR}], rax",
    "mov rax, qword ptr [r13 + {UC_TRAPNO}]",
    "mov qword ptr [r12 + {OFF_SIG_TRAPNO}], rax",

    // Classify signo (M6: strict SIGSYS si_code/si_arch and SIGSEGV trapno == #PF checks).
    "cmp r15d, 31",                                 // SIGSYS
    "jne .Lst_sig_not_sys",
    "cmp dword ptr [r14 + 8], {SYS_SECCOMP}",       // si_code == SYS_SECCOMP (1)
    "jne .Lst_sig_sys_as_signal",
    "mov eax, {AUDIT_ARCH_X86_64}",
    "cmp dword ptr [r14 + 28], eax",                // si_arch == AUDIT_ARCH_X86_64
    "jne .Lst_sig_sys_as_signal",
    "mov rax, qword ptr [r13 + {UC_RAX}]",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], rax",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_SYSCALL}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_sys_as_signal:",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_SIGNAL}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_not_sys:",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "cmp r15d, 11",                                 // SIGSEGV
    "jne .Lst_sig_not_segv",
    "cmp qword ptr [r13 + {UC_TRAPNO}], {X86_TRAP_PF}", // only #PF (14) -> Exit::Fault; #GP (13) -> Exit::Signal
    "jne .Lst_sig_other_signal",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_FAULT}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_not_segv:",
    "cmp r15d, {KICK_SIG}",                         // SIGRTMAX (64)
    "jne .Lst_sig_other_signal",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_KICKED}",
    "jmp .Lst_sig_publish_exit",

    ".Lst_sig_other_signal:",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_SIGNAL}",

    ".Lst_sig_publish_exit:",
    "mov edi, {STATE_STUB_EXIT}",
    "call .Lst_publish_and_wake_warden",
    "call .Lst_stub_cmd_loop",

    // --- Restore guest registers into ucontext_t (r13) and rt_sigreturn ---
    ".Lst_sig_resume_guest:",
    "call .Lst_sync_fs_gs_bases",

    "mov rax, qword ptr [r12 + {OFF_REGS_R15}];    mov qword ptr [r13 + {UC_R15}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R14}];    mov qword ptr [r13 + {UC_R14}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R13}];    mov qword ptr [r13 + {UC_R13}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R12}];    mov qword ptr [r13 + {UC_R12}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RBP}];    mov qword ptr [r13 + {UC_RBP}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RBX}];    mov qword ptr [r13 + {UC_RBX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R11}];    mov qword ptr [r13 + {UC_R11}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R10}];    mov qword ptr [r13 + {UC_R10}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R9}];     mov qword ptr [r13 + {UC_R9}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_R8}];     mov qword ptr [r13 + {UC_R8}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RAX}];    mov qword ptr [r13 + {UC_RAX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RCX}];    mov qword ptr [r13 + {UC_RCX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RDX}];    mov qword ptr [r13 + {UC_RDX}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RSI}];    mov qword ptr [r13 + {UC_RSI}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RDI}];    mov qword ptr [r13 + {UC_RDI}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RIP}];    mov qword ptr [r13 + {UC_RIP}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_EFLAGS}]; mov qword ptr [r13 + {UC_EFL}], rax",
    "mov rax, qword ptr [r12 + {OFF_REGS_RSP}];    mov qword ptr [r13 + {UC_RSP}], rax",

    // Unmask ONLY the 7 trapped signals atomically on rt_sigreturn; keep all other
    // maskable signals blocked so non-trapped signals can never disrupt the stub.
    "mov rax, {GUEST_BLOCKED_SIGMASK}",
    "mov qword ptr [r13 + {UC_SIGMASK}], rax",
    "mov dword ptr [r12 + {OFF_STATE}], {STATE_STUB_RUNNING}",
    "ret",

    // -----------------------------------------------------------------------
    // vCPU command loop: .Lst_stub_cmd_loop (rbx = stub_base, r12 = shm, r13 = ucontext_t*)
    // Spins briefly (`spin_tsc` from RO MmReqPage) then sleeps on `futex(FUTEX_WAIT)`.
    // Executes ONLY vCPU commands (RESUME, GET_FP, SET_FP, DRAIN_KICK); MM RPCs
    // run exclusively on Thread 0.
    // -----------------------------------------------------------------------
    ".balign 16",
    ".Lst_stub_cmd_loop:",
    ".Lst_cmd_wait_start:",
    "cmp dword ptr [r12 + {OFF_STATE}], {STATE_WARDEN_CMD}",
    "je .Lst_cmd_dispatch",

    // Spin phase (reads immutable spin_tsc from RO MmReqPage), only when the
    // warden's `spin_hint` for this wait is set.
    "mov r8, qword ptr [rbx + {MM_REQ_SPIN_TSC}]",
    "test r8, r8",
    "jz .Lst_cmd_futex_loop",
    "cmp dword ptr [r12 + {OFF_SPIN_HINT}], 0",
    "je .Lst_cmd_futex_loop",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "add r8, rax",                  // r8 = deadline tsc
    ".Lst_cmd_spin_outer:",
    "mov ecx, 16",
    ".Lst_cmd_spin_inner:",
    "pause",
    "cmp dword ptr [r12 + {OFF_STATE}], {STATE_WARDEN_CMD}",
    "je .Lst_cmd_dispatch",
    "dec ecx",
    "jnz .Lst_cmd_spin_inner",
    "rdtsc",
    "shl rdx, 32",
    "or rax, rdx",
    "sub rax, r8",                  // wraparound-safe signed (now - deadline) < 0
    "js .Lst_cmd_spin_outer",

    // Futex sleep phase (Dekker-ordered against warden's SeqCst store + load).
    ".Lst_cmd_futex_loop:",
    // A kick latched while the warden waits for this thread to exit (state RUNNING: a
    // guest jumped into this loop) is reported instead of sleeping through it.
    "cmp dword ptr [r12 + {OFF_UT_KICK}], 0",
    "je 1f",
    "cmp dword ptr [r12 + {OFF_STATE}], {STATE_STUB_RUNNING}",
    "jne 1f",
    "mov dword ptr [r12 + {OFF_UT_KICK}], 0",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_KICKED}",
    "mov edi, {STATE_STUB_EXIT}",
    "call .Lst_publish_and_wake_warden",
    "jmp .Lst_cmd_wait_start",
    "1:",
    "mov edx, dword ptr [r12 + {OFF_STATE}]",
    "cmp edx, {STATE_WARDEN_CMD}",
    "je .Lst_cmd_dispatch",
    "mov eax, 1",
    "xchg dword ptr [r12 + {OFF_STUB_SLEEPING}], eax",
    "mov edx, dword ptr [r12 + {OFF_STATE}]",
    "cmp edx, {STATE_WARDEN_CMD}",
    "je .Lst_cmd_clear_sleep_dispatch",
    "mov eax, 202",                 // SYS_FUTEX
    "lea rdi, [r12 + {OFF_STATE}]",
    "xor esi, esi",                 // FUTEX_WAIT (shared across processes)
    // edx already holds expected state value
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "mov dword ptr [r12 + {OFF_STUB_SLEEPING}], 0",
    "jmp .Lst_cmd_futex_loop",

    ".Lst_cmd_clear_sleep_dispatch:",
    "mov dword ptr [r12 + {OFF_STUB_SLEEPING}], 0",

    ".Lst_cmd_dispatch:",
    "mov eax, dword ptr [r12 + {OFF_CMD}]",
    "cmp eax, {CMD_RESUME}",
    "je .Lst_cmd_return_resume",
    "cmp eax, {CMD_GET_FP}",
    "je .Lst_cmd_get_fp",
    "cmp eax, {CMD_SET_FP}",
    "je .Lst_cmd_set_fp",
    "cmp eax, {CMD_DRAIN_KICK}",
    "je .Lst_cmd_drain_kick",
    "mov qword ptr [r12 + {OFF_RPC_RET}], -22",     // -EINVAL
    "jmp .Lst_cmd_reply_ready",

    ".Lst_cmd_return_resume:",
    "ret",

    // --- CMD_GET_FP: the image into fp_buf (the warden drops what xstate_bv leaves out) ---
    ".Lst_cmd_get_fp:",
    "test r13, r13",                                // patched mode: FP state is in registers
    "jz .Lst_cmd_get_fp_hw",
    "mov rsi, qword ptr [r13 + {UC_FPREGS}]",
    "test rsi, rsi",
    "jz .Lst_cmd_get_fp_hw",
    "lea rdi, [r12 + {OFF_FP_BUF}]",
    "mov ecx, dword ptr [rbx + {MM_REQ_FP_SIZE}]",  // the frame's xstate_size, <= FP_BUF_MAX
    "rep movsb",
    "jmp .Lst_cmd_get_fp_ok",

    ".Lst_cmd_get_fp_hw:",
    "cmp dword ptr [rbx + {MM_REQ_HAS_XSAVE}], 0",
    "je 1f",
    "mov eax, dword ptr [rbx + {MM_REQ_FP_USER_MASK}]",
    "mov edx, dword ptr [rbx + {MM_REQ_FP_USER_MASK} + 4]",
    "xsave64 [r12 + {OFF_FP_BUF}]",
    "jmp .Lst_cmd_get_fp_ok",
    "1:",
    "fxsave64 [r12 + {OFF_FP_BUF}]",

    ".Lst_cmd_get_fp_ok:",
    "mov qword ptr [r12 + {OFF_RPC_RET}], 0",
    "jmp .Lst_cmd_reply_ready",

    // --- CMD_SET_FP: load the vector components of fp_buf, keep everything else ---
    ".Lst_cmd_set_fp:",
    "test r13, r13",
    "jz .Lst_cmd_set_fp_hw",
    "mov r9, qword ptr [r13 + {UC_FPREGS}]",
    "test r9, r9",
    "jz .Lst_cmd_set_fp_err",
    "xor r10d, r10d",
    "2:",
    "mov ecx, dword ptr [rbx + r10 + {MM_REQ_FP_RANGES}]",
    "lea rsi, [r12 + rcx + {OFF_FP_BUF}]",
    "lea rdi, [r9 + rcx]",
    "mov ecx, dword ptr [rbx + r10 + {MM_REQ_FP_RANGES} + 4]",
    "rep movsb",
    "add r10d, 8",
    "cmp r10d, {FP_RANGES} * 8",
    "jb 2b",
    "mov eax, dword ptr [rbx + {MM_REQ_MXCSR_MASK}]",
    "and dword ptr [r9 + 24], eax",                 // clamp mxcsr to hw mxcsr_mask
    "mov dword ptr [r9 + 28], eax",
    "cmp dword ptr [rbx + {MM_REQ_HAS_XSAVE}], 0",
    "je .Lst_cmd_set_fp_ok",
    // xstate_bv = frame & ~guest | fp_buf & guest
    "mov rax, qword ptr [rbx + {MM_REQ_FP_GUEST_MASK}]",
    "mov rcx, qword ptr [r12 + {OFF_FP_BUF} + 512]",
    "and rcx, rax",
    "not rax",
    "and rax, qword ptr [r9 + 512]",
    "or rax, rcx",
    "mov qword ptr [r9 + 512], rax",
    ".Lst_cmd_set_fp_ok:",
    "mov qword ptr [r12 + {OFF_RPC_RET}], 0",
    "jmp .Lst_cmd_reply_ready",

    // Patched mode: a clean header, then XRSTOR with RFBM = fp_guest_mask leaves the
    // other components (PKRU) as they are.
    ".Lst_cmd_set_fp_hw:",
    "mov eax, dword ptr [rbx + {MM_REQ_MXCSR_MASK}]",
    "and dword ptr [r12 + {OFF_FP_BUF} + 24], eax",  // clamp mxcsr to hw mxcsr_mask
    "cmp dword ptr [rbx + {MM_REQ_HAS_XSAVE}], 0",
    "je 1f",
    "mov rax, qword ptr [rbx + {MM_REQ_FP_GUEST_MASK}]",
    "and qword ptr [r12 + {OFF_FP_BUF} + 512], rax",
    "lea rdi, [r12 + {OFF_FP_BUF} + 520]",
    "xor eax, eax",
    "mov ecx, 7",                                   // xcomp_bv and the reserved words
    "rep stosq",
    "mov eax, dword ptr [rbx + {MM_REQ_FP_GUEST_MASK}]",
    "mov edx, dword ptr [rbx + {MM_REQ_FP_GUEST_MASK} + 4]",
    "xrstor64 [r12 + {OFF_FP_BUF}]",
    "jmp .Lst_cmd_set_fp_ok",
    "1:",
    "fxrstor64 [r12 + {OFF_FP_BUF}]",
    "jmp .Lst_cmd_set_fp_ok",

    ".Lst_cmd_set_fp_err:",
    "mov qword ptr [r12 + {OFF_RPC_RET}], -22",
    "jmp .Lst_cmd_reply_ready",

    // --- CMD_DRAIN_KICK: drain ALL queued KICK_SIG(64) via rt_sigtimedwait loop ---
    ".Lst_cmd_drain_kick:",
    "sub rsp, 32",
    "mov rax, {KICK_SIG_MASK}",                     // 1u64 << 63 = {SIGRTMAX}
    "mov qword ptr [rsp + 0], rax",
    "mov qword ptr [rsp + 8], 0",                   // tv_sec = 0
    "mov qword ptr [rsp + 16], 0",                  // tv_nsec = 0
    ".Lst_cmd_drain_kick_loop:",
    "mov eax, 128",                                 // SYS_RT_SIGTIMEDWAIT
    "mov rdi, rsp",
    "xor esi, esi",
    "lea rdx, [rsp + 8]",
    "mov r10d, 8",
    "syscall",
    "test rax, rax",
    "jg .Lst_cmd_drain_kick_loop",                  // drained one queued RT kick; drain any more
    "cmp rax, -4",                                  // -EINTR
    "je .Lst_cmd_drain_kick_loop",
    "add rsp, 32",
    "mov dword ptr [r12 + {OFF_UT_KICK}], 0",
    "mov qword ptr [r12 + {OFF_RPC_RET}], 0",
    "jmp .Lst_cmd_reply_ready",

    ".Lst_cmd_reply_ready:",
    "mov edi, {STATE_STUB_READY}",
    "call .Lst_publish_and_wake_warden",
    "jmp .Lst_cmd_wait_start",

    // -----------------------------------------------------------------------
    // Helper: .Lst_sync_fs_gs_bases (rbx = stub_base, r12 = shm)
    // Lazily updates hardware fs_base / gs_base ONLY when changed.
    // On non-FSGSBASE hosts, checks `arch_prctl` return before updating cache.
    // -----------------------------------------------------------------------
    ".Lst_sync_fs_gs_bases:",
    "mov rax, qword ptr [r12 + {OFF_REGS_FS_BASE}]",
    "cmp rax, qword ptr [r12 + {OFF_CACHED_FS_BASE}]",
    "je .Lst_sync_gs",
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_sync_fs_prctl",
    "wrfsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "jmp .Lst_sync_gs",
    ".Lst_sync_fs_prctl:",
    "mov rsi, rax",
    "mov edi, 0x1002",                              // ARCH_SET_FS
    "mov eax, 158",                                 // SYS_ARCH_PRCTL
    "syscall",
    "test rax, rax",
    "js .Lst_sync_gs",
    "mov rax, qword ptr [r12 + {OFF_REGS_FS_BASE}]",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",

    ".Lst_sync_gs:",
    "mov rax, qword ptr [r12 + {OFF_REGS_GS_BASE}]",
    "test rax, rax",
    "jnz 1f",
    "cmp dword ptr [rbx + {MM_REQ_UT_ON}], 0",
    "je 1f",
    "mov rax, r12",                                 // virtual gs_base 0 -> this VcpuShm
    "1:",
    "cmp rax, qword ptr [r12 + {OFF_CACHED_GS_BASE}]",
    "je .Lst_sync_done",
    "cmp dword ptr [rbx + {MM_REQ_HAS_FSGSBASE}], 0",
    "je .Lst_sync_gs_prctl",
    "wrgsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    "jmp .Lst_sync_done",
    ".Lst_sync_gs_prctl:",
    "mov rsi, rax",
    "mov edi, 0x1001",                              // ARCH_SET_GS
    "mov eax, 158",                                 // SYS_ARCH_PRCTL
    "syscall",
    "test rax, rax",
    "js .Lst_sync_done",
    "mov rax, qword ptr [r12 + {OFF_REGS_GS_BASE}]",
    "mov qword ptr [r12 + {OFF_CACHED_GS_BASE}], rax",
    ".Lst_sync_done:",
    "ret",

    // -----------------------------------------------------------------------
    // Helper: .Lst_publish_and_wake_warden(edi = new_state, r12 = shm)
    // -----------------------------------------------------------------------
    ".Lst_publish_and_wake_warden:",
    "mov eax, edi",
    "xchg dword ptr [r12 + {OFF_STATE}], eax",
    "cmp dword ptr [r12 + {OFF_WARDEN_SLEEPING}], 0",
    "je .Lst_pub_done",
    "mov eax, 202",                                 // SYS_FUTEX
    "lea rdi, [r12 + {OFF_STATE}]",
    "mov esi, 1",                                   // FUTEX_WAKE (shared)
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    ".Lst_pub_done:",
    "ret",

    // -----------------------------------------------------------------------
    // Patched syscall sites (usertrap). A per-site trampoline set
    // rcx = (nr << 48) | (site + 7) and jumped here. rax, rcx and r11 are dead by the
    // syscall ABI; rflags must survive; the guest stack and red zone are never touched.
    // Signals stay unblocked here: the handler latches KICK_SIG (see `.Lst_sig_kick`).
    // -----------------------------------------------------------------------
    ".balign 16",
    ".globl __rvisor_stub_ut_entry",
    "__rvisor_stub_ut_entry:",
    "rdgsbase r11",
    "lahf",                                         // ah = SF ZF AF PF CF
    "seto al",                                      // al = OF
    "sub r11, qword ptr [rip + __rvisor_stub_code_start + {MM_REQ_UT_SHM_BASE}]",
    "test r11, {UT_SHM_OFF_MASK}",
    "jnz .Lst_ut_fallback",
    "add r11, qword ptr [rip + __rvisor_stub_code_start + {MM_REQ_UT_SHM_BASE}]",
    "mov qword ptr [r11 + {OFF_REGS_RSP}], rsp",
    "lea rsp, [r11 + {UT_STACK_TOP}]",
    "add al, 0x7f",                                 // OF back from al, then the rest from ah
    "sahf",
    "pushfq",
    "pop qword ptr [r11 + {OFF_REGS_EFLAGS}]",
    "cld",
    "mov qword ptr [r11 + {OFF_REGS_R15}], r15",
    "mov qword ptr [r11 + {OFF_REGS_R14}], r14",
    "mov qword ptr [r11 + {OFF_REGS_R13}], r13",
    "mov qword ptr [r11 + {OFF_REGS_R12}], r12",
    "mov qword ptr [r11 + {OFF_REGS_RBP}], rbp",
    "mov qword ptr [r11 + {OFF_REGS_RBX}], rbx",
    "mov qword ptr [r11 + {OFF_REGS_R10}], r10",
    "mov qword ptr [r11 + {OFF_REGS_R9}], r9",
    "mov qword ptr [r11 + {OFF_REGS_R8}], r8",
    "mov qword ptr [r11 + {OFF_REGS_RDX}], rdx",
    "mov qword ptr [r11 + {OFF_REGS_RSI}], rsi",
    "mov qword ptr [r11 + {OFF_REGS_RDI}], rdi",
    "mov rax, rcx",
    "shr rax, 48",
    "mov qword ptr [r11 + {OFF_REGS_RAX}], rax",
    "mov qword ptr [r11 + {OFF_REGS_ORIG_RAX}], rax",
    "shl rcx, 16",
    "shr rcx, 16",
    "mov qword ptr [r11 + {OFF_REGS_RCX}], rcx",
    "mov qword ptr [r11 + {OFF_REGS_RIP}], rcx",
    "mov rax, qword ptr [r11 + {OFF_REGS_EFLAGS}]",
    "mov qword ptr [r11 + {OFF_REGS_R11}], rax",
    "mov qword ptr [r11 + {OFF_REGS_CS}], {USER_CS}",
    "mov qword ptr [r11 + {OFF_REGS_SS}], {USER_DS}",
    "mov qword ptr [r11 + {OFF_REGS_DS}], {USER_DS}",
    "mov qword ptr [r11 + {OFF_REGS_ES}], {USER_DS}",
    "mov qword ptr [r11 + {OFF_REGS_FS}], 0",
    "mov qword ptr [r11 + {OFF_REGS_GS}], 0",
    "rdfsbase rax",
    "mov qword ptr [r11 + {OFF_REGS_FS_BASE}], rax",
    "mov qword ptr [r11 + {OFF_CACHED_FS_BASE}], rax",
    "mov qword ptr [r11 + {OFF_REGS_GS_BASE}], 0",
    "mov qword ptr [r11 + {OFF_CACHED_GS_BASE}], r11",
    "mov dword ptr [r11 + {OFF_SIG_EXIT_KIND}], {EXIT_SYSCALL_PATCHED}",
    "mov r12, r11",
    "lea rbx, [rip + __rvisor_stub_code_start]",
    "xor r13d, r13d",                               // no signal frame: FP lives in registers
    "mov edi, {STATE_STUB_EXIT}",
    "call .Lst_publish_and_wake_warden",
    ".Lst_ut_wait:",
    "call .Lst_stub_cmd_loop",
    // From the return of the command loop to `__rvisor_stub_ut_tail_end` shm holds the
    // warden's resume registers: a KICK_SIG anywhere here is reported at once with them.
    ".globl __rvisor_stub_ut_tail",
    "__rvisor_stub_ut_tail:",
    "cmp dword ptr [r12 + {OFF_UT_KICK}], 0",
    "jne .Lst_ut_kicked",
    "cmp qword ptr [r12 + {OFF_REGS_GS_BASE}], 0",
    "jne __rvisor_stub_ut_slow_resume",
    "test dword ptr [r12 + {OFF_REGS_EFLAGS}], {EFLAGS_TF}",
    "jnz __rvisor_stub_ut_slow_resume",
    "mov rax, qword ptr [r12 + {OFF_REGS_FS_BASE}]",
    "cmp rax, qword ptr [r12 + {OFF_CACHED_FS_BASE}]",
    "je 1f",
    "wrfsbase rax",
    "mov qword ptr [r12 + {OFF_CACHED_FS_BASE}], rax",
    "1:",
    "mov rax, qword ptr [r12 + {OFF_REGS_RIP}]",
    "mov qword ptr [r12 + {OFF_UT_RET}], rax",
    "push qword ptr [r12 + {OFF_REGS_EFLAGS}]",
    "mov dword ptr [r12 + {OFF_STATE}], {STATE_STUB_RUNNING}",
    "mov r15, qword ptr [r12 + {OFF_REGS_R15}]",
    "mov r14, qword ptr [r12 + {OFF_REGS_R14}]",
    "mov r13, qword ptr [r12 + {OFF_REGS_R13}]",
    "mov rbp, qword ptr [r12 + {OFF_REGS_RBP}]",
    "mov rbx, qword ptr [r12 + {OFF_REGS_RBX}]",
    "mov r10, qword ptr [r12 + {OFF_REGS_R10}]",
    "mov r9, qword ptr [r12 + {OFF_REGS_R9}]",
    "mov r8, qword ptr [r12 + {OFF_REGS_R8}]",
    "mov rax, qword ptr [r12 + {OFF_REGS_RAX}]",
    "mov rcx, qword ptr [r12 + {OFF_REGS_RCX}]",
    "mov rdx, qword ptr [r12 + {OFF_REGS_RDX}]",
    "mov rsi, qword ptr [r12 + {OFF_REGS_RSI}]",
    "mov rdi, qword ptr [r12 + {OFF_REGS_RDI}]",
    "mov r11, r12",
    "mov r12, qword ptr [r11 + {OFF_REGS_R12}]",
    "popfq",
    "mov rsp, qword ptr [r11 + {OFF_REGS_RSP}]",
    "mov r11, qword ptr [r11 + {OFF_REGS_R11}]",
    "jmp qword ptr gs:[{OFF_UT_RET}]",
    // Resume through the signal handler and rt_sigreturn when the fast path cannot
    // restore exactly: a non-virtual gs_base, or TF (popfq would trap inside the stub).
    ".globl __rvisor_stub_ut_slow_resume",
    "__rvisor_stub_ut_slow_resume:",
    "ud2",
    ".globl __rvisor_stub_ut_tail_end",
    "__rvisor_stub_ut_tail_end:",

    ".Lst_ut_kicked:",
    "mov dword ptr [r12 + {OFF_UT_KICK}], 0",
    "mov qword ptr [r12 + {OFF_REGS_ORIG_RAX}], -1",
    "mov dword ptr [r12 + {OFF_SIG_EXIT_KIND}], {EXIT_KICKED}",
    "mov edi, {STATE_STUB_EXIT}",
    "call .Lst_publish_and_wake_warden",
    "jmp .Lst_ut_wait",

    // %gs is not a VcpuShm page (the guest set its own): restore rflags and raise #UD;
    // the warden turns it into the syscall encoded in rcx.
    ".Lst_ut_fallback:",
    "add al, 0x7f",
    "sahf",
    ".globl __rvisor_stub_ut_fallback",
    "__rvisor_stub_ut_fallback:",
    "ud2",

    // Explicit trailing `ud2` so no `syscall` inside Section 3 can ever yield
    // `seccomp_data.instruction_pointer == __rvisor_stub_code_end`.
    "ud2",

    ".globl __rvisor_stub_code_end",
    "__rvisor_stub_code_end:",
    ".popsection",

    // -----------------------------------------------------------------------
    // Dedicated raw-cloned process-lifetime spawner loop (`rseq == NULL`,
    // `robust_list == NULL`, `fs_base == 0`, all maskable signals blocked).
    // Entered with r15 = &SpawnRequest.
    // -----------------------------------------------------------------------
    ".pushsection .text,\"ax\",@progbits",
    ".p2align 4",
    ".globl __rvisor_systrap_spawner_loop",
    ".hidden __rvisor_systrap_spawner_loop",
    "__rvisor_systrap_spawner_loop:",
    ".Lsystrap_spawner_wait:",
    "mov eax, dword ptr [r15 + {REQ_STATE}]",
    "cmp eax, 1",
    "je .Lsystrap_spawner_clone",
    "mov eax, 202",                                 // SYS_FUTEX
    "mov rdi, r15",
    "mov esi, 128",                                 // FUTEX_WAIT_PRIVATE
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "jmp .Lsystrap_spawner_wait",

    ".Lsystrap_spawner_clone:",
    "mov eax, 56",                                  // SYS_CLONE
    "mov edi, 17",                                  // SIGCHLD
    "xor esi, esi",
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jz .Lsystrap_spawner_child",

    // Parent (spawner thread): store pid/-errno, release state=0, wake caller.
    "mov qword ptr [r15 + {REQ_RESULT}], rax",
    "xor eax, eax",
    "xchg dword ptr [r15 + {REQ_STATE}], eax",
    "mov eax, 202",                                 // SYS_FUTEX
    "mov rdi, r15",
    "mov esi, 129",                                 // FUTEX_WAKE_PRIVATE
    "mov edx, 1",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "syscall",
    "jmp .Lsystrap_spawner_wait",

    // Child process: pure-asm bootstrap (zero Rust code, zero glibc/rseq/TLS).
    ".Lsystrap_spawner_child:",
    // 1. Unless transferable lifeline mode is enabled (`skip_pdeathsig != 0`),
    //    set PR_SET_PDEATHSIG(SIGKILL) + verify ppid == warden_pid.
    "cmp dword ptr [r15 + {REQ_SKIP_PDEATHSIG}], 0",
    "jne .Lst_child_skip_pdeathsig",
    "mov eax, 157",                                 // SYS_PRCTL
    "mov edi, 1",                                   // PR_SET_PDEATHSIG
    "mov esi, 9",                                   // SIGKILL
    "xor edx, edx",
    "xor r10d, r10d",
    "xor r8d, r8d",
    "syscall",
    "test rax, rax",
    "jnz .Lst_child_die_101",

    "mov eax, 110",                                 // SYS_GETPPID
    "syscall",
    "movsxd rdx, dword ptr [r15 + {REQ_WARDEN_PID}]",
    "cmp rax, rdx",
    "jne .Lst_child_die_102",
    ".Lst_child_skip_pdeathsig:",

    // 2. Probe a free 256 KiB slot inside X86_64_LAYOUT.stub_reserved (256 MiB stride).
    "xor r13d, r13d",
    "mov r12, qword ptr [r15 + {REQ_PROBE_START_SLOT}]",
    ".Lst_child_probe_loop:",
    "cmp r13, {STUB_BASE_PROBES}",
    "jae .Lst_child_die_103",
    "mov rax, r12",
    "add rax, r13",
    "and rax, {STUB_BASE_SLOT_MASK}",
    "shl rax, {STUB_BASE_STEP_SHIFT}",
    "mov rbp, {STUB_RESERVED_START}",
    "add rbp, rax",

    "mov eax, 9",                                   // SYS_MMAP
    "mov rdi, rbp",
    "mov rsi, {STUB_REGION_SIZE}",
    "xor edx, edx",                                 // PROT_NONE reservation
    "mov r10d, {MAP_RESERVE_FLAGS}",                // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "cmp rax, rbp",
    "je .Lst_child_probe_ok",
    "inc r13",
    "jmp .Lst_child_probe_loop",

    ".Lst_child_probe_ok:",
    "mov rbx, rbp",                                 // rbx = stub_base

    // 3. Map sealed PIC code RX at stub_base + STUB_CODE_OFFSET (`MAP_SHARED | MAP_FIXED`).
    //    Because `code_fd` carries `F_SEAL_WRITE`, Linux clears `VM_MAYWRITE` and rejects
    //    any guest `mprotect(..., PROT_WRITE)` with `EACCES`.
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {STUB_CODE_OFFSET}]",
    "mov rsi, {STUB_CODE_SIZE}",
    "mov edx, {PROT_RX}",
    "mov r10d, {MAP_SHARED_FIXED}",
    "movsxd r8, dword ptr [r15 + {REQ_CODE_FD}]",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {STUB_CODE_OFFSET}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_104",

    // 4. Map `MmReqPage` READ-ONLY at stub_base + MM_REQ_OFFSET (`O_RDONLY` fd -> no VM_MAYWRITE).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {MM_REQ_OFFSET}]",
    "mov rsi, {MM_REQ_SIZE}",
    "mov edx, {PROT_R}",
    "mov r10d, {MAP_SHARED_FIXED}",
    "movsxd r8, dword ptr [r15 + {REQ_MM_REQ_FD}]",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {MM_REQ_OFFSET}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_108",

    // 5. Map the consolidated RW ProcShm + VcpuShm region at stub_base + PROC_SHM_OFFSET.
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {PROC_SHM_OFFSET}]",
    "mov rsi, {RW_SHM_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_SHARED_FIXED}",
    "movsxd r8, dword ptr [r15 + {REQ_RW_SHM_FD}]",
    "xor r9d, r9d",
    "syscall",
    "lea r12, [rbx + {PROC_SHM_OFFSET}]",
    "cmp rax, r12",
    "jne .Lst_child_die_105",

    // 6. Map 32 KiB MM/bootstrap stack RW at stub_base + STUB_MM_STACK_OFFSET (4 KiB guards above & below).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {MM_STACK_OFF}]",
    "mov rsi, {MM_STACK_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_ANON_FIXED}",
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {MM_STACK_OFF}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_107",

    // 7. Map the per-thread altstack array (anonymous, `MAP_NORESERVE`, 64 KiB gap below).
    "mov eax, 9",                                   // SYS_MMAP
    "lea rdi, [rbx + {ALTSTACK_OFFSET}]",
    "mov rsi, {ALTSTACK_ARRAY_SIZE}",
    "mov edx, {PROT_RW}",
    "mov r10d, {MAP_ANON_FIXED_NORESERVE}",
    "mov r8, -1",
    "xor r9d, r9d",
    "syscall",
    "lea rcx, [rbx + {ALTSTACK_OFFSET}]",
    "cmp rax, rcx",
    "jne .Lst_child_die_110",

    // 7b. Protect slot 0's guard page (`PROT_NONE`) before slot 0 is cloned at
    //     `__rvisor_stub_mm_start`, eliminating slot 0's `CMD_MPROTECT` RPC.
    "mov eax, 10",                                  // SYS_MPROTECT
    "lea rdi, [rbx + {ALTSTACK_OFFSET}]",
    "mov rsi, {ALTSTACK_GUARD}",
    "xor edx, edx",                                 // PROT_NONE
    "syscall",
    "test rax, rax",
    "jnz .Lst_child_die_111",

    // 8. Record chosen `stub_base` and patch `stub_hi` / `stub_lo` + `fprog.filter` in the
    //    MM-thread and standalone slot-0 vCPU filter templates (relative offsets pre-populated
    //    by the warden).
    "mov qword ptr [r12 + {OFF_PROC_STUB_BASE}], rbx",
    "mov rax, rbx",
    "shr rax, 32",
    "mov dword ptr [r12 + {OFF_MM_BPF_F1_K}], eax",
    "add dword ptr [r12 + {OFF_MM_BPF_F3_K}], ebx",
    "add dword ptr [r12 + {OFF_MM_BPF_F4_K}], ebx",
    "add dword ptr [r12 + {OFF_MM_BPF_F5_K}], ebx",
    "add dword ptr [r12 + {OFF_MM_BPF_F6_K}], ebx",
    "lea rcx, [r12 + {OFF_MM_BPF_FILTERS}]",
    "mov qword ptr [r12 + {OFF_MM_BPF_FPROG_FILTER}], rcx",
    "mov dword ptr [r12 + {OFF_SLOT0_BPF_F1_K}], eax",
    "add dword ptr [r12 + {OFF_SLOT0_BPF_F3_K}], ebx",
    "add dword ptr [r12 + {OFF_SLOT0_BPF_F4_K}], ebx",
    "lea rcx, [r12 + {OFF_SLOT0_BPF_FILTERS}]",
    "mov qword ptr [r12 + {OFF_SLOT0_BPF_FPROG_FILTER}], rcx",

    // 9. Place child_sock -> STUB_SOCK_FD (3) and reply_fd -> STUB_REPLY_FD (4)
    //    collision-safely (skipping no-op dup2), then close ALL other inherited fds
    //    including 0..=2 (M4), falling back to a bounded close loop if close_range fails.
    "movsxd r14, dword ptr [r15 + {REQ_CHILD_SOCK_FD}]",
    "movsxd r13, dword ptr [r15 + {REQ_REPLY_FD}]",
    "cmp r13d, {STUB_SOCK_FD}",
    "jne .Lst_child_place_sock",
    // reply_fd == 3: move it out before placing child_sock at 3.
    // If child_sock == 4 (swapped), move reply_fd to 5 (neither 3 nor 4); else straight to 4.
    "mov esi, {STUB_REPLY_FD}",
    "cmp r14d, {STUB_REPLY_FD}",
    "jne 1f",
    "mov esi, {STUB_SOCK_FD_NEXT}",
    "1:",
    "mov eax, 33",                                  // SYS_DUP2(reply_fd, esi)
    "mov rdi, r13",
    "mov r13d, esi",
    "syscall",
    "test rax, rax",
    "js .Lst_child_die_109",

    ".Lst_child_place_sock:",
    "cmp r14d, {STUB_SOCK_FD}",
    "je .Lst_child_place_reply",
    "mov eax, 33",                                  // SYS_DUP2(child_sock, STUB_SOCK_FD)
    "mov rdi, r14",
    "mov esi, {STUB_SOCK_FD}",
    "syscall",
    "test rax, rax",
    "js .Lst_child_die_109",

    ".Lst_child_place_reply:",
    "cmp r13d, {STUB_REPLY_FD}",
    "je .Lst_child_close_low",
    "mov eax, 33",                                  // SYS_DUP2(r13, STUB_REPLY_FD)
    "mov rdi, r13",
    "mov esi, {STUB_REPLY_FD}",
    "syscall",
    "test rax, rax",
    "js .Lst_child_die_109",

    ".Lst_child_close_low:",
    "mov eax, 436",                                 // SYS_CLOSE_RANGE(0, 2, 0)
    "xor edi, edi",
    "mov esi, 2",
    "xor edx, edx",
    "syscall",
    "test rax, rax",
    "jz .Lst_child_close_high",
    "mov eax, 3",                                   // fallback: close(0)
    "xor edi, edi",
    "syscall",
    "mov eax, 3",                                   // close(1)
    "mov edi, 1",
    "syscall",
    "mov eax, 3",                                   // close(2)
    "mov edi, 2",
    "syscall",

    ".Lst_child_close_high:",
    "mov eax, 436",                                 // SYS_CLOSE_RANGE(5, ~0, 0)
    "mov edi, {STUB_SOCK_FD_NEXT}",
    "mov esi, 0xffffffff",
    "xor edx, edx",
    "syscall",
    "test rax, rax",
    "jz .Lst_child_fds_done",

    // Fallback when close_range is unavailable (ENOSYS/EPERM): close 5..max_fd_fallback
    // plus any explicitly passed fd >= max_fd_fallback.
    "mov r13d, {STUB_SOCK_FD_NEXT}",
    "mov r14d, dword ptr [r15 + {REQ_MAX_FD_FALLBACK}]",
    ".Lst_child_close_loop:",
    "cmp r13d, r14d",
    "jae .Lst_child_close_explicit",
    "mov eax, 3",                                   // SYS_CLOSE
    "mov edi, r13d",
    "syscall",
    "inc r13d",
    "jmp .Lst_child_close_loop",

    ".Lst_child_close_explicit:",
    "mov edi, dword ptr [r15 + {REQ_CODE_FD}]",
    "cmp edi, r14d",
    "jb 2f",
    "mov eax, 3",
    "syscall",
    "2:",
    "mov edi, dword ptr [r15 + {REQ_MM_REQ_FD}]",
    "cmp edi, r14d",
    "jb 3f",
    "mov eax, 3",
    "syscall",
    "3:",
    "mov edi, dword ptr [r15 + {REQ_RW_SHM_FD}]",
    "cmp edi, r14d",
    "jb 4f",
    "mov eax, 3",
    "syscall",
    "4:",
    "mov edi, dword ptr [r15 + {REQ_PARENT_SOCK_FD}]",
    "cmp edi, r14d",
    "jb 5f",
    "mov eax, 3",
    "syscall",
    "5:",
    "mov edi, dword ptr [r15 + {REQ_REPLY_FD}]",
    "cmp edi, r14d",
    "jb 7f",
    "mov eax, 3",
    "syscall",
    "7:",
    "mov edi, dword ptr [r15 + {REQ_CHILD_SOCK_FD}]",
    "cmp edi, r14d",
    "jb .Lst_child_fds_done",
    "mov eax, 3",
    "syscall",

    ".Lst_child_fds_done:",
    // 11. Pivot stack into stub_reserved and jump to PIC __rvisor_stub_entry(rdi = stub_base).
    "mov rax, qword ptr [r15 + {REQ_ENTRY_OFF}]",
    "add rax, rbx",
    "lea rsp, [rbx + {MM_STACK_TOP}]",
    "xor ebp, ebp",
    "mov rdi, rbx",
    "jmp rax",

    ".Lst_child_die_101: mov edi, 101; jmp .Lst_child_die",
    ".Lst_child_die_102: mov edi, 102; jmp .Lst_child_die",
    ".Lst_child_die_103: mov edi, 103; jmp .Lst_child_die",
    ".Lst_child_die_104: mov edi, 104; jmp .Lst_child_die",
    ".Lst_child_die_105: mov edi, 105; jmp .Lst_child_die",
    ".Lst_child_die_106: mov edi, 106; jmp .Lst_child_die",
    ".Lst_child_die_107: mov edi, 107; jmp .Lst_child_die",
    ".Lst_child_die_108: mov edi, 108; jmp .Lst_child_die",
    ".Lst_child_die_109: mov edi, 109; jmp .Lst_child_die",
    ".Lst_child_die_110: mov edi, 110; jmp .Lst_child_die",
    ".Lst_child_die_111: mov edi, 111; jmp .Lst_child_die",
    ".Lst_child_die:",
    "mov eax, 231",                                 // SYS_EXIT_GROUP
    "syscall",
    "ud2",
    ".popsection",

    MM_REQ_OFFSET = const MM_REQ_OFFSET,
    MM_REQ_SIZE = const MM_REQ_SIZE,
    PROC_SHM_OFFSET = const PROC_SHM_OFFSET,
    VCPU_SHM_OFFSET = const VCPU_SHM_OFFSET,
    RW_SHM_SIZE = const RW_SHM_SIZE,
    ALTSTACK_OFFSET = const ALTSTACK_OFFSET,
    ALTSTACK_SHIFT = const ALTSTACK_SHIFT,
    ALTSTACK_GUARD = const ALTSTACK_GUARD,
    ALTSTACK_SLOT0_SP = const (ALTSTACK_OFFSET + ALTSTACK_GUARD),
    ALTSTACK_SLOT0_TOP = const (ALTSTACK_OFFSET + ALTSTACK_STRIDE),
    ALTSTACK_SLOT_SIZE = const (ALTSTACK_STRIDE - ALTSTACK_GUARD),
    ALTSTACK_ARRAY_SIZE = const ALTSTACK_ARRAY_SIZE,
    MAX_VCPU_THREADS = const MAX_VCPU_THREADS,
    STUB_RESERVED_START = const STUB_RESERVED_START,
    STUB_BASE_PROBES = const STUB_BASE_PROBES,
    STUB_BASE_SLOT_MASK = const STUB_BASE_SLOT_MASK,
    STUB_BASE_STEP_SHIFT = const STUB_BASE_STEP_SHIFT,
    STUB_REGION_SIZE = const STUB_REGION_SIZE,
    STUB_CODE_OFFSET = const STUB_CODE_OFFSET,
    STUB_CODE_SIZE = const STUB_CODE_SIZE,
    TASK_SIZE_MAX = const LINUX_TASK_SIZE_MAX,
    MM_STACK_OFF = const STUB_MM_STACK_OFFSET,
    MM_STACK_SIZE = const STUB_MM_STACK_SIZE,
    MM_STACK_TOP = const STUB_MM_STACK_TOP,
    VCPU_CLONE_FLAGS = const VCPU_CLONE_FLAGS,
    STUB_SOCK_FD = const STUB_SOCK_FD,
    STUB_SOCK_FD_NEXT = const (STUB_REPLY_FD + 1),
    STUB_REPLY_FD = const STUB_REPLY_FD,
    AUDIT_ARCH_X86_64 = const AUDIT_ARCH_X86_64,
    SYS_SECCOMP = const SYS_SECCOMP,
    X86_TRAP_PF = const X86_TRAP_PF,
    KICK_SIG = const KICK_SIG,
    KICK_SIG_MASK = const KICK_SIG_MASK,
    BOOT_SIG = const BOOT_SIG,
    GUEST_BLOCKED_SIGMASK = const GUEST_BLOCKED_SIGMASK,
    RESET_SIG_SKIP_MASK = const RESET_SIG_SKIP_MASK,
    MAP_RESERVE_FLAGS = const MAP_RESERVE_FLAGS,
    MAP_SHARED_FIXED = const MAP_SHARED_FIXED,
    MAP_ANON_FIXED = const MAP_ANON_FIXED,
    MAP_ANON_FIXED_NORESERVE = const MAP_ANON_FIXED_NORESERVE,
    PROT_R = const PROT_R,
    PROT_RX = const PROT_RX,
    PROT_RW = const PROT_RW,

    STATE_STUB_READY = const STATE_STUB_READY,
    STATE_WARDEN_CMD = const STATE_WARDEN_CMD,
    STATE_STUB_RUNNING = const STATE_STUB_RUNNING,
    STATE_STUB_EXIT = const STATE_STUB_EXIT,
    STATE_STUB_DEAD = const STATE_STUB_DEAD,

    CMD_RESUME = const CMD_RESUME,
    CMD_MMAP = const CMD_MMAP,
    CMD_MPROTECT = const CMD_MPROTECT,
    CMD_MUNMAP = const CMD_MUNMAP,
    CMD_CLONE_VCPU = const CMD_CLONE_VCPU,
    CMD_MMAP_INSTALL = const CMD_MMAP_INSTALL,
    CMD_MMAP_FD = const CMD_MMAP_FD,
    CMD_CLOSE = const CMD_CLOSE,
    CMD_GET_FP = const CMD_GET_FP,
    CMD_SET_FP = const CMD_SET_FP,
    CMD_DRAIN_KICK = const CMD_DRAIN_KICK,

    EXIT_SYSCALL = const EXIT_SYSCALL,
    EXIT_FAULT = const EXIT_FAULT,
    EXIT_SIGNAL = const EXIT_SIGNAL,
    EXIT_KICKED = const EXIT_KICKED,

    UC_R8 = const UC_R8,
    UC_R9 = const UC_R9,
    UC_R10 = const UC_R10,
    UC_R11 = const UC_R11,
    UC_R12 = const UC_R12,
    UC_R13 = const UC_R13,
    UC_R14 = const UC_R14,
    UC_R15 = const UC_R15,
    UC_RDI = const UC_RDI,
    UC_RSI = const UC_RSI,
    UC_RBP = const UC_RBP,
    UC_RBX = const UC_RBX,
    UC_RDX = const UC_RDX,
    UC_RAX = const UC_RAX,
    UC_RCX = const UC_RCX,
    UC_RSP = const UC_RSP,
    UC_RIP = const UC_RIP,
    UC_EFL = const UC_EFL,
    UC_CSGSFS = const UC_CSGSFS,
    UC_ERR = const UC_ERR,
    UC_TRAPNO = const UC_TRAPNO,
    UC_FPREGS = const UC_FPREGS,
    UC_SIGMASK = const UC_SIGMASK,

    OFF_MM_SEQ = const offset_of!(MmReqPage, mm_seq),
    OFF_MM_CMD = const offset_of!(MmReqPage, mm_cmd),
    OFF_MM_SPIN_TSC = const offset_of!(MmReqPage, spin_tsc),
    OFF_MM_LIFELINE_SEC = const offset_of!(MmReqPage, lifeline_tv_sec),
    OFF_MM_LIFELINE_NSEC = const offset_of!(MmReqPage, lifeline_tv_nsec),
    MSG_PEEK_DONTWAIT = const MSG_PEEK_DONTWAIT,
    OFF_MM_ARG0 = const offset_of!(MmReqPage, mm_arg0),
    OFF_MM_ARG1 = const offset_of!(MmReqPage, mm_arg1),
    OFF_MM_ARG2 = const offset_of!(MmReqPage, mm_arg2),
    OFF_MM_ARG3 = const offset_of!(MmReqPage, mm_arg3),
    OFF_MM_ARG4 = const offset_of!(MmReqPage, mm_arg4),
    OFF_MM_ARG5 = const offset_of!(MmReqPage, mm_arg5),
    OFF_BOOT_SIGMASK = const offset_of!(MmReqPage, boot_sigmask),
    OFF_CLONE_SS = const offset_of!(MmReqPage, clone_ss),
    MM_REQ_HAS_FSGSBASE = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, has_fsgsbase)),
    MM_REQ_SPIN_TSC = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, spin_tsc)),
    MM_REQ_VCPU_FPROG = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, vcpu_bpf_fprog)),

    OFF_PROC_STATE = const offset_of!(ProcShm, proc_state),
    OFF_PROC_STUB_BASE = const offset_of!(ProcShm, stub_base),
    OFF_PROC_STUB_ERR = const offset_of!(ProcShm, stub_err),
    OFF_MM_ACK_SEQ = const offset_of!(ProcShm, mm_ack_seq),
    OFF_MM_SLEEPING = const offset_of!(ProcShm, mm_sleeping),
    OFF_MM_WARDEN_SLEEPING = const offset_of!(ProcShm, mm_warden_sleeping),
    OFF_MM_RET = const offset_of!(ProcShm, mm_ret),
    OFF_MM_ERR = const offset_of!(ProcShm, mm_err),
    OFF_MM_SPIN_HINT = const offset_of!(ProcShm, mm_spin_hint),
    OFF_MM_BPF_FPROG = const offset_of!(ProcShm, mm_bpf_fprog),
    OFF_MM_BPF_FPROG_FILTER = const (offset_of!(ProcShm, mm_bpf_fprog) + offset_of!(SockFprog, filter)),
    OFF_MM_BPF_FILTERS = const offset_of!(ProcShm, mm_bpf_filters),
    OFF_MM_BPF_F1_K = const (offset_of!(ProcShm, mm_bpf_filters) + core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F3_K = const (offset_of!(ProcShm, mm_bpf_filters) + 3 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F4_K = const (offset_of!(ProcShm, mm_bpf_filters) + 4 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F5_K = const (offset_of!(ProcShm, mm_bpf_filters) + 5 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F6_K = const (offset_of!(ProcShm, mm_bpf_filters) + 6 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    PROC_SHM_SLOT0_BPF_FPROG = const (PROC_SHM_OFFSET as usize + offset_of!(ProcShm, slot0_vcpu_bpf_fprog)),
    OFF_SLOT0_BPF_FPROG_FILTER = const (offset_of!(ProcShm, slot0_vcpu_bpf_fprog) + offset_of!(SockFprog, filter)),
    OFF_SLOT0_BPF_FILTERS = const offset_of!(ProcShm, slot0_vcpu_bpf_filters),
    OFF_SLOT0_BPF_F1_K = const (offset_of!(ProcShm, slot0_vcpu_bpf_filters) + core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_SLOT0_BPF_F3_K = const (offset_of!(ProcShm, slot0_vcpu_bpf_filters) + 3 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_SLOT0_BPF_F4_K = const (offset_of!(ProcShm, slot0_vcpu_bpf_filters) + 4 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),

    OFF_STATE = const offset_of!(VcpuShm, state),
    OFF_STUB_SLEEPING = const offset_of!(VcpuShm, stub_sleeping),
    OFF_WARDEN_SLEEPING = const offset_of!(VcpuShm, warden_sleeping),
    OFF_CMD = const offset_of!(VcpuShm, cmd),
    OFF_SPIN_HINT = const offset_of!(VcpuShm, spin_hint),
    OFF_CACHED_FS_BASE = const offset_of!(VcpuShm, cached_fs_base),
    OFF_CACHED_GS_BASE = const offset_of!(VcpuShm, cached_gs_base),
    OFF_RPC_RET = const offset_of!(VcpuShm, rpc_ret),
    OFF_STUB_ERR = const offset_of!(VcpuShm, stub_err),
    OFF_SIG_EXIT_KIND = const offset_of!(VcpuShm, sig_exit_kind),
    OFF_SIG_SIGNO = const offset_of!(VcpuShm, sig_signo),
    OFF_SIG_CODE = const offset_of!(VcpuShm, sig_code),
    OFF_SIG_ADDR = const offset_of!(VcpuShm, sig_addr),
    OFF_SIG_ERR = const offset_of!(VcpuShm, sig_err),
    OFF_SIG_TRAPNO = const offset_of!(VcpuShm, sig_trapno),
    OFF_FP_BUF = const offset_of!(VcpuShm, fp_buf),
    OFF_UT_RET = const offset_of!(VcpuShm, ut_ret),
    OFF_UT_KICK = const offset_of!(VcpuShm, ut_kick),
    UT_STACK_TOP = const UT_STACK_TOP,
    UT_SHM_OFF_MASK = const UT_SHM_OFF_MASK,
    UT_TRAMP_OFFSET = const UT_TRAMP_OFFSET,
    UT_TRAMP_SIZE = const UT_TRAMP_SIZE,
    EFLAGS_TF = const eflags::TF,
    USER_CS = const USER_CS,
    USER_DS = const USER_DS,
    EXIT_SYSCALL_PATCHED = const EXIT_SYSCALL_PATCHED,
    MM_REQ_UT_ON = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, ut_on)),
    MM_REQ_UT_SHM_BASE = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, ut_shm_base)),
    MM_REQ_HAS_XSAVE = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, has_xsave)),
    MM_REQ_MXCSR_MASK = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, mxcsr_mask)),
    MM_REQ_FP_SIZE = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, fp_size)),
    MM_REQ_FP_USER_MASK = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, fp_user_mask)),
    MM_REQ_FP_GUEST_MASK = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, fp_guest_mask)),
    MM_REQ_FP_RANGES = const (MM_REQ_OFFSET as usize + offset_of!(MmReqPage, fp_ranges)),
    FP_RANGES = const FP_RANGES,

    OFF_REGS_R15 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r15)),
    OFF_REGS_R14 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r14)),
    OFF_REGS_R13 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r13)),
    OFF_REGS_R12 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r12)),
    OFF_REGS_RBP = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rbp)),
    OFF_REGS_RBX = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rbx)),
    OFF_REGS_R11 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r11)),
    OFF_REGS_R10 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r10)),
    OFF_REGS_R9 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r9)),
    OFF_REGS_R8 = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, r8)),
    OFF_REGS_RAX = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rax)),
    OFF_REGS_RCX = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rcx)),
    OFF_REGS_RDX = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rdx)),
    OFF_REGS_RSI = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rsi)),
    OFF_REGS_RDI = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rdi)),
    OFF_REGS_ORIG_RAX = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, orig_rax)),
    OFF_REGS_RIP = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rip)),
    OFF_REGS_CS = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, cs)),
    OFF_REGS_EFLAGS = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, eflags)),
    OFF_REGS_RSP = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, rsp)),
    OFF_REGS_SS = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, ss)),
    OFF_REGS_FS_BASE = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, fs_base)),
    OFF_REGS_GS_BASE = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, gs_base)),
    OFF_REGS_DS = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, ds)),
    OFF_REGS_ES = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, es)),
    OFF_REGS_FS = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, fs)),
    OFF_REGS_GS = const (offset_of!(VcpuShm, regs) + offset_of!(UserRegs, gs)),

    REQ_STATE = const offset_of!(SpawnRequest, state),
    REQ_WARDEN_PID = const offset_of!(SpawnRequest, warden_pid),
    REQ_CODE_FD = const offset_of!(SpawnRequest, code_fd),
    REQ_MM_REQ_FD = const offset_of!(SpawnRequest, mm_req_fd),
    REQ_RW_SHM_FD = const offset_of!(SpawnRequest, rw_shm_fd),
    REQ_PARENT_SOCK_FD = const offset_of!(SpawnRequest, parent_sock_fd),
    REQ_CHILD_SOCK_FD = const offset_of!(SpawnRequest, child_sock_fd),
    REQ_REPLY_FD = const offset_of!(SpawnRequest, reply_fd),
    REQ_MAX_FD_FALLBACK = const offset_of!(SpawnRequest, max_fd_fallback),
    REQ_SKIP_PDEATHSIG = const offset_of!(SpawnRequest, skip_pdeathsig),
    REQ_PROBE_START_SLOT = const offset_of!(SpawnRequest, probe_start_slot),
    REQ_ENTRY_OFF = const offset_of!(SpawnRequest, entry_off),
    REQ_RESULT = const offset_of!(SpawnRequest, result),
);

// ---------------------------------------------------------------------------
// Host calibration, auxv detection, and sealed read-only stub code memfd
// ---------------------------------------------------------------------------

#[inline]
fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        e if e == Errno::ENOMEM.raw() => PlatformError::OutOfMemory,
        e if e == Errno::EINVAL.raw() => PlatformError::InvalidArgument,
        other => PlatformError::Backend(other),
    }
}

/// Reinterpret a raw `*const AtomicU32` field pointer (obtained via `&raw const (*base).field`)
/// as `&AtomicU32` without ever constructing an intermediate `&Parent` reference.
///
/// # Safety
/// `p` must point to a valid, properly aligned `AtomicU32` that remains mapped for `'a`.
#[inline]
unsafe fn raw_atomic<'a>(p: *const AtomicU32) -> &'a AtomicU32 {
    // SAFETY: Caller guarantees validity, alignment, and lifetime `'a`.
    unsafe { &*p }
}

/// Safely decode a stub RPC return value without ever panicking on hostile values
/// (e.g. `i64::MIN` written by an untrusted guest into `shm.rpc_ret` or `shm.mm_ret`).
#[inline]
fn decode_rpc_i64(ret: i64) -> Result<u64, PlatformError> {
    if (-4095..0).contains(&ret) {
        Err(errno_to_platform_error((-ret) as i32))
    } else if ret < 0 {
        Err(PlatformError::Backend(Errno::EIO.raw()))
    } else {
        Ok(ret as u64)
    }
}

/// Safely decode `shm.stub_err` without panicking on hostile values (e.g. `i64::MIN`).
#[inline]
fn decode_stub_dead_error(code: i64) -> PlatformError {
    let errno = if (-4095..0).contains(&code) {
        (-code) as i32
    } else {
        Errno::EIO.raw()
    };
    errno_to_platform_error(errno)
}

#[inline]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is an unprivileged x86-64 instruction with no memory operands.
    unsafe {
        asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags)
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn monotonic_nanos() -> u64 {
    let Ok(ts) = sys::clock_gettime(CLOCK_MONOTONIC) else {
        return 0;
    };
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// Calibrated fixed-point TSC ticks per nanosecond (scaled by 2^16).
static TSC_TICKS_PER_NS_Q16: OnceLock<u64> = OnceLock::new();

fn tsc_ticks_per_ns_q16() -> u64 {
    *TSC_TICKS_PER_NS_Q16.get_or_init(|| {
        let t0 = monotonic_nanos();
        let c0 = rdtsc();
        // Short 200 µs spin to calibrate constant_tsc accurately without slowing startup.
        let target = t0.saturating_add(200_000);
        while monotonic_nanos() < target {
            core::hint::spin_loop();
        }
        let t1 = monotonic_nanos();
        let c1 = rdtsc();
        let dt = t1.saturating_sub(t0).max(1);
        let dc = c1.saturating_sub(c0).max(1);
        // Scale by 65536; clamp to a reasonable range (0.5 GHz..10 GHz).
        let q16 = ((dc as u128) << 16) / (dt as u128);
        (q16 as u64).clamp(32_768, 655_360)
    })
}

fn ns_to_tsc(ns: u64) -> u64 {
    if ns == 0 {
        return 0;
    }
    let q16 = tsc_ticks_per_ns_q16() as u128;
    let ticks = ((ns as u128) * q16) >> 16;
    // Clamp below 2^62 so signed wraparound arithmetic (`now - deadline < 0`) is always exact.
    u64::try_from(ticks)
        .unwrap_or(1u64 << 62)
        .clamp(1, 1u64 << 62)
}

/// Detect kernel-enabled `CR4.FSGSBASE` from `/proc/self/auxv` (`AT_HWCAP2`).
fn has_kernel_fsgsbase() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let Ok(fd) = sys::openat(
            sys::AT_FDCWD,
            b"/proc/self/auxv\0",
            sys::O_RDONLY | sys::O_CLOEXEC,
            0,
        ) else {
            return false;
        };
        let mut buf = [0u8; 512];
        let mut off = 0u64;
        let mut found = false;
        'outer: loop {
            match sys::pread64(fd, &mut buf, off) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let pair_size = 2 * core::mem::size_of::<usize>();
                    let pairs = n / pair_size;
                    if pairs == 0 {
                        break;
                    }
                    for i in 0..pairs {
                        let base = i * pair_size;
                        let key = usize::from_ne_bytes(
                            buf[base..base + core::mem::size_of::<usize>()]
                                .try_into()
                                .unwrap(),
                        );
                        let val = usize::from_ne_bytes(
                            buf[base + core::mem::size_of::<usize>()..base + pair_size]
                                .try_into()
                                .unwrap(),
                        );
                        if key == AT_NULL {
                            break 'outer;
                        }
                        if key == AT_HWCAP2 {
                            found = (val & HWCAP2_FSGSBASE) != 0;
                            break 'outer;
                        }
                    }
                    off = off.saturating_add((pairs * pair_size) as u64);
                }
            }
        }
        let _ = sys::close(fd);
        found
    })
}

/// The host's XSAVE layout as far as it fits `VcpuShm::fp_buf`.
fn host_xsave() -> &'static HostXsave {
    static XS: OnceLock<HostXsave> = OnceLock::new();
    XS.get_or_init(|| HostXsave::detect(FP_BUF_MAX))
}

/// Detect host hardware `MXCSR_MASK` via `fxsave64` so `set_fp_state` can never `#GP`.
fn host_mxcsr_mask() -> u32 {
    static CACHED: OnceLock<u32> = OnceLock::new();
    *CACHED.get_or_init(|| {
        #[repr(C, align(16))]
        struct FxBuf([u8; 512]);
        let mut buf = FxBuf([0u8; 512]);
        // SAFETY: `buf` is 16-byte aligned and 512 bytes long, matching `fxsave64`.
        unsafe {
            asm!(
                "fxsave64 [{}]",
                in(reg) buf.0.as_mut_ptr(),
                options(nostack, preserves_flags)
            );
        }
        let mask = u32::from_le_bytes([buf.0[28], buf.0[29], buf.0[30], buf.0[31]]);
        if mask == 0 {
            FpState::FALLBACK_MXCSR_MASK
        } else {
            mask
        }
    })
}

/// Allocate and size a `memfd` of `size` bytes with `flags`.
fn create_memfd(name_nul: &[u8], flags: usize, size: usize) -> Result<OwnedFd, PlatformError> {
    let raw_fd = sys::memfd_create(name_nul, flags).map_err(errno_to_platform_error)?;
    let fd = OwnedFd::new(raw_fd);
    loop {
        match sys::ftruncate(fd.as_raw_fd(), size as i64) {
            Ok(()) => break,
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
    Ok(fd)
}

/// Shared sealed read-only `memfd` holding the PIC stub assembly blob (created once per process).
///
/// Sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` BEFORE
/// any stub maps it `MAP_SHARED | PROT_READ | PROT_EXEC`, preventing any guest
/// `mprotect(..., PROT_WRITE)` (returns `EACCES`) or cross-space code injection (B1).
fn stub_code_memfd() -> Result<&'static OwnedFd, PlatformError> {
    static CODE_FD: OnceLock<OwnedFd> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    if let Some(fd) = CODE_FD.get() {
        return Ok(fd);
    }
    let _guard = INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(fd) = CODE_FD.get() {
        return Ok(fd);
    }

    let start = (&raw const __rvisor_stub_code_start) as usize;
    let end = (&raw const __rvisor_stub_code_end) as usize;
    let len = end.checked_sub(start).ok_or(PlatformError::Backend(0))?;
    // m3: require strict room for trailing `ud2` so a trailing `syscall` can never
    // yield `seccomp_data.instruction_pointer == stub_code_end`.
    assert!(
        len > 0 && len + 2 <= STUB_CODE_SIZE as usize,
        "stub code blob ({len} bytes) must leave room for trailing ud2 within STUB_CODE_SIZE ({STUB_CODE_SIZE})"
    );

    // Populate a private buffer and write(2) it into the memfd instead of creating a
    // temporary `MAP_SHARED | PROT_WRITE` mapping. A concurrent `fork()`/`clone()` in
    // another thread (e.g., another stub spawn or test process) can inherit a live shared
    // writable VMA and cause `F_ADD_SEALS(F_SEAL_WRITE)` to fail with `EBUSY` (errno 16).
    let mut image = vec![0xccu8; STUB_CODE_SIZE as usize];
    // SAFETY: `start..end` is immutable `.text` embedded in this binary (`len + 2 <= STUB_CODE_SIZE`).
    unsafe {
        core::ptr::copy_nonoverlapping(start as *const u8, image.as_mut_ptr(), len);
    }
    image[len] = 0x0f;
    image[len + 1] = 0x0b; // trailing `ud2`

    let fd = create_memfd(
        b"rvisor-systrap-code\0",
        sys::MFD_CLOEXEC | MFD_ALLOW_SEALING,
        STUB_CODE_SIZE as usize,
    )?;
    sys::write_all(fd.as_raw_fd(), &image).map_err(errno_to_platform_error)?;

    // Seal permanently before exposing `fd` to any stub process. Because `fd` has never
    // been mapped `MAP_SHARED | PROT_WRITE`, `i_mmap_writable == 0` is guaranteed even
    // under concurrent `fork()`/`clone()` in other threads.
    let seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL;
    // SAFETY: `fd` is a live `MFD_ALLOW_SEALING` memfd with zero writable mappings.
    sys::decode_ret(unsafe {
        sys::syscall3(
            sys::SYS_FCNTL,
            fd.as_raw_fd() as isize as usize,
            F_ADD_SEALS,
            seals,
        )
    })
    .map_err(errno_to_platform_error)?;

    // Re-open `O_RDONLY | O_CLOEXEC` before caching so `MAP_SHARED | PROT_READ | PROT_EXEC`
    // in the stub clears `VM_MAYWRITE` without hitting `shmem_mmap`'s `F_SEAL_WRITE` `-EPERM`
    // check on Linux kernels before 6.12/6.13 (issue #581), while keeping both the seals and
    // `!VM_MAYWRITE` (`mprotect(..., PROT_WRITE) == EACCES`) intact.
    let ro_fd = open_readonly_memfd(fd.as_raw_fd())?;
    drop(fd);

    let _ = CODE_FD.set(ro_fd);
    Ok(CODE_FD.get().expect("stub code memfd initialized"))
}

fn stub_section_offsets() -> (u64, u64, u64, u64) {
    let start = (&raw const __rvisor_stub_code_start) as usize;
    let entry = (&raw const __rvisor_stub_entry) as usize;
    let mm_start = (&raw const __rvisor_stub_mm_start) as usize;
    let vcpu_start = (&raw const __rvisor_stub_vcpu_start) as usize;
    let end = (&raw const __rvisor_stub_code_end) as usize;
    assert!(entry >= start && mm_start > entry);
    assert!(vcpu_start > mm_start + 2);
    assert!(end > vcpu_start + 2);
    assert!(end - start + 2 <= STUB_CODE_SIZE as usize);
    (
        (entry - start) as u64,
        (mm_start - start) as u64,
        (vcpu_start - start) as u64,
        (end - start) as u64,
    )
}

#[derive(Copy, Clone)]
enum BpfJump {
    Next,
    Kill,
    Trap,
    Allow,
    Label(usize),
}

/// Tiny classic-BPF assembler with forward labels; `finish` appends the three
/// shared `KILL_PROCESS` / `TRAP` / `ALLOW` returns and resolves every jump.
struct BpfBuilder {
    ops: Vec<(u16, BpfJump, BpfJump, u32)>,
    labels: Vec<usize>,
}

impl BpfBuilder {
    fn new() -> Self {
        Self {
            ops: Vec::new(),
            labels: Vec::new(),
        }
    }

    fn label(&mut self) -> usize {
        self.labels.push(usize::MAX);
        self.labels.len() - 1
    }

    fn bind(&mut self, label: usize) {
        self.labels[label] = self.ops.len();
    }

    fn ld(&mut self, k: u32) {
        self.ops
            .push((BPF_LD_W_ABS, BpfJump::Next, BpfJump::Next, k));
    }

    fn jeq(&mut self, k: u32, t: BpfJump, f: BpfJump) {
        self.ops.push((BPF_JMP_JEQ_K, t, f, k));
    }

    fn jge(&mut self, k: u32, t: BpfJump, f: BpfJump) {
        self.ops.push((BPF_JMP_JGE_K, t, f, k));
    }

    fn ret(&mut self, k: u32) {
        self.ops.push((BPF_RET_K, BpfJump::Next, BpfJump::Next, k));
    }

    fn finish(self) -> ([SockFilter; MAX_BPF_INSNS], u16) {
        let n = self.ops.len();
        let (kill, trap, allow) = (n, n + 1, n + 2);
        assert!(n + 3 <= MAX_BPF_INSNS);
        let target = |j: BpfJump, i: usize| -> u8 {
            let to = match j {
                BpfJump::Next => i + 1,
                BpfJump::Kill => kill,
                BpfJump::Trap => trap,
                BpfJump::Allow => allow,
                BpfJump::Label(l) => self.labels[l],
            };
            u8::try_from(to - (i + 1)).expect("BPF jump out of range")
        };
        let mut f = [SockFilter::default(); MAX_BPF_INSNS];
        for (i, &(code, t, fl, k)) in self.ops.iter().enumerate() {
            let (jt, jf) = if code == BPF_RET_K || code == BPF_LD_W_ABS {
                (0, 0)
            } else {
                (target(t, i), target(fl, i))
            };
            f[i] = SockFilter { code, jt, jf, k };
        }
        for (i, k) in [
            (kill, SECCOMP_RET_KILL_PROCESS),
            (trap, SECCOMP_RET_TRAP),
            (allow, SECCOMP_RET_ALLOW),
        ] {
            f[i] = SockFilter {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k,
            };
        }
        (f, (n + 3) as u16)
    }
}

/// Build the MM-thread filter, which every vCPU thread also inherits when Thread 0 clones it.
///
/// With `ip` the address after the `syscall` instruction:
/// - `ip` outside the stub code, in Section 1, or anywhere not covered below -> `TRAP`
///   (Thread 0 keeps every signal blocked, so a `TRAP` there kills the process).
/// - `[mm_start + 2 .. vcpu_start)`: `AUDIT_ARCH_X86_64` and [`MM_ALLOWED_SYSCALLS`],
///   `clone(VCPU_CLONE_FLAGS)`, or `prctl(PR_SET_SECCOMP)` -> `ALLOW`, else `TRAP`.
/// - `[vcpu_start + 2 .. code_end)`: `AUDIT_ARCH_X86_64` and the vCPU allowlist
///   (`rt_sigreturn`, `futex`, `rt_sigtimedwait`, `exit_group`, plus `arch_prctl` only
///   without `FSGSBASE`) -> `ALLOW`, else `KILL_PROCESS`.
///
/// With `base == 0` the `ip` comparisons in instructions 3..=6 hold offsets, and the
/// spawner child patches `filters[1].k = stub_hi` and adds `stub_lo` to `filters[3..=6].k`.
fn build_mm_bpf(
    base: u64,
    mm_start_off: u32,
    vcpu_start_off: u32,
    code_end_off: u32,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let vcpu_allowed = if has_fsgsbase {
        VCPU_ALLOWED_SYSCALLS_FSGSBASE
    } else {
        VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE
    };
    let mut b = BpfBuilder::new();
    let (mm, vcpu, clone, prctl, write, recvfrom) = (
        b.label(),
        b.label(),
        b.label(),
        b.label(),
        b.label(),
        b.label(),
    );
    b.ld(SECCOMP_DATA_IP_HI);
    b.jeq(hi, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_IP_LO);
    b.jge(
        lo.wrapping_add(mm_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(
        lo.wrapping_add(vcpu_start_off),
        BpfJump::Next,
        BpfJump::Label(mm),
    );
    b.jge(
        lo.wrapping_add(vcpu_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(
        lo.wrapping_add(code_end_off),
        BpfJump::Trap,
        BpfJump::Label(vcpu),
    );

    b.bind(vcpu);
    b.ld(SECCOMP_DATA_ARCH);
    b.jeq(AUDIT_ARCH_X86_64, BpfJump::Next, BpfJump::Kill);
    b.ld(SECCOMP_DATA_NR);
    for &nr in vcpu_allowed {
        b.jeq(nr, BpfJump::Allow, BpfJump::Next);
    }
    b.ret(SECCOMP_RET_KILL_PROCESS);

    b.bind(mm);
    b.ld(SECCOMP_DATA_ARCH);
    b.jeq(AUDIT_ARCH_X86_64, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_NR);
    for &nr in MM_ALLOWED_SYSCALLS {
        b.jeq(nr, BpfJump::Allow, BpfJump::Next);
    }
    b.jeq(SYS_CLONE_NR, BpfJump::Label(clone), BpfJump::Next);
    b.jeq(SYS_PWRITE64_NR, BpfJump::Label(write), BpfJump::Next);
    b.jeq(SYS_RECVFROM_NR, BpfJump::Label(recvfrom), BpfJump::Next);
    b.jeq(SYS_PRCTL_NR, BpfJump::Label(prctl), BpfJump::Trap);

    b.bind(write);
    b.ld(SECCOMP_DATA_ARG0_LO);
    b.jeq(STUB_REPLY_FD as u32, BpfJump::Allow, BpfJump::Trap);

    // Lifeline probe: recvfrom(STUB_SOCK_FD=3, buf, len, MSG_PEEK|MSG_DONTWAIT, NULL, NULL).
    b.bind(recvfrom);
    b.ld(SECCOMP_DATA_ARG0_LO);
    b.jeq(STUB_SOCK_FD as u32, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARG0_HI);
    b.jeq(0, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARG3_LO);
    b.jeq(MSG_PEEK_DONTWAIT, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARG3_HI);
    b.jeq(0, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARG4_LO);
    b.jeq(0, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARG4_HI);
    b.jeq(0, BpfJump::Allow, BpfJump::Trap);

    b.bind(clone);
    b.ld(SECCOMP_DATA_ARG0_LO);
    b.jeq(VCPU_CLONE_FLAGS as u32, BpfJump::Allow, BpfJump::Trap);

    b.bind(prctl);
    b.ld(SECCOMP_DATA_ARG0_LO);
    b.jeq(PR_SET_SECCOMP, BpfJump::Allow, BpfJump::Trap);
    b.finish()
}

/// Build the vCPU filter a new vCPU thread stacks on top of the inherited MM-thread filter.
///
/// It only withdraws the MM-window permissions: any `ip` inside the stub's 4 GiB
/// window but outside `[vcpu_start + 2 .. code_end)` -> `TRAP`; everything else
/// -> `ALLOW` (the MM-thread filter still decides, and the stricter action wins).
fn build_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    code_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let mut b = BpfBuilder::new();
    b.ld(SECCOMP_DATA_IP_HI);
    b.jeq(hi, BpfJump::Next, BpfJump::Allow);
    b.ld(SECCOMP_DATA_IP_LO);
    b.jge(
        lo.wrapping_add(vcpu_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(lo.wrapping_add(code_end_off), BpfJump::Trap, BpfJump::Allow);
    b.finish()
}

/// Build the standalone vCPU filter installed by slot 0 (cloned before `mm_bpf`).
///
/// Equivalent in policy for every `(ip, arch, nr)` to `build_mm_bpf` + `build_vcpu_bpf`:
/// - `ip` outside `[vcpu_start + 2 .. code_end)` -> `TRAP`
/// - `arch != AUDIT_ARCH_X86_64` -> `KILL_PROCESS`
/// - `nr` in the vCPU allowlist -> `ALLOW`
/// - anything else inside the vCPU window -> `KILL_PROCESS`
///
/// With `base == 0`, `filters[1].k` holds `stub_hi` (`0`) and `filters[3..=4].k` hold
/// relative offsets patched with `stub_lo` by the spawner child before `__rvisor_stub_entry`.
fn build_standalone_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    code_end_off: u32,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_SLOT0_VCPU_BPF_INSNS], u16) {
    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let vcpu_allowed = if has_fsgsbase {
        VCPU_ALLOWED_SYSCALLS_FSGSBASE
    } else {
        VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE
    };
    let mut b = BpfBuilder::new();
    b.ld(SECCOMP_DATA_IP_HI);
    b.jeq(hi, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_IP_LO);
    b.jge(
        lo.wrapping_add(vcpu_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(lo.wrapping_add(code_end_off), BpfJump::Trap, BpfJump::Next);
    b.ld(SECCOMP_DATA_ARCH);
    b.jeq(AUDIT_ARCH_X86_64, BpfJump::Next, BpfJump::Kill);
    b.ld(SECCOMP_DATA_NR);
    for (idx, &nr) in vcpu_allowed.iter().enumerate() {
        let on_false = if idx + 1 == vcpu_allowed.len() {
            BpfJump::Kill
        } else {
            BpfJump::Next
        };
        b.jeq(nr, BpfJump::Allow, on_false);
    }
    let (full, len) = b.finish();
    assert!(
        (len as usize) <= MAX_SLOT0_VCPU_BPF_INSNS,
        "standalone vCPU BPF ({len} insns) exceeds MAX_SLOT0_VCPU_BPF_INSNS ({MAX_SLOT0_VCPU_BPF_INSNS})"
    );
    let mut out = [SockFilter::default(); MAX_SLOT0_VCPU_BPF_INSNS];
    out[..len as usize].copy_from_slice(&full[..len as usize]);
    (out, len)
}

/// Pre-populate the MM-thread and standalone slot-0 vCPU filter templates in `proc` before
/// spawning a stub.
fn init_mm_bpf_template(proc_shm: *mut ProcShm, has_fsgsbase: bool) {
    let (_, mm_start, vcpu_start, code_end) = stub_section_offsets();
    let (filters, len) = build_mm_bpf(
        0,
        mm_start as u32,
        vcpu_start as u32,
        code_end as u32,
        has_fsgsbase,
    );
    let fprog = SockFprog {
        len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    let (slot0_filters, slot0_len) =
        build_standalone_vcpu_bpf(0, vcpu_start as u32, code_end as u32, has_fsgsbase);
    let slot0_fprog = SockFprog {
        len: slot0_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    // SAFETY: `proc_shm` is our writable `ProcShm` mapping, accessed before stub clone.
    unsafe {
        core::ptr::write_volatile(&raw mut (*proc_shm).mm_bpf_filters, filters);
        core::ptr::write_volatile(&raw mut (*proc_shm).mm_bpf_fprog, fprog);
        core::ptr::write_volatile(&raw mut (*proc_shm).slot0_vcpu_bpf_filters, slot0_filters);
        core::ptr::write_volatile(&raw mut (*proc_shm).slot0_vcpu_bpf_fprog, slot0_fprog);
    }
}

/// Re-open an existing memfd as `O_RDONLY | O_CLOEXEC` via `/proc/self/fd/<fd>`
/// so mapping it `MAP_SHARED | PROT_READ` in the stub clears `VM_MAYWRITE`.
/// Fails closed if `/proc/self/fd/<fd>` cannot be opened read-only.
fn open_readonly_memfd(fd: i32) -> Result<OwnedFd, PlatformError> {
    let path = format!("/proc/self/fd/{fd}\0");
    sys::openat(
        sys::AT_FDCWD,
        path.as_bytes(),
        sys::O_RDONLY | sys::O_CLOEXEC,
        0,
    )
    .map(OwnedFd::new)
    .map_err(errno_to_platform_error)
}

fn random_probe_start_slot() -> u64 {
    let mut bytes = [0u8; 8];
    if sys::getrandom(&mut bytes, 0).is_ok() {
        u64::from_ne_bytes(bytes) & STUB_BASE_SLOT_MASK
    } else {
        rdtsc() & STUB_BASE_SLOT_MASK
    }
}

fn fallback_max_close_fd() -> u32 {
    let mut rl = RLimit {
        rlim_cur: FALLBACK_MAX_FD_CAP,
        rlim_max: FALLBACK_MAX_FD_CAP,
    };
    // SAFETY: `prlimit64(0, RLIMIT_NOFILE, NULL, &mut rl)` queries current soft fd limit.
    let rc = unsafe { sys::syscall4(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 0, (&raw mut rl) as usize) };
    if rc == 0 {
        rl.rlim_cur
            .clamp((STUB_REPLY_FD + 2) as u64, FALLBACK_MAX_FD_CAP) as u32
    } else {
        FALLBACK_MAX_FD_CAP as u32
    }
}

// ---------------------------------------------------------------------------
// Futex, pidfd, socketpair & SCM_RIGHTS helpers (warden side)
// ---------------------------------------------------------------------------

#[inline]
fn futex_wake_shared(word: &AtomicU32, count: u32) {
    // SAFETY: `word` is a 4-byte aligned live `AtomicU32` inside shared memory.
    unsafe {
        let _ = sys::syscall6(
            sys::SYS_FUTEX,
            core::ptr::from_ref(word) as usize,
            FUTEX_WAKE,
            count as usize,
            0,
            0,
            0,
        );
    }
}

/// Wait on shared `futex(FUTEX_WAIT)` with a bounded timeout so a dead stub can never hang forever.
#[inline]
fn futex_wait_timeout(word: &AtomicU32, expected: u32, timeout_ns: i64) -> i32 {
    let ts = Timespec {
        tv_sec: timeout_ns / 1_000_000_000,
        tv_nsec: timeout_ns % 1_000_000_000,
    };
    // SAFETY: `word` is a 4-byte aligned live `AtomicU32` and `ts` is a valid `Timespec`.
    match sys::decode_ret(unsafe {
        sys::syscall6(
            sys::SYS_FUTEX,
            core::ptr::from_ref(word) as usize,
            FUTEX_WAIT,
            expected as usize,
            (&raw const ts) as usize,
            0,
            0,
        )
    }) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

fn try_pidfd_open(pid: i32) -> Option<OwnedFd> {
    // SAFETY: `pidfd_open(pid, 0)` takes integer arguments and sets `O_CLOEXEC` automatically.
    sys::decode_ret(unsafe { sys::syscall2(SYS_PIDFD_OPEN, pid as isize as usize, 0) })
        .ok()
        .map(|fd| OwnedFd::new(fd as i32))
}

#[inline]
fn pidfd_send_signal(pidfd: i32, sig: i32) -> Result<(), i32> {
    // SAFETY: `pidfd_send_signal(pidfd, sig, NULL, 0)` validates the kernel process handle
    // so signals can never be delivered to a recycled PID.
    sys::decode_ret(unsafe {
        sys::syscall4(
            SYS_PIDFD_SEND_SIGNAL,
            pidfd as isize as usize,
            sig as isize as usize,
            0,
            0,
        )
    })
    .map(|_| ())
}

#[inline]
fn ns_to_timespec(ns: u64) -> (i64, i64) {
    ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64)
}

/// Non-blocking: has the process behind `pidfd` exited (`POLLIN`)?
fn pidfd_exited(pidfd: &OwnedFd) -> bool {
    poll_in(pidfd.as_raw_fd(), 0)
}

/// Wait up to `timeout_ns` for `fd` to become readable (`POLLIN`).
fn poll_in(fd: i32, timeout_ns: u64) -> bool {
    const POLLIN: i16 = 1;
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    let start = if timeout_ns > 0 {
        Some(monotonic_nanos())
    } else {
        None
    };
    loop {
        let rem_ns = match start {
            Some(t0) => timeout_ns.saturating_sub(monotonic_nanos().saturating_sub(t0)),
            None => 0,
        };
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let ts = Timespec {
            tv_sec: (rem_ns / 1_000_000_000) as _,
            tv_nsec: (rem_ns % 1_000_000_000) as _,
        };
        // SAFETY: `pfd` and `ts` are valid for the duration of the syscall.
        let r = sys::decode_ret(unsafe {
            sys::syscall6(
                SYS_PPOLL,
                (&raw mut pfd) as usize,
                1,
                (&raw const ts) as usize,
                0,
                8,
                0,
            )
        });
        match r {
            Err(e) if e == Errno::EINTR.raw() && rem_ns > 0 => continue,
            Ok(n) if n > 0 => return (pfd.revents & POLLIN) != 0,
            _ => return false,
        }
    }
}

fn create_socketpair() -> Result<(OwnedFd, OwnedFd), PlatformError> {
    let mut sv = [-1 as c_int; 2];
    // SAFETY: `sv` is a valid writable 2-element `c_int` array.
    sys::decode_ret(unsafe {
        sys::syscall4(
            SYS_SOCKETPAIR,
            AF_UNIX,
            SOCK_SEQPACKET | SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr() as usize,
        )
    })
    .map_err(errno_to_platform_error)?;
    Ok((OwnedFd::new(sv[0]), OwnedFd::new(sv[1])))
}

fn send_fd_over_socket(sock_fd: i32, fd_to_send: i32) -> Result<(), PlatformError> {
    let mut byte = [0x55u8; 1];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr().cast::<c_void>(),
        iov_len: 1,
    };
    let mut cmsg = CmsgFdBuf {
        cmsg_len: 20, // CMSG_LEN(sizeof(int))
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
        fd: fd_to_send,
        _pad: 0,
    };
    let msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: &raw mut iov,
        msg_iovlen: 1,
        msg_control: (&raw mut cmsg).cast::<c_void>(),
        msg_controllen: core::mem::size_of::<CmsgFdBuf>(),
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock_fd` is a live `AF_UNIX` `SOCK_SEQPACKET` fd and `msg` points to valid stack structs.
        match sys::decode_ret(unsafe {
            sys::syscall3(
                SYS_SENDMSG,
                sock_fd as isize as usize,
                (&raw const msg) as usize,
                MSG_NOSIGNAL,
            )
        }) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(PlatformError::Backend(Errno::EIO.raw())),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
}

fn decode_x86_fault_access(trapno: u64, err: u64) -> Access {
    if trapno != X86_TRAP_PF {
        return Access::UNKNOWN;
    }
    if (err & X86_PF_INSTR) != 0 {
        Access::EXEC
    } else if (err & X86_PF_WRITE) != 0 {
        Access::WRITE
    } else {
        Access::READ
    }
}

// ---------------------------------------------------------------------------
// Dedicated process-lifetime raw-cloned spawner thread (M4)
// ---------------------------------------------------------------------------

struct StubSpawner {
    lock: Mutex<()>,
    req: UnsafeCell<SpawnRequest>,
}

// SAFETY: Access to `req` is serialized on the caller side by `lock` and synchronized
// with the raw-cloned spawner thread via `req.state` futex Acquire/Release ordering.
unsafe impl Sync for StubSpawner {}

static STUB_SPAWNER: OnceLock<Result<&'static StubSpawner, PlatformError>> = OnceLock::new();

fn global_spawner() -> Result<&'static StubSpawner, PlatformError> {
    *STUB_SPAWNER.get_or_init(init_stub_spawner)
}

fn init_stub_spawner() -> Result<&'static StubSpawner, PlatformError> {
    // SAFETY: Private anonymous stack mapping owned for the lifetime of the warden process.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }
    .map_err(errno_to_platform_error)?;
    let stack_top = (stack_base + SPAWNER_STACK_SIZE) & !0xf;

    let spawner: &'static StubSpawner = Box::leak(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: UnsafeCell::new(SpawnRequest {
            state: AtomicU32::new(0),
            warden_pid: 0,
            code_fd: -1,
            mm_req_fd: -1,
            rw_shm_fd: -1,
            parent_sock_fd: -1,
            child_sock_fd: -1,
            reply_fd: -1,
            max_fd_fallback: FALLBACK_MAX_FD_CAP as u32,
            skip_pdeathsig: 0,
            probe_start_slot: 0,
            entry_off: 0,
            result: 0,
        }),
    }));

    // Temporarily mask ALL maskable signals across raw `SYS_CLONE` so the spawner thread
    // (and every stub child it forks) starts with all maskable signals blocked from instruction 0.
    let all_masked = !0u64;
    let mut old_mask = 0u64;
    let masked = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)).is_ok();

    let req_ptr = spawner.req.get() as usize;
    let entry_ptr = __rvisor_systrap_spawner_loop as *const () as usize;
    let mut tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `r8 (tls) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq == NULL`, `robust_list == NULL`, `fs_base == 0`, and all signals masked.
    // - In the child thread (`rax == 0`), `rsp` is already `stack_top` and execution
    //   jumps straight to pure-asm `__rvisor_systrap_spawner_loop` with `r15 = req_ptr`.
    // - In the parent (`rax != 0`), control jumps to `2:` without clobbering registers.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "jmp r14",
            "2:",
            inlateout("rax") sys::SYS_CLONE as isize => tid,
            in("rdi") CLONE_THREAD_FLAGS,
            in("rsi") stack_top,
            in("rdx") 0usize,
            in("r10") 0usize,
            in("r8") 0usize,
            in("r14") entry_ptr,
            in("r15") req_ptr,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }

    if masked {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);
    }

    if let Err(err) = sys::decode_ret(tid) {
        // SAFETY: `stack_base` was mapped above and no spawner thread started.
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_STACK_SIZE) };
        return Err(errno_to_platform_error(err));
    }

    Ok(spawner)
}

impl StubSpawner {
    #[allow(clippy::too_many_arguments)]
    fn spawn_stub(
        &self,
        code_fd: i32,
        mm_req_fd: i32,
        rw_shm_fd: i32,
        reply_fd: i32,
        parent_sock_fd: i32,
        child_sock_fd: i32,
        skip_pdeathsig: bool,
    ) -> Result<i32, PlatformError> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req_ptr = self.req.get();
        let (entry_off, _, _, _) = stub_section_offsets();

        // SAFETY: Caller holds `self.lock` and spawner thread is parked waiting for `state == 1`.
        // Raw pointer projection `&*(&raw const (*req_ptr).state)` never forms `&SpawnRequest`.
        let state_word = unsafe {
            core::ptr::write_volatile(&raw mut (*req_ptr).warden_pid, sys::getpid());
            core::ptr::write_volatile(&raw mut (*req_ptr).code_fd, code_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).mm_req_fd, mm_req_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).rw_shm_fd, rw_shm_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).reply_fd, reply_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).parent_sock_fd, parent_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).child_sock_fd, child_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).max_fd_fallback, fallback_max_close_fd());
            core::ptr::write_volatile(
                &raw mut (*req_ptr).skip_pdeathsig,
                u32::from(skip_pdeathsig),
            );
            core::ptr::write_volatile(
                &raw mut (*req_ptr).probe_start_slot,
                random_probe_start_slot(),
            );
            core::ptr::write_volatile(&raw mut (*req_ptr).entry_off, entry_off);
            core::ptr::write_volatile(&raw mut (*req_ptr).result, 0);
            raw_atomic(&raw const (*req_ptr).state)
        };

        state_word.store(1, Ordering::Release);
        sys::futex_wake_private(state_word, 1);

        while state_word.load(Ordering::Acquire) != 0 {
            sys::futex_wait_private(state_word, 1);
        }

        // SAFETY: Spawner published `state = 0` with full-barrier `xchg` after writing `result`.
        let raw_pid = unsafe { core::ptr::read_volatile(&raw const (*req_ptr).result) };
        sys::decode_ret(raw_pid)
            .map(|pid| pid as i32)
            .map_err(errno_to_platform_error)
    }
}

// ---------------------------------------------------------------------------
// Per-space stub process: one MM thread (Thread 0) plus a pool of vCPU threads,
// each with its own `VcpuShm` page and altstack (B1 sealed code, B5 reap_lock + pidfd,
// M2 raw shm, RO MmReqPage, stacked MM-thread + vCPU seccomp filters)
// ---------------------------------------------------------------------------

/// How long a `run` waiting for a busy vCPU thread sleeps before re-checking kicks.
const POOL_WAIT: std::time::Duration = std::time::Duration::from_millis(10);

/// RW `MAP_SHARED` warden-side mapping of a stub memfd, unmapped on drop.
struct SharedMapping {
    addr: usize,
    len: usize,
}

impl SharedMapping {
    fn new(fd: &OwnedFd, len: usize) -> Result<Self, PlatformError> {
        // SAFETY: Fresh shared mapping of a live memfd of at least `len` bytes.
        let addr = unsafe {
            sys::mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;
        Ok(Self { addr, len })
    }
}

impl Drop for SharedMapping {
    fn drop(&mut self) {
        // SAFETY: `addr..addr + len` came from a successful `mmap` owned by `self`.
        let _ = unsafe { sys::munmap(self.addr, self.len) };
    }
}

/// One vCPU stub thread. `tid` comes from `/proc/<pid>/task` for slots 1+ (and from
/// Thread 0's pre-guest bootstrap `clone` return in `mm_ret` for slot 0).
///
/// `busy` is the lease token, `ready` tracks whether pipelined slot-0 boot has reached
/// `STATE_STUB_READY`, and `fp_owner` is the `VcpuId` (0 = none) whose live FP state
/// sits in this thread's signal frame; all change on this thread's own cache line, so
/// a vCPU re-leasing its own thread touches no state shared with other vCPUs.
#[repr(align(64))]
struct StubThread {
    slot: u32,
    tid: i32,
    shm: *mut VcpuShm,
    busy: AtomicBool,
    ready: AtomicBool,
    fp_owner: AtomicU32,
    sigsys_exits: AtomicU64,
    patched_exits: AtomicU64,
    ud_exits: AtomicU64,
    backoff: SpinBackoff,
}

/// Adaptive-spin state of one warden waiter, in warden memory (`SeccompTrapConfig::adaptive`).
///
/// After `n` consecutive timed-out spins the next `2^min(n, SPIN_MAX_LEVEL) - 1` waits
/// sleep without spinning. The warden also decides the stub side's spin for the wait
/// that mirrors this one (`spin_hint`): the stub spins only while the warden does and
/// the warden's last turnaround (wait end to next request) fit in the spin window.
#[derive(Default)]
struct SpinBackoff {
    skip: AtomicU32,
    level: AtomicU32,
    done_tsc: AtomicU64,
}

impl SpinBackoff {
    /// Record the end of a wait (the start of the warden's turnaround).
    fn done(&self) {
        self.done_tsc.store(rdtsc(), Ordering::Relaxed);
    }

    /// Whether the stub should spin for the request that follows this one.
    fn peer_spins(&self, spin_tsc: u64) -> bool {
        self.skip.load(Ordering::Relaxed) == 0
            && rdtsc().wrapping_sub(self.done_tsc.load(Ordering::Relaxed)) < spin_tsc
    }

    /// Whether this wait spins; a wait that does not counts down `skip`.
    fn try_spin(&self) -> bool {
        let skip = self.skip.load(Ordering::Relaxed);
        if skip == 0 {
            return true;
        }
        self.skip.store(skip - 1, Ordering::Relaxed);
        false
    }

    fn hit(&self) {
        if self.level.load(Ordering::Relaxed) != 0 {
            self.level.store(0, Ordering::Relaxed);
        }
    }

    fn miss(&self) {
        let level = (self.level.load(Ordering::Relaxed) + 1).min(SPIN_MAX_LEVEL);
        self.level.store(level, Ordering::Relaxed);
        self.skip.store((1 << level) - 1, Ordering::Relaxed);
    }
}

// SAFETY: `shm` stays mapped while the owning `StubProcess` lives (every `StubThread`
// is reached through it) and is only accessed through raw volatile/atomic projections
// by the current lease holder.
unsafe impl Send for StubThread {}
unsafe impl Sync for StubThread {}

impl StubThread {
    #[inline]
    fn state(&self) -> &AtomicU32 {
        // SAFETY: `shm` is a live, page-aligned `VcpuShm`; only `&AtomicU32` is formed.
        unsafe { raw_atomic(&raw const (*self.shm).state) }
    }

    #[inline]
    fn stub_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `state`.
        unsafe { raw_atomic(&raw const (*self.shm).stub_sleeping) }
    }

    #[inline]
    fn warden_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `state`.
        unsafe { raw_atomic(&raw const (*self.shm).warden_sleeping) }
    }

    #[inline]
    fn spin_hint(&self) -> &AtomicU32 {
        // SAFETY: As in `state`.
        unsafe { raw_atomic(&raw const (*self.shm).spin_hint) }
    }

    #[inline]
    fn owner(&self) -> Option<VcpuId> {
        match self.fp_owner.load(Ordering::Acquire) {
            0 => None,
            id => Some(VcpuId(id)),
        }
    }
}

/// Slow-path pool state: thread creation and waiting.
struct ThreadPool {
    creating: bool,
}

/// Exclusive use of one vCPU thread; returns it to the pool on drop.
struct ThreadLease<'a> {
    stub: &'a StubProcess,
    thread: &'a StubThread,
}

impl Drop for ThreadLease<'_> {
    fn drop(&mut self) {
        self.thread.busy.store(false, Ordering::SeqCst);
        self.stub.wake_waiters();
    }
}

enum PoolStep<'a> {
    Leased(ThreadLease<'a>),
    Create(u32),
    Wait,
}

struct StubMmapArgs {
    addr: u64,
    len: u64,
    prot: u64,
    flags: u64,
    fd: i32,
    offset: u64,
}

/// First stub fd number of the backing-fd cache (fds `FD_CACHE_BASE..+FD_CACHE_SLOTS`).
const FD_CACHE_BASE: u64 = 16;
const FD_CACHE_SLOTS: usize = 64;

/// A backing fd already installed in the stub. `fd` tracks the registry's fd guard, so
/// an entry is valid only while that exact backing is still registered.
struct CachedFd {
    region: RegionId,
    fd: Weak<OwnedFd>,
}

struct MmInner {
    /// Monotonic sequence number of the last MM RPC submitted to Thread 0.
    mm_seq: u32,
    /// Whether `MmReqPage::vcpu_bpf_*` has been lazily populated for slot 1+ clones.
    vcpu_bpf_initialized: bool,
    fd_cache: Vec<Option<CachedFd>>,
    next_victim: usize,
    /// The stub is reaped: no request can be answered any more, and none is sent.
    stub_gone: bool,
}

/// One guest mapping as last given to `map` / `protect`.
#[derive(Copy, Clone, Debug)]
struct MapEntry {
    end: u64,
    /// Backing region and the region offset of the entry's first byte.
    src: Option<(RegionId, u64)>,
    prot: Prot,
}

/// A guest text page the stub executes from the usertrap pool instead of its backing.
struct PatchedPage {
    pool: u32,
    /// Backing region and region offset of the page the copy was made from.
    key: (RegionId, u64),
}

/// The per-space usertrap memfd (jump table, trampolines, patched-page pool): warden RW
/// mapping here, read-only (table) and read+exec (trampolines, pool pages) in the stub.
struct UtMem {
    _fd: OwnedFd,
    map: SharedMapping,
}

/// Platform-wide index of patched pages by backing page, so a writable mapping of a
/// backing page in any space drops every stub-private copy of it.
type UtIndexMap = std::collections::BTreeMap<(RegionId, u64), Vec<(SpaceId, u64)>>;

#[derive(Default)]
struct UtIndex {
    pages: Mutex<UtIndexMap>,
    len: AtomicUsize,
}

impl UtIndex {
    fn lock(&self) -> std::sync::MutexGuard<'_, UtIndexMap> {
        self.pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn add(&self, key: (RegionId, u64), at: (SpaceId, u64)) {
        self.lock().entry(key).or_default().push(at);
        self.len.fetch_add(1, Ordering::Relaxed);
    }

    fn remove(&self, key: (RegionId, u64), at: (SpaceId, u64)) {
        let mut pages = self.lock();
        if let Some(v) = pages.get_mut(&key)
            && let Some(i) = v.iter().position(|&x| x == at)
        {
            v.swap_remove(i);
            if v.is_empty() {
                pages.remove(&key);
            }
            self.len.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Patched pages whose backing page lies in `region` at `[lo, hi)`.
    fn hits(&self, region: RegionId, lo: u64, hi: u64) -> Vec<(SpaceId, u64)> {
        if self.len.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let lo = lo & !0xfff;
        self.lock()
            .range((region, lo)..(region, hi))
            .flat_map(|(_, v)| v.iter().copied())
            .collect()
    }
}

/// Warden-side syscall-site patching state of one space. Every decision comes from this
/// state and the backing bytes, never from stub memory the guest can write.
#[derive(Default)]
struct Usertrap {
    maps: std::collections::BTreeMap<u64, MapEntry>,
    /// Traps per unpatched site (`u32::MAX`: not patchable).
    hits: HashMap<u64, u32>,
    /// Patched site -> syscall number.
    sites: HashMap<u64, u32>,
    pages: HashMap<u64, PatchedPage>,
    /// Trampoline slot -> site; slots are never reused.
    slot_sites: Vec<u64>,
    free_pool: Vec<u32>,
    next_pool: u32,
    mem: Option<UtMem>,
}

impl Usertrap {
    fn split(&mut self, at: u64) {
        let Some((&start, &e)) = self.maps.range(..at).next_back() else {
            return;
        };
        if e.end <= at {
            return;
        }
        self.maps.insert(start, MapEntry { end: at, ..e });
        let src = e.src.map(|(r, o)| (r, o + (at - start)));
        self.maps.insert(at, MapEntry { src, ..e });
    }

    /// Split entries at `start` and `end`; return the keys of the entries inside.
    fn carve(&mut self, start: u64, end: u64) -> Vec<u64> {
        self.split(start);
        self.split(end);
        self.maps.range(start..end).map(|(&k, _)| k).collect()
    }

    fn remove(&mut self, start: u64, end: u64) {
        for k in self.carve(start, end) {
            self.maps.remove(&k);
        }
    }

    fn entry(&self, addr: u64) -> Option<(u64, MapEntry)> {
        let (&start, &e) = self.maps.range(..=addr).next_back()?;
        (addr < e.end).then_some((start, e))
    }

    /// The mapping of `[start, end)` changes: its sites start counting afresh.
    fn changed(&mut self, start: u64, end: u64) -> Vec<u64> {
        self.hits
            .retain(|&s, _| s.saturating_add(7) <= start || s >= end);
        self.patched_in(start, end)
    }

    fn patched_in(&self, start: u64, end: u64) -> Vec<u64> {
        self.pages
            .keys()
            .copied()
            .filter(|&p| p >= start && p < end)
            .collect()
    }

    /// Whether `[lo, hi)` of `region` is mapped writable anywhere in this space.
    fn writable_alias(&self, region: RegionId, lo: u64, hi: u64) -> bool {
        self.maps.iter().any(|(&k, e)| {
            e.prot.write()
                && e.src
                    .is_some_and(|(r, o)| r == region && o < hi && lo < o + (e.end - k))
        })
    }
}

/// White-box syscall-site patching counters of one space.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UsertrapStats {
    /// Sites currently patched.
    pub patched_sites: usize,
    /// Syscall exits that arrived as `SIGSYS`.
    pub sigsys_exits: u64,
    /// Syscall exits that arrived through a patched site.
    pub patched_exits: u64,
    /// `#UD` exits turned into syscalls (jump to `site + 5`, or `%gs` not the stub's).
    pub ud_exits: u64,
}

/// Live handover state machine for [`StubProcess::handover_state`].
const HANDOVER_IDLE: u8 = 0;
const HANDOVER_EXPORTING: u8 = 1;
const HANDOVER_FENCED: u8 = 2;
const HANDOVER_COMMITTED: u8 = 3;
const HANDOVER_STAGED: u8 = 4;
const HANDOVER_DESTROYING: u8 = 5;

struct StubProcess {
    pid: i32,
    space: SpaceId,
    /// `true` if this warden spawned the stub child (reaped via `wait4`);
    /// `false` if this stub was adopted via live handover (reaping is owned by subreaper/init,
    /// liveness is checked strictly via `pidfd` `POLLIN`).
    is_child: bool,
    /// Atomic live-handover state machine (`HANDOVER_*`), transitioned via `compare_exchange`.
    handover_state: AtomicU8,
    /// Transferable lifeline probe period (ns), or `0` for `PR_SET_PDEATHSIG` mode.
    lifeline_ns: u64,
    /// Syscall-site patching state; `None` when patching is off.
    ut: Option<Mutex<Usertrap>>,
    ut_threshold: u32,
    ut_index: Arc<UtIndex>,
    /// Chosen base address of this stub inside `X86_64_LAYOUT.stub_reserved`.
    stub_base: u64,
    /// Kernel process handle (Linux 5.3+) preventing PID-reuse signal delivery even
    /// at the kernel level; always combined with `reap_lock`.
    pidfd: Option<OwnedFd>,
    /// Gates ALL signal delivery and `wait4` operations on `pid` so `kick()`,
    /// `poll_stub_exited()`, and `terminate_and_reap()` can never race on or signal
    /// a reaped PID (B5). Thread-directed kicks (`tgkill(pid, tid)`) stay safe while
    /// `pid` is unreaped because the zombie leader keeps the thread group id alive.
    reap_lock: Mutex<bool>,
    spin_tsc: u64,
    spin_adaptive: bool,
    mm_backoff: SpinBackoff,
    parent_sock: OwnedFd,
    mm_req_ptr: *mut MmReqPage,
    proc_shm_ptr: *mut ProcShm,
    vcpu_shm_ptr: *mut VcpuShm,
    /// Serialises MM RPCs only; never held while guest code runs.
    mm_lock: Mutex<MmInner>,
    /// Serialises waiting for pipelined slot 0's `STATE_STUB_READY` transition.
    slot0_init_lock: Mutex<()>,
    /// vCPU threads by slot; slot `i` is set before `threads` exceeds `i`.
    thread_slots: Box<[OnceLock<StubThread>]>,
    /// Number of created vCPU threads (slots `0..threads`).
    threads: AtomicU32,
    pool: Mutex<ThreadPool>,
    pool_cv: Condvar,
    /// Threads blocked on `pool_cv`; wakeups are skipped while zero, since
    /// `Condvar::notify_all` costs a futex syscall even with no waiter.
    waiters: AtomicUsize,
    _mm_req: SharedMapping,
    _rw_shm: SharedMapping,
    _mm_reply: SharedMapping,
    _reply_fd: OwnedFd,
    _mm_req_fd: OwnedFd,
    _rw_shm_fd: OwnedFd,
}

// SAFETY: The raw pointers stay mapped for the lifetime of `StubProcess` (owned
// `SharedMapping`s); MM RPC fields are serialised by `mm_lock`, per-thread fields by
// thread leases, and all IPC accesses use raw volatile/atomic projections.
unsafe impl Send for StubProcess {}
unsafe impl Sync for StubProcess {}

/// Thread ids of `pid` as reported by the kernel.
fn list_tids(pid: i32) -> Result<Vec<i32>, PlatformError> {
    let dir = std::fs::read_dir(format!("/proc/{pid}/task"))
        .map_err(|e| PlatformError::Backend(e.raw_os_error().unwrap_or(Errno::EIO.raw())))?;
    Ok(dir
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect())
}

impl StubProcess {
    fn spawn(
        config: SeccompTrapConfig,
        space: SpaceId,
        ut_index: Arc<UtIndex>,
    ) -> Result<Self, PlatformError> {
        let code_fd = stub_code_memfd()?;
        let spawner = global_spawner()?;
        let mm_req_fd = create_memfd(b"rvisor-systrap-mmreq\0", sys::MFD_CLOEXEC, MM_REQ_SIZE)?;
        let rw_shm_fd = create_memfd(b"rvisor-systrap-shm\0", sys::MFD_CLOEXEC, RW_SHM_SIZE)?;
        let reply_fd = create_memfd(b"rvisor-systrap-reply\0", sys::MFD_CLOEXEC, MM_REPLY_SIZE)?;
        let mm_req = SharedMapping::new(&mm_req_fd, MM_REQ_SIZE)?;
        let rw_shm = SharedMapping::new(&rw_shm_fd, RW_SHM_SIZE)?;
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        let mm_req_ptr = mm_req.addr as *mut MmReqPage;
        let proc_shm_ptr = rw_shm.addr as *mut ProcShm;
        let vcpu_shm_ptr = (rw_shm.addr + PROC_SHM_SIZE) as *mut VcpuShm;
        let (parent_sock, child_sock) = create_socketpair()?;

        // Read-only file description for `mm_req_fd` so the stub's mapping has
        // `VM_MAYWRITE` cleared at the kernel level (fails closed if unavailable).
        let mm_req_ro = open_readonly_memfd(mm_req_fd.as_raw_fd())?;

        let spin_tsc = ns_to_tsc(config.spin_ns);
        let (lifeline_tv_sec, lifeline_tv_nsec) = ns_to_timespec(config.handover_lifeline_ns);
        let has_fsgsbase = has_kernel_fsgsbase();
        // The patched entry identifies its thread through `rdgsbase`.
        let ut_on = has_fsgsbase && config.patch_threshold != 0;

        // SAFETY: Fresh zero-filled pages, uniquely accessed by the warden before `clone`.
        unsafe {
            raw_atomic(&raw const (*mm_req_ptr).mm_seq).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).has_fsgsbase, u32::from(has_fsgsbase));
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).ut_on, u32::from(ut_on));
            let xs = host_xsave();
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).has_xsave, u32::from(xs.has_header()));
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mxcsr_mask, host_mxcsr_mask());
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_size, xs.size as u32);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_user_mask, xs.user_mask);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_guest_mask, xs.guest_mask);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_ranges, xs.guest_ranges());
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).spin_tsc, spin_tsc);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_sec, lifeline_tv_sec);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_nsec, lifeline_tv_nsec);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).stub_pid, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).boot_sigmask, ONLY_BOOT_UNMASKED);
            raw_atomic(&raw const (*proc_shm_ptr).proc_state)
                .store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*proc_shm_ptr).mm_ack_seq)
                .store(MM_ACK_BOOTING, Ordering::Relaxed);
            // Initialize slot 0's `VcpuShm` before spawning so there is zero race with
            // slot 0 waking on `BOOT_SIG`.
            raw_atomic(&raw const (*vcpu_shm_ptr).state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*vcpu_shm_ptr).stub_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*vcpu_shm_ptr).warden_sleeping).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*vcpu_shm_ptr).stub_err, 0);
        }
        init_mm_bpf_template(proc_shm_ptr, has_fsgsbase);

        let pid = spawner.spawn_stub(
            code_fd.as_raw_fd(),
            mm_req_ro.as_raw_fd(),
            rw_shm_fd.as_raw_fd(),
            reply_fd.as_raw_fd(),
            parent_sock.as_raw_fd(),
            child_sock.as_raw_fd(),
            config.handover_lifeline_ns > 0,
        )?;
        drop(child_sock);
        drop(mm_req_ro);

        // Open `pidfd` immediately while `pid` is owned by us and unreaped.
        let pidfd = try_pidfd_open(pid);
        // Record `stub_pid` in stub-RO `MmReqPage` for Green's passive import cross-check.
        // SAFETY: `mm_req_ptr` is mapped and uniquely written by the warden.
        unsafe {
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).stub_pid, pid as u32);
        }

        let mut stub = Self {
            pid,
            space,
            is_child: true,
            handover_state: AtomicU8::new(HANDOVER_IDLE),
            lifeline_ns: config.handover_lifeline_ns,
            ut: ut_on.then(|| Mutex::new(Usertrap::default())),
            ut_threshold: config.patch_threshold,
            ut_index,
            stub_base: 0,
            pidfd,
            reap_lock: Mutex::new(false),
            spin_tsc,
            spin_adaptive: config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            mm_req_ptr,
            proc_shm_ptr,
            vcpu_shm_ptr,
            mm_lock: Mutex::new(MmInner {
                mm_seq: 0,
                vcpu_bpf_initialized: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
                stub_gone: false,
            }),
            slot0_init_lock: Mutex::new(()),
            thread_slots: (0..MAX_VCPU_THREADS).map(|_| OnceLock::new()).collect(),
            threads: AtomicU32::new(0),
            pool: Mutex::new(ThreadPool { creating: false }),
            pool_cv: Condvar::new(),
            waiters: AtomicUsize::new(0),
            _mm_req: mm_req,
            _rw_shm: rw_shm,
            _mm_reply: mm_reply,
            _reply_fd: reply_fd,
            _mm_req_fd: mm_req_fd,
            _rw_shm_fd: rw_shm_fd,
        };

        // Thread 0 replies 0 on the reply memfd once its MM filter is installed and slot 0
        // has been cloned.
        match stub.wait_mm_reply() {
            Ok(0) => {}
            Ok(254) => {
                stub.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
            Ok(errno) => {
                stub.terminate_and_reap();
                return Err(errno_to_platform_error(i32::from(errno)));
            }
            Err(e) => {
                stub.terminate_and_reap();
                return Err(e);
            }
        }

        // No guest code has run yet, so `stub_base` and `mm_ret` (slot 0's tid from
        // Thread 0's bootstrap `clone`) in ProcShm are still trustworthy.
        // SAFETY: Thread 0 wrote `stub_base` and `mm_ret` before `pwrite64`ing its reply byte.
        let (stub_base, cloned_tid) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*stub.proc_shm_ptr).stub_base),
                core::ptr::read_volatile(&raw const (*stub.proc_shm_ptr).mm_ret),
            )
        };
        if !X86_64_LAYOUT
            .stub_reserved
            .contains_range(stub_base, STUB_REGION_SIZE)
            || !stub_base.is_multiple_of(STUB_BASE_STEP)
        {
            stub.terminate_and_reap();
            return Err(PlatformError::InvalidAddress);
        }
        let Some(slot0_tid) = i32::try_from(cloned_tid).ok().filter(|&t| t > 0) else {
            stub.terminate_and_reap();
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        };
        stub.stub_base = stub_base;

        // SAFETY: The RO page is warden-writable; no guest code has run yet.
        // `vcpu_bpf_*` is lazily populated on the first slot 1+ `create_thread` call;
        // slot 0 installs its standalone vCPU filter after self-queuing `BOOT_SIG` in
        // parallel with Thread 0's bootstrap.
        unsafe {
            core::ptr::write_volatile(
                &raw mut (*stub.mm_req_ptr).ut_shm_base,
                stub_base + VCPU_SHM_OFFSET,
            );
        }

        let slot0 = StubThread {
            slot: 0,
            tid: slot0_tid,
            shm: stub.vcpu_shm(0),
            busy: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            fp_owner: AtomicU32::new(0),
            sigsys_exits: AtomicU64::new(0),
            patched_exits: AtomicU64::new(0),
            ud_exits: AtomicU64::new(0),
            backoff: SpinBackoff::default(),
        };
        stub.publish_thread(slot0);
        Ok(stub)
    }

    /// Wait until pipelined slot 0 has installed its vCPU seccomp filter and published
    /// `STATE_STUB_READY`. Lock-free on the hot path once ready.
    fn ensure_slot0_ready(&self) -> Result<(), PlatformError> {
        let Some(t0) = self.thread(0) else {
            return Ok(());
        };
        if t0.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self
            .slot0_init_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if t0.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        match self.wait_for_thread_state(t0, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS)) {
            Ok(()) => {
                t0.ready.store(true, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                self.terminate_and_reap();
                Err(e)
            }
        }
    }

    fn lock_pool(&self) -> std::sync::MutexGuard<'_, ThreadPool> {
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn vcpu_shm(&self, slot: u32) -> *mut VcpuShm {
        debug_assert!(u64::from(slot) < MAX_VCPU_THREADS);
        self.vcpu_shm_ptr.wrapping_add(slot as usize)
    }

    /// Clone the vCPU thread for `slot` (`slot >= 1`) and wait until it parks in its command loop.
    ///
    /// Callers guarantee exclusivity (`ThreadPool::creating`).
    ///
    /// Waits for pipelined slot 0 first (`ensure_slot0_ready`) so slot 0 has already consumed
    /// its process-directed `BOOT_SIG` and re-blocked `BOOT_SIG` before a second `BOOT_SIG`
    /// is sent. Once guest code may have run in the stub (`guest_may_have_run`), nothing in
    /// its RW memory proves anything, so the thread id and the thread's vCPU filter are read
    /// from `/proc`.
    fn create_thread(
        &self,
        slot: u32,
        guest_may_have_run: bool,
    ) -> Result<StubThread, PlatformError> {
        if slot > 0 {
            self.ensure_slot0_ready()?;
        }
        let shm = self.vcpu_shm(slot);
        let thread = StubThread {
            slot,
            tid: 0,
            shm,
            busy: AtomicBool::new(false),
            ready: AtomicBool::new(true),
            fp_owner: AtomicU32::new(0),
            sigsys_exits: AtomicU64::new(0),
            patched_exits: AtomicU64::new(0),
            ud_exits: AtomicU64::new(0),
            backoff: SpinBackoff::default(),
        };
        thread.state().store(STATE_BOOTING, Ordering::Relaxed);
        thread.stub_sleeping().store(0, Ordering::Relaxed);
        thread.warden_sleeping().store(0, Ordering::Relaxed);
        // SAFETY: Slot `slot` has no thread yet; raw volatile write into our mapping.
        unsafe { core::ptr::write_volatile(&raw mut (*shm).stub_err, 0) };

        let before = if guest_may_have_run {
            list_tids(self.pid)?
        } else {
            Vec::new()
        };
        let slot_base = self.stub_base + ALTSTACK_OFFSET + u64::from(slot) * ALTSTACK_STRIDE;
        let cloned_tid = {
            let mut mm = self
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Guard page at the bottom of the slot, so no signal frame can ever spill into
            // the slot below (whose `rsp` would then name the wrong thread).
            self.mm_rpc_locked(
                &mut mm,
                CMD_MPROTECT,
                [slot_base, ALTSTACK_GUARD, 0, 0, 0, 0],
                None,
            )?;
            // Lazily populate `vcpu_bpf_*` in the RO page on the first slot 1+ clone.
            if !mm.vcpu_bpf_initialized {
                let (_, _, vcpu_start, code_end) = stub_section_offsets();
                let (filters, len) =
                    build_vcpu_bpf(self.stub_base, vcpu_start as u32, code_end as u32);
                let fprog = SockFprog {
                    len,
                    _pad: [0; 3],
                    filter: self.stub_base
                        + MM_REQ_OFFSET
                        + offset_of!(MmReqPage, vcpu_bpf_filters) as u64,
                };
                // SAFETY: `mm_lock` serialises RO-page writes; no slot 1+ thread exists yet.
                unsafe {
                    core::ptr::write_volatile(
                        &raw mut (*self.mm_req_ptr).vcpu_bpf_filters,
                        filters,
                    );
                    core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).vcpu_bpf_fprog, fprog);
                }
                mm.vcpu_bpf_initialized = true;
            }
            // SAFETY: `mm_lock` serialises RO-page writes; the previous child has consumed
            // `clone_ss` (its creation waited until the kernel reported its vCPU filter).
            unsafe {
                core::ptr::write_volatile(
                    &raw mut (*self.mm_req_ptr).clone_ss,
                    StackT {
                        ss_sp: slot_base + ALTSTACK_GUARD,
                        ss_flags: 0,
                        _pad: 0,
                        ss_size: ALTSTACK_STRIDE - ALTSTACK_GUARD,
                    },
                );
            }
            self.mm_rpc_locked(
                &mut mm,
                CMD_CLONE_VCPU,
                [slot_base + ALTSTACK_STRIDE, 0, 0, 0, 0, 0],
                None,
            )?;
            // SAFETY: Raw volatile read from our mapping, still under `mm_lock`.
            unsafe { core::ptr::read_volatile(&raw const (*self.proc_shm_ptr).mm_ret) }
        };
        let tid = if guest_may_have_run {
            let mut fresh = list_tids(self.pid)?
                .into_iter()
                .filter(|t| !before.contains(t));
            match (fresh.next(), fresh.next()) {
                (Some(tid), None) => Some(tid),
                _ => None,
            }
        } else {
            i32::try_from(cloned_tid).ok().filter(|&t| t > 0)
        };
        let Some(tid) = tid else {
            self.terminate_and_reap();
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        };
        // Every other thread blocks BOOT_SIG, so the kernel delivers it to the new thread
        // as soon as it reaches `rt_sigsuspend`.
        self.send_signal(BOOT_SIG)
            .map_err(errno_to_platform_error)?;
        // The slot page is guest-writable, so `STATE_STUB_READY` alone proves nothing: wait
        // until the kernel reports the thread's second filter, which it installs only after
        // `sigaltstack` consumed `clone_ss`.
        if guest_may_have_run && let Err(e) = self.wait_for_vcpu_filter(tid) {
            self.terminate_and_reap();
            return Err(e);
        }
        self.wait_for_thread_state(&thread, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS))?;
        Ok(StubThread { tid, ..thread })
    }

    /// Wait until `/proc/<pid>/task/<tid>/status` shows two seccomp filters (MM-thread
    /// filter + vCPU filter). Kernels without `Seccomp_filters` (< 5.9) are accepted as is.
    fn wait_for_vcpu_filter(&self, tid: i32) -> Result<(), PlatformError> {
        let path = format!("/proc/{}/task/{tid}/status", self.pid);
        let start = monotonic_nanos();
        loop {
            let status = std::fs::read_to_string(&path).map_err(|e| {
                PlatformError::Backend(e.raw_os_error().unwrap_or(Errno::EIO.raw()))
            })?;
            match status
                .lines()
                .find_map(|l| l.strip_prefix("Seccomp_filters:"))
                .map(|v| v.trim().parse::<u32>())
            {
                None | Some(Ok(2)) => return Ok(()),
                Some(Ok(n)) if n < 2 => {}
                _ => return Err(PlatformError::Backend(Errno::EIO.raw())),
            }
            if monotonic_nanos().saturating_sub(start) >= INTERNAL_RPC_TIMEOUT_NS {
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
    }

    /// Make a created thread visible to leases (`slot == threads`, creation is exclusive).
    fn publish_thread(&self, thread: StubThread) {
        let slot = thread.slot;
        let _ = self.thread_slots[slot as usize].set(thread);
        self.threads.store(slot + 1, Ordering::Release);
    }

    fn thread(&self, slot: u32) -> Option<&StubThread> {
        if slot < self.threads.load(Ordering::Acquire) {
            self.thread_slots[slot as usize].get()
        } else {
            None
        }
    }

    fn created_threads(&self) -> impl Iterator<Item = &StubThread> {
        (0..self.threads.load(Ordering::Acquire)).filter_map(|s| self.thread(s))
    }

    fn try_lease(&self, thread: &StubThread) -> Option<ThreadLease<'_>> {
        let t = self.thread(thread.slot)?;
        t.busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
            .ok()?;
        Some(ThreadLease {
            stub: self,
            thread: t,
        })
    }

    fn wake_waiters(&self) {
        if self.waiters.load(Ordering::SeqCst) != 0 {
            let _pool = self.lock_pool();
            self.pool_cv.notify_all();
        }
    }

    /// Lease a vCPU thread for `run(vcpu)`. Preference: the thread already holding
    /// `vcpu`'s FP state (lock-free), an idle unowned thread, a new thread, an idle thread
    /// owned by another vCPU. Returns `Ok(None)` if a kick arrives while waiting.
    fn lease_for_run(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
    ) -> Result<Option<ThreadLease<'_>>, PlatformError> {
        // `run` consumed any pending kick just before; re-check only after waiting.
        let mut waited = false;
        loop {
            if waited && vcpu_state.take_pending_kick() {
                return Ok(None);
            }
            waited = true;
            let own = if vcpu_state.live_space.load(Ordering::Acquire) == space.0 {
                let slot = vcpu_state.live_slot.load(Ordering::Relaxed);
                self.thread(slot).filter(|t| t.owner() == Some(vcpu))
            } else {
                None
            };
            if let Some(t) = own
                && let Some(lease) = self.try_lease(t)
            {
                if self.is_fenced() {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                if !lease.thread.ready.load(Ordering::Acquire) {
                    self.ensure_slot0_ready()?;
                }
                return Ok(Some(lease));
            }

            let mut pool = self.lock_pool();
            if self.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            self.waiters.fetch_add(1, Ordering::SeqCst);
            let step = self.pick_for_run(vcpu, own.is_some(), &pool);
            if let PoolStep::Create(_) = step {
                pool.creating = true;
            }
            match step {
                PoolStep::Leased(lease) => {
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(pool);
                    if self.is_fenced() {
                        return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                    }
                    if !lease.thread.ready.load(Ordering::Acquire) {
                        self.ensure_slot0_ready()?;
                    }
                    return Ok(Some(lease));
                }
                PoolStep::Create(slot) => {
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(pool);
                    let created = self.create_thread(slot, true);
                    let lease = created.map(|t| {
                        t.busy.store(true, Ordering::SeqCst);
                        self.publish_thread(t);
                        ThreadLease {
                            stub: self,
                            thread: self.thread(slot).expect("published thread"),
                        }
                    });
                    self.lock_pool().creating = false;
                    self.wake_waiters();
                    return lease.map(Some);
                }
                PoolStep::Wait => {
                    let pool = self
                        .pool_cv
                        .wait_timeout(pool, POOL_WAIT)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(pool);
                }
            }
        }
    }

    fn pick_for_run(&self, vcpu: VcpuId, own_busy: bool, pool: &ThreadPool) -> PoolStep<'_> {
        // The thread holding this vCPU's FP state was busy a moment ago: wait for it (or
        // for whoever leased it to move the FP state out) rather than copy FP state.
        if own_busy && let Some(t) = self.created_threads().find(|t| t.owner() == Some(vcpu)) {
            return match self.try_lease(t) {
                Some(lease) => PoolStep::Leased(lease),
                None => PoolStep::Wait,
            };
        }
        for t in self.created_threads().filter(|t| t.owner().is_none()) {
            if let Some(lease) = self.try_lease(t) {
                return PoolStep::Leased(lease);
            }
        }
        if pool.creating {
            return PoolStep::Wait;
        }
        let count = self.threads.load(Ordering::Acquire);
        if u64::from(count) < MAX_VCPU_THREADS {
            return PoolStep::Create(count);
        }
        self.created_threads()
            .find_map(|t| self.try_lease(t))
            .map_or(PoolStep::Wait, PoolStep::Leased)
    }

    /// Lease `slot` once idle, as long as it still holds `vcpu`'s FP state.
    fn lease_if_owner(&self, slot: u32, vcpu: VcpuId, block: bool) -> Option<ThreadLease<'_>> {
        loop {
            let t = self.thread(slot)?;
            if t.owner() != Some(vcpu) {
                return None;
            }
            if let Some(lease) = self.try_lease(t) {
                return (t.owner() == Some(vcpu)).then_some(lease);
            }
            if !block {
                return None;
            }
            let pool = self.lock_pool();
            self.waiters.fetch_add(1, Ordering::SeqCst);
            if t.busy.load(Ordering::SeqCst) && t.owner() == Some(vcpu) {
                let pool = self
                    .pool_cv
                    .wait_timeout(pool, POOL_WAIT)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(pool);
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn set_fp_owner(&self, t: &StubThread, owner: Option<VcpuId>) {
        t.fp_owner
            .store(owner.map_or(0, |v| v.0), Ordering::Release);
        self.wake_waiters();
    }

    fn clear_fp_owner_if(&self, slot: u32, vcpu: VcpuId) {
        if let Some(t) = self.thread(slot) {
            let _ = t
                .fp_owner
                .compare_exchange(vcpu.0, 0, Ordering::AcqRel, Ordering::Relaxed);
            self.wake_waiters();
        }
    }

    #[inline]
    fn mm_req_seq(&self) -> &AtomicU32 {
        // SAFETY: `mm_req_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&MmReqPage`.
        unsafe { raw_atomic(&raw const (*self.mm_req_ptr).mm_seq) }
    }

    #[inline]
    fn proc_state(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).proc_state) }
    }

    #[inline]
    fn shm_mm_warden_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_warden_sleeping) }
    }

    /// First word of the warden's mapping of the reply memfd (byte 0 = reply).
    #[inline]
    fn mm_reply(&self) -> &AtomicU32 {
        // SAFETY: `_mm_reply` maps at least 4 page-aligned bytes for `self`'s lifetime.
        unsafe { raw_atomic(self._mm_reply.addr as *const AtomicU32) }
    }

    #[inline]
    fn shm_mm_ack_seq(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_ack_seq) }
    }

    #[inline]
    fn shm_mm_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_sleeping) }
    }

    fn shm_mm_spin_hint(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_spin_hint) }
    }

    fn proc_dead(&self) -> bool {
        self.proc_state().load(Ordering::Acquire) == STATE_STUB_DEAD
    }

    /// Publish `STATE_WARDEN_CMD` (SeqCst) and wake the vCPU thread only if sleeping.
    #[inline]
    fn signal_cmd(&self, t: &StubThread) {
        let state = t.state();
        t.spin_hint()
            .store(self.peer_spins(&t.backoff), Ordering::Relaxed);
        state.store(STATE_WARDEN_CMD, Ordering::SeqCst);
        if t.stub_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(state, 1);
        }
    }

    /// Publish `next_seq` in RO `MmReqPage::mm_seq` (SeqCst) and wake MM thread only if sleeping.
    #[inline]
    fn signal_mm_to_stub(&self, next_seq: u32) {
        let seq = self.mm_req_seq();
        self.shm_mm_spin_hint()
            .store(self.peer_spins(&self.mm_backoff), Ordering::Relaxed);
        seq.store(next_seq, Ordering::SeqCst);
        if self.shm_mm_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(seq, 1);
        }
    }

    /// `spin_hint` value for the stub wait that mirrors the warden waiter `backoff`.
    fn peer_spins(&self, backoff: &SpinBackoff) -> u32 {
        u32::from(!self.spin_adaptive || backoff.peer_spins(self.spin_tsc))
    }

    /// Spin for up to `spin_tsc` until `done()`, unless `backoff` skips this wait.
    /// Only warden memory decides whether and how long the warden spins.
    fn spin_until(&self, backoff: &SpinBackoff, mut done: impl FnMut() -> bool) {
        if self.spin_tsc == 0 || !backoff.try_spin() {
            return;
        }
        let deadline = rdtsc().wrapping_add(self.spin_tsc);
        loop {
            for _ in 0..16 {
                core::hint::spin_loop();
                if done() {
                    backoff.hit();
                    return;
                }
            }
            if rdtsc().wrapping_sub(deadline) < (1u64 << 63) {
                break;
            }
        }
        if self.spin_adaptive {
            backoff.miss();
        }
    }

    /// Wait (unbounded, until guest traps/kicks or stub dies) for `t` to publish `STATE_STUB_EXIT`.
    fn wait_for_guest_exit(&self, t: &StubThread) -> Result<(), PlatformError> {
        let r = self.wait_for_thread_state(t, STATE_STUB_EXIT, None);
        if self.spin_adaptive {
            t.backoff.done();
        }
        r
    }

    /// Bounded internal RPC wait for `t` to publish `STATE_STUB_READY`.
    fn wait_for_stub_ready(&self, t: &StubThread) -> Result<(), PlatformError> {
        let r = self.wait_for_thread_state(t, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS));
        if self.spin_adaptive {
            t.backoff.done();
        }
        r
    }

    /// Wait for vCPU thread `t` to set its `state` to `expected` (spin-before-futex).
    ///
    /// - On `STATE_STUB_DEAD` (including a forged one), kills and reaps the stub.
    /// - On each 50 ms `ETIMEDOUT`, re-issues `FUTEX_WAKE` if `state == STATE_WARDEN_CMD`,
    ///   defeating hostile guest clearing of `stub_sleeping`, and polls for stub exit.
    /// - Enforces `max_wait_ns` when given; on expiry kills and reaps fail-closed (`EIO`).
    fn wait_for_thread_state(
        &self,
        t: &StubThread,
        expected: u32,
        max_wait_ns: Option<u64>,
    ) -> Result<(), PlatformError> {
        let state = t.state();
        let warden_sleeping = t.warden_sleeping();

        let cur = state.load(Ordering::Acquire);
        if cur == expected {
            return Ok(());
        }
        if cur == STATE_STUB_DEAD {
            return Err(self.fail_dead(t));
        }

        self.spin_until(&t.backoff, || {
            let s = state.load(Ordering::Acquire);
            s == expected || s == STATE_STUB_DEAD
        });

        let wait_start_ns = max_wait_ns.map(|_| monotonic_nanos());
        loop {
            let s = state.load(Ordering::Acquire);
            if s == expected {
                return Ok(());
            }
            if s == STATE_STUB_DEAD {
                return Err(self.fail_dead(t));
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let s2 = state.load(Ordering::SeqCst);
            if s2 == expected {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if s2 == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                return Err(self.fail_dead(t));
            }

            let err = futex_wait_timeout(state, s2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            let s3 = state.load(Ordering::Acquire);
            if s3 == expected {
                return Ok(());
            }
            if s3 == STATE_STUB_DEAD || self.proc_dead() {
                return Err(self.fail_dead(t));
            }

            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if s3 == STATE_WARDEN_CMD {
                    futex_wake_shared(state, 1);
                }
            }

            if let (Some(limit_ns), Some(start_ns)) = (max_wait_ns, wait_start_ns)
                && monotonic_nanos().saturating_sub(start_ns) >= limit_ns
            {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Wait for Thread 0's reply byte for request `expected_seq` and return its status.
    ///
    /// Only Thread 0 can write the reply memfd (the stub never maps it, and `pwrite64` is
    /// allowed only from the MM window, which vCPU threads cannot use), and the byte comes
    /// from sealed code, so a guest can neither complete an RPC early nor forge its result.
    /// The RW `mm_ack_seq` / `mm_warden_sleeping` only drive spinning and futex wakeups.
    /// - On every 50 ms `ETIMEDOUT` or `EINTR`, re-issues `FUTEX_WAKE` on `mm_req.mm_seq`,
    ///   defeating hostile clearing of `mm_sleeping` (B1), and checks for stub exit.
    /// - Enforces [`INTERNAL_RPC_TIMEOUT_NS`]; on expiry kills and reaps fail-closed (B2).
    fn wait_mm_reply(&self) -> Result<u8, PlatformError> {
        let reply = self.mm_reply();
        let done = || match reply.load(Ordering::Acquire) & 0xff {
            0 => None,
            b => Some((b - 1) as u8),
        };
        if let Some(status) = done() {
            return Ok(status);
        }
        if self.proc_dead() {
            return Err(self.fail_proc_dead());
        }

        self.spin_until(&self.mm_backoff, || done().is_some());

        let ack = self.shm_mm_ack_seq();
        let warden_sleeping = self.shm_mm_warden_sleeping();
        let wait_start_ns = monotonic_nanos();
        loop {
            if let Some(status) = done() {
                return Ok(status);
            }
            if self.proc_dead() {
                return Err(self.fail_proc_dead());
            }
            warden_sleeping.store(1, Ordering::SeqCst);
            let hint = ack.load(Ordering::SeqCst);
            if let Some(status) = done() {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(status);
            }
            let err = futex_wait_timeout(ack, hint, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);
            if let Some(status) = done() {
                return Ok(status);
            }
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                futex_wake_shared(self.mm_req_seq(), 1);
            }
            if monotonic_nanos().saturating_sub(wait_start_ns) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Kill and reap after `t` (or a hostile guest) published `STATE_STUB_DEAD`.
    fn fail_dead(&self, t: &StubThread) -> PlatformError {
        // SAFETY: Raw volatile read of an untrusted `i64` from our mapping.
        let code = unsafe { core::ptr::read_volatile(&raw const (*t.shm).stub_err) };
        self.terminate_and_reap();
        decode_stub_dead_error(code)
    }

    fn fail_proc_dead(&self) -> PlatformError {
        // SAFETY: Raw volatile read of an untrusted `i64` from our mapping.
        let code = unsafe { core::ptr::read_volatile(&raw const (*self.proc_shm_ptr).stub_err) };
        self.terminate_and_reap();
        decode_stub_dead_error(code)
    }

    #[inline]
    fn is_fenced(&self) -> bool {
        self.handover_state.load(Ordering::Acquire) != HANDOVER_IDLE
    }

    #[inline]
    fn skips_teardown(&self) -> bool {
        matches!(
            self.handover_state.load(Ordering::Acquire),
            HANDOVER_COMMITTED | HANDOVER_STAGED
        )
    }

    /// Send a process-directed `sig` under `reap_lock` (using `pidfd_send_signal` when
    /// available) so a signal can never be delivered to a reaped or reused PID (B5).
    fn send_signal(&self, sig: i32) -> Result<(), i32> {
        let reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return Err(Errno::ESRCH.raw());
        }
        if let Some(ref pidfd) = self.pidfd {
            pidfd_send_signal(pidfd.as_raw_fd(), sig)
        } else if self.is_child {
            sys::kill(self.pid, sig)
        } else {
            Err(Errno::ESRCH.raw())
        }
    }

    /// Send `sig` to vCPU thread `tid` only, under `reap_lock`.
    /// On adopted stubs (`!is_child`), verifies `pidfd` is still alive (`POLLIN == 0`)
    /// before calling `tgkill` so it can never signal a reused PID.
    fn send_thread_signal(&self, tid: i32, sig: i32) -> Result<(), i32> {
        let reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return Err(Errno::ESRCH.raw());
        }
        if !self.is_child && self.pidfd.as_ref().is_none_or(pidfd_exited) {
            return Err(Errno::ESRCH.raw());
        }
        sys::tgkill(self.pid, tid, sig)
    }

    fn reaped(&self) -> bool {
        *self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Non-blocking check whether the stub has exited; reaps under `reap_lock` when `is_child`,
    /// or polls `pidfd` (`POLLIN`) when adopted (`!is_child`, where `wait4` would return `ECHILD`).
    fn poll_stub_exited(&self) -> bool {
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return true;
        }
        if !self.is_child {
            let exited = self.pidfd.as_ref().is_none_or(pidfd_exited);
            if exited {
                *reaped = true;
            }
            return exited;
        }
        match sys::wait4(self.pid, sys::WNOHANG) {
            Ok((rc, _)) if rc == self.pid => {
                *reaped = true;
                true
            }
            Err(e) if e == Errno::ECHILD.raw() => {
                *reaped = true;
                true
            }
            _ => false,
        }
    }

    fn write_resume_cmd(&self, t: &StubThread, regs: &UserRegs) {
        let eflags = eflags::sanitize_for_sigreturn(eflags::DEFAULT_USER_EFLAGS, regs.eflags);
        // SAFETY: Caller holds the lease on `t`, which is parked waiting for a command.
        // Writing each field directly avoids copying 216 bytes of `UserRegs` onto the stack.
        unsafe {
            let dst = &raw mut (*t.shm).regs;
            core::ptr::write_volatile(&raw mut (*dst).r15, regs.r15);
            core::ptr::write_volatile(&raw mut (*dst).r14, regs.r14);
            core::ptr::write_volatile(&raw mut (*dst).r13, regs.r13);
            core::ptr::write_volatile(&raw mut (*dst).r12, regs.r12);
            core::ptr::write_volatile(&raw mut (*dst).rbp, regs.rbp);
            core::ptr::write_volatile(&raw mut (*dst).rbx, regs.rbx);
            core::ptr::write_volatile(&raw mut (*dst).r11, regs.r11);
            core::ptr::write_volatile(&raw mut (*dst).r10, regs.r10);
            core::ptr::write_volatile(&raw mut (*dst).r9, regs.r9);
            core::ptr::write_volatile(&raw mut (*dst).r8, regs.r8);
            core::ptr::write_volatile(&raw mut (*dst).rax, regs.rax);
            core::ptr::write_volatile(&raw mut (*dst).rcx, regs.rcx);
            core::ptr::write_volatile(&raw mut (*dst).rdx, regs.rdx);
            core::ptr::write_volatile(&raw mut (*dst).rsi, regs.rsi);
            core::ptr::write_volatile(&raw mut (*dst).rdi, regs.rdi);
            core::ptr::write_volatile(&raw mut (*dst).orig_rax, regs.orig_rax);
            core::ptr::write_volatile(&raw mut (*dst).rip, regs.rip);
            core::ptr::write_volatile(&raw mut (*dst).cs, USER_CS);
            core::ptr::write_volatile(&raw mut (*dst).eflags, eflags);
            core::ptr::write_volatile(&raw mut (*dst).rsp, regs.rsp);
            core::ptr::write_volatile(&raw mut (*dst).ss, USER_DS);
            core::ptr::write_volatile(&raw mut (*dst).fs_base, regs.fs_base);
            core::ptr::write_volatile(&raw mut (*dst).gs_base, regs.gs_base);
            core::ptr::write_volatile(&raw mut (*dst).ds, USER_DS);
            core::ptr::write_volatile(&raw mut (*dst).es, USER_DS);
            core::ptr::write_volatile(&raw mut (*dst).fs, regs.fs);
            core::ptr::write_volatile(&raw mut (*dst).gs, regs.gs);
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_RESUME);
        }
    }

    fn read_exit_state(
        &self,
        t: &StubThread,
        regs: &mut UserRegs,
    ) -> (u32, i32, i32, u64, u64, u64) {
        // SAFETY: `t` published `STATE_STUB_EXIT` after writing `regs` and `sig_*`; raw
        // volatile reads directly into `regs` avoid forming shared references over IPC memory
        // and eliminate a 216-byte stack copy.
        unsafe {
            let src = &raw const (*t.shm).regs;
            regs.r15 = core::ptr::read_volatile(&raw const (*src).r15);
            regs.r14 = core::ptr::read_volatile(&raw const (*src).r14);
            regs.r13 = core::ptr::read_volatile(&raw const (*src).r13);
            regs.r12 = core::ptr::read_volatile(&raw const (*src).r12);
            regs.rbp = core::ptr::read_volatile(&raw const (*src).rbp);
            regs.rbx = core::ptr::read_volatile(&raw const (*src).rbx);
            regs.r11 = core::ptr::read_volatile(&raw const (*src).r11);
            regs.r10 = core::ptr::read_volatile(&raw const (*src).r10);
            regs.r9 = core::ptr::read_volatile(&raw const (*src).r9);
            regs.r8 = core::ptr::read_volatile(&raw const (*src).r8);
            regs.rax = core::ptr::read_volatile(&raw const (*src).rax);
            regs.rcx = core::ptr::read_volatile(&raw const (*src).rcx);
            regs.rdx = core::ptr::read_volatile(&raw const (*src).rdx);
            regs.rsi = core::ptr::read_volatile(&raw const (*src).rsi);
            regs.rdi = core::ptr::read_volatile(&raw const (*src).rdi);
            regs.orig_rax = core::ptr::read_volatile(&raw const (*src).orig_rax);
            regs.rip = core::ptr::read_volatile(&raw const (*src).rip);
            regs.cs = core::ptr::read_volatile(&raw const (*src).cs);
            regs.eflags = core::ptr::read_volatile(&raw const (*src).eflags);
            regs.rsp = core::ptr::read_volatile(&raw const (*src).rsp);
            regs.ss = core::ptr::read_volatile(&raw const (*src).ss);
            regs.fs_base = core::ptr::read_volatile(&raw const (*src).fs_base);
            regs.gs_base = core::ptr::read_volatile(&raw const (*src).gs_base);
            regs.ds = core::ptr::read_volatile(&raw const (*src).ds);
            regs.es = core::ptr::read_volatile(&raw const (*src).es);
            regs.fs = core::ptr::read_volatile(&raw const (*src).fs);
            regs.gs = core::ptr::read_volatile(&raw const (*src).gs);
            (
                core::ptr::read_volatile(&raw const (*t.shm).sig_exit_kind),
                core::ptr::read_volatile(&raw const (*t.shm).sig_signo),
                core::ptr::read_volatile(&raw const (*t.shm).sig_code),
                core::ptr::read_volatile(&raw const (*t.shm).sig_addr),
                core::ptr::read_volatile(&raw const (*t.shm).sig_err),
                core::ptr::read_volatile(&raw const (*t.shm).sig_trapno),
            )
        }
    }

    /// Submit one MM RPC to Thread 0 and wait for its reply byte.
    fn mm_rpc_locked(
        &self,
        guard: &mut MmInner,
        cmd: u32,
        args: [u64; 6],
        fd: Option<i32>,
    ) -> Result<(), PlatformError> {
        if guard.stub_gone {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }
        let prev_seq = guard.mm_seq;
        let next_seq = prev_seq.wrapping_add(1);
        // `mm_ack_seq` is only a spin hint (a guest can forge it); reset it anyway so an
        // honest stub's previous ack never shortens this spin.
        self.shm_mm_ack_seq().store(prev_seq, Ordering::Relaxed);
        // SAFETY: Caller holds `mm_lock`, and Thread 0 replied to the previous request, so
        // it is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_cmd, cmd);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg0, args[0]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg1, args[1]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg2, args[2]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg3, args[3]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg4, args[4]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg5, args[5]);
        }
        if let Some(fd) = fd {
            send_fd_over_socket(self.parent_sock.as_raw_fd(), fd)?;
        }
        guard.mm_seq = next_seq;
        self.mm_reply().store(0, Ordering::SeqCst);
        self.signal_mm_to_stub(next_seq);
        let reply = self.wait_mm_reply();
        if self.spin_adaptive {
            self.mm_backoff.done();
        }
        let status = match reply {
            Ok(status) => status,
            Err(err) => {
                // A wait that fails has found the stub gone or ended it, unless the stub is
                // not this warden's to end (handed over or staged).
                guard.stub_gone = self.reaped();
                return Err(err);
            }
        };
        match status {
            0 => Ok(()),
            254 if matches!(cmd, CMD_MMAP | CMD_MMAP_INSTALL | CMD_MMAP_FD) => {
                Err(PlatformError::InvalidAddress)
            }
            254 => Err(PlatformError::Backend(Errno::EIO.raw())),
            errno => Err(errno_to_platform_error(i32::from(errno))),
        }
    }

    fn lock_mm(&self) -> std::sync::MutexGuard<'_, MmInner> {
        self.mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Map `req`. When the backing has a registry fd guard, its fd is sent to the stub once
    /// and kept at a warden-chosen fd number; later maps of that backing skip
    /// `sendmsg`/`recvmsg`/`close` entirely.
    fn rpc_mmap(
        &self,
        req: StubMmapArgs,
        cache_key: Option<(RegionId, &Arc<OwnedFd>)>,
    ) -> Result<(), PlatformError> {
        let mut mm = self.lock_mm();
        let args = |cache_fd: u64| [req.addr, req.len, req.prot, req.flags, req.offset, cache_fd];
        match cache_key {
            None => self.mm_rpc_locked(&mut mm, CMD_MMAP, args(0), Some(req.fd)),
            Some((region, guard)) => {
                let hit = mm.fd_cache.iter().position(|e| {
                    e.as_ref().is_some_and(|c| {
                        c.region == region && c.fd.upgrade().is_some_and(|a| Arc::ptr_eq(&a, guard))
                    })
                });
                match hit {
                    Some(i) => self.mm_rpc_locked(
                        &mut mm,
                        CMD_MMAP_FD,
                        args(FD_CACHE_BASE + i as u64),
                        None,
                    ),
                    None => {
                        let i = self.evict_fd_cache_locked(&mut mm)?;
                        self.mm_rpc_locked(
                            &mut mm,
                            CMD_MMAP_INSTALL,
                            args(FD_CACHE_BASE + i as u64),
                            Some(req.fd),
                        )?;
                        mm.fd_cache[i] = Some(CachedFd {
                            region,
                            fd: Arc::downgrade(guard),
                        });
                        Ok(())
                    }
                }
            }
        }
    }

    /// Close cached fds whose backing is gone (so the stub stops pinning it) and return
    /// a free slot, evicting round-robin when all are live. `CMD_MMAP_INSTALL`'s `dup3`
    /// replaces an evicted live fd atomically.
    fn evict_fd_cache_locked(&self, mm: &mut MmInner) -> Result<usize, PlatformError> {
        self.close_dead_fds_locked(mm)?;
        let slot = match mm.fd_cache.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let i = mm.next_victim;
                mm.next_victim = (i + 1) % FD_CACHE_SLOTS;
                i
            }
        };
        mm.fd_cache[slot] = None;
        Ok(slot)
    }

    /// Close cached fds whose registry backing has been released.
    fn close_dead_fds_locked(&self, mm: &mut MmInner) -> Result<(), PlatformError> {
        for i in 0..FD_CACHE_SLOTS {
            if mm.fd_cache[i]
                .as_ref()
                .is_some_and(|c| c.fd.strong_count() == 0)
            {
                mm.fd_cache[i] = None;
                self.mm_rpc_locked(
                    mm,
                    CMD_CLOSE,
                    [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                    None,
                )?;
            }
        }
        Ok(())
    }

    /// Sends `cmd` over `[addr, addr + len)` piece by piece ([`mm_range_pieces`]), so that each
    /// reply stays inside [`INTERNAL_RPC_TIMEOUT_NS`] however much the range holds.
    ///
    /// An error the stub answers the first piece with is returned with the stub alive, as one
    /// RPC leaves it. An error on a later piece ends the stub: the range is then applied in
    /// part, which no caller accounts for.
    fn mm_range_rpc_locked(
        &self,
        mm: &mut MmInner,
        cmd: u32,
        addr: u64,
        len: u64,
        arg: u64,
    ) -> Result<(), PlatformError> {
        for (at, piece) in mm_range_pieces(addr, len) {
            if let Err(err) = self.mm_rpc_locked(mm, cmd, [at, piece, arg, 0, 0, 0], None) {
                if at != addr {
                    self.terminate_and_reap();
                    mm.stub_gone = self.reaped();
                }
                return Err(err);
            }
        }
        Ok(())
    }

    fn rpc_mprotect(&self, addr: u64, len: u64, prot: u64) -> Result<(), PlatformError> {
        let mut mm = self.lock_mm();
        self.mm_range_rpc_locked(&mut mm, CMD_MPROTECT, addr, len, prot)
    }

    fn rpc_munmap(&self, addr: u64, len: u64) -> Result<(), PlatformError> {
        let mut mm = self.lock_mm();
        self.mm_range_rpc_locked(&mut mm, CMD_MUNMAP, addr, len, 0)?;
        // Backings are released after their last unmap: stop pinning them in the stub. The
        // unmap already took effect, so a failed close (stub already killed) is not its error.
        let _ = self.close_dead_fds_locked(&mut mm);
        Ok(())
    }

    fn rpc_get_fp(&self, t: &StubThread) -> Result<Vec<u8>, PlatformError> {
        // SAFETY: Caller holds the lease on `t`, which is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_GET_FP);
            core::ptr::write_volatile(&raw mut (*t.shm).rpc_ret, 0);
        }
        self.signal_cmd(t);
        self.wait_for_stub_ready(t)?;
        // SAFETY: `t` published `STATE_STUB_READY` after writing `fp_buf`.
        let (ret, raw) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*t.shm).rpc_ret),
                core::ptr::read_volatile(&raw const (*t.shm).fp_buf),
            )
        };
        decode_rpc_i64(ret)?;
        let xs = host_xsave();
        let mut image = vec![0u8; xs.size];
        xs.filter(&raw, xs.user_mask, &mut image);
        Ok(image)
    }

    fn rpc_set_fp(&self, t: &StubThread, image: &[u8]) -> Result<(), PlatformError> {
        let xs = host_xsave();
        let mut buf = [0u8; FP_BUF_MAX];
        xs.filter(image, xs.guest_mask, &mut buf);
        // SAFETY: Caller holds the lease on `t`, which is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*t.shm).fp_buf, buf);
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_SET_FP);
            core::ptr::write_volatile(&raw mut (*t.shm).rpc_ret, 0);
        }
        self.signal_cmd(t);
        self.wait_for_stub_ready(t)?;
        // SAFETY: `t` published `STATE_STUB_READY` after writing `rpc_ret`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*t.shm).rpc_ret) };
        decode_rpc_i64(ret)?;
        Ok(())
    }

    fn rpc_drain_kick(&self, t: &StubThread) -> Result<(), PlatformError> {
        // SAFETY: Caller holds the lease on `t`, which is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_DRAIN_KICK);
            core::ptr::write_volatile(&raw mut (*t.shm).rpc_ret, 0);
        }
        self.signal_cmd(t);
        self.wait_for_stub_ready(t)
    }

    /// Unmap everything below the stub window (every guest mapping) on Thread 0, then send
    /// `SIGKILL` without waiting for the stub to die. `munmap` returns only after every CPU
    /// running the stub's mm has flushed its TLB, so no stub thread, parked or not, can
    /// touch a guest frame afterwards. Returns false if either step failed.
    fn revoke_guest_memory_and_kill(&self) -> bool {
        if self.skips_teardown() {
            return false;
        }
        let revoked = {
            let mut mm = self.lock_mm();
            self.mm_rpc_locked(&mut mm, CMD_MUNMAP, [0, self.stub_base, 0, 0, 0, 0], None)
                .is_ok()
        };
        revoked && self.send_signal(SIGKILL).is_ok()
    }

    /// Kill (`SIGKILL`) and synchronously reap (`wait4`) the stub child under `reap_lock`
    /// (or wait via bounded `pidfd` `POLLIN` for an adopted non-child stub), then mark every
    /// vCPU slot dead so concurrent waiters return promptly. Idempotent (B5), and a no-op
    /// when `Committed` or `Staged`.
    fn terminate_and_reap(&self) {
        if self.skips_teardown() {
            return;
        }
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return;
        }
        if let Some(ref pidfd) = self.pidfd {
            let _ = pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL);
        } else if self.is_child {
            let _ = sys::kill(self.pid, SIGKILL);
        }
        if self.is_child {
            loop {
                match sys::wait4(self.pid, 0) {
                    Ok((rc, _)) if rc == self.pid => break,
                    Err(e) if e == Errno::EINTR.raw() => continue,
                    _ => break,
                }
            }
        } else if let Some(ref pidfd) = self.pidfd {
            let _ = poll_in(pidfd.as_raw_fd(), INTERNAL_RPC_TIMEOUT_NS);
        }
        *reaped = true;
        drop(reaped);
        for slot in 0..self.threads.load(Ordering::Acquire) {
            // SAFETY: Slot `slot` was created, so its page is part of our live mapping.
            let state = unsafe { raw_atomic(&raw const (*self.vcpu_shm(slot)).state) };
            state.store(STATE_STUB_DEAD, Ordering::SeqCst);
            futex_wake_shared(state, i32::MAX as u32);
        }
    }
}

fn lock_ut(ut: &Mutex<Usertrap>) -> std::sync::MutexGuard<'_, Usertrap> {
    ut.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stub_symbol_offset(sym: *const u8) -> u64 {
    (sym as usize - (&raw const __rvisor_stub_code_start) as usize) as u64
}

/// Read one backing page as the stub would map it (zero past end of file).
fn read_backing_page(
    registry: &BackingRegistry,
    page: u64,
    region: RegionId,
    offset: u64,
) -> Result<[u8; 4096], PlatformError> {
    let run = ExtentRun {
        region,
        offset,
        len: 4096,
    };
    let at = GuestRange::new(page, 4096);
    let r = resolve_map_source(registry, &X86_64_LAYOUT, at, MapSource::Extents(run))?;
    let mut text = [0u8; 4096];
    let mut done = 0;
    while done < text.len() {
        match sys::pread64(r.fd, &mut text[done..], r.file_offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
    Ok(text)
}

impl StubProcess {
    /// Forget patched `page` (its stub mapping is already gone or replaced). The pool
    /// slot is reused only if the stub no longer maps it (`free`).
    fn ut_forget(&self, u: &mut Usertrap, page: u64, free: bool) {
        if let Some(pp) = u.pages.remove(&page) {
            u.sites.retain(|&s, _| s & !0xfff != page);
            self.ut_index.remove(pp.key, (self.space, page));
            if free {
                u.free_pool.push(pp.pool);
            }
        }
    }

    /// Put `page`'s original backing back in place of its patched copy.
    fn ut_restore(
        &self,
        u: &mut Usertrap,
        registry: &BackingRegistry,
        page: u64,
    ) -> Result<(), PlatformError> {
        let remap = match u.entry(page) {
            Some((
                start,
                MapEntry {
                    src: Some((region, off)),
                    prot,
                    ..
                },
            )) => {
                let run = ExtentRun {
                    region,
                    offset: off + (page - start),
                    len: 4096,
                };
                let at = GuestRange::new(page, 4096);
                resolve_map_source(registry, &X86_64_LAYOUT, at, MapSource::Extents(run)).and_then(
                    |r| {
                        self.rpc_mmap(
                            StubMmapArgs {
                                addr: page,
                                len: 4096,
                                prot: prot_to_linux(prot) as u64,
                                flags: r.flags as u64,
                                fd: r.fd,
                                offset: r.file_offset,
                            },
                            Some(region).zip(r._fd_guard.as_ref()),
                        )
                    },
                )
            }
            _ => Err(PlatformError::InvalidArgument),
        };
        // Never leave a stale private copy mapped.
        let res = remap.or_else(|_| self.rpc_munmap(page, 4096));
        self.ut_forget(u, page, res.is_ok());
        res
    }

    /// Map the usertrap memfd into the stub on first use; returns the warden mapping.
    fn ut_mem(&self, u: &mut Usertrap) -> Result<usize, PlatformError> {
        if let Some(m) = &u.mem {
            return Ok(m.map.addr);
        }
        let fd = create_memfd(b"rvisor-usertrap\0", sys::MFD_CLOEXEC, UT_MEM_SIZE as usize)?;
        let map = SharedMapping::new(&fd, UT_MEM_SIZE as usize)?;
        let ro = open_readonly_memfd(fd.as_raw_fd())?;
        let table = USERTRAP_TABLE.start;
        let tramp = self.stub_base + UT_TRAMP_OFFSET;
        let flags = u64::from(MAP_SHARED_FIXED);
        let mut mm = self.lock_mm();
        let args = [table, UT_MEM_TRAMP_OFF, u64::from(PROT_R), flags, 0, UT_FD];
        self.mm_rpc_locked(&mut mm, CMD_MMAP_INSTALL, args, Some(ro.as_raw_fd()))?;
        let args = [
            tramp,
            UT_TRAMP_SIZE,
            u64::from(PROT_RX),
            flags,
            UT_MEM_TRAMP_OFF,
            UT_FD,
        ];
        self.mm_rpc_locked(&mut mm, CMD_MMAP_FD, args, None)?;
        let addr = map.addr;
        u.mem = Some(UtMem { _fd: fd, map });
        Ok(addr)
    }

    /// Patch the `mov $nr, %eax; syscall` at `site` into `jmp *slot`, in a fresh
    /// stub-private copy of its page that replaces the old mapping in one `mmap`.
    ///
    /// A thread that ran the old `mov` and then fetches `site + 5` from the new page hits
    /// `0x06` (`#UD`) with `rax = nr`; no thread ever sees a half-written instruction.
    fn ut_patch(
        &self,
        u: &mut Usertrap,
        registry: &BackingRegistry,
        site: u64,
        nr: u32,
    ) -> Result<(), PlatformError> {
        let page = site & !0xfff;
        let off = (site - page) as usize;
        let (start, e) = u.entry(page).ok_or(PlatformError::InvalidArgument)?;
        let (region, region_off) = e.src.ok_or(PlatformError::InvalidArgument)?;
        let page_off = region_off + (page - start);
        // A private-file page may hold the guest's CoW writes, which a copy built from the
        // file would undo: only shared memfd backings are patched.
        let shared = registry
            .get(region)
            .is_some_and(|b| b.kind == RegionKind::SharedMemfd);
        if !shared
            || off > 4096 - 7
            || e.end < page + 4096
            || e.prot != Prot::READ.union(Prot::EXEC)
            || u.writable_alias(region, page_off, page_off + 4096)
            || u.slot_sites.len() as u64 >= UT_SLOTS
            || nr > UT_MAX_NR
        {
            return Err(PlatformError::InvalidArgument);
        }
        let base = self.ut_mem(u)?;
        let pool_addr = |p: u32| base + (UT_MEM_POOL_OFF + u64::from(p) * 4096) as usize;
        let mut text = match u.pages.get(&page) {
            Some(pp) => {
                let mut t = [0u8; 4096];
                // SAFETY: Pool slot `pp.pool` lies inside our live `UT_MEM_SIZE` mapping.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        pool_addr(pp.pool) as *const u8,
                        t.as_mut_ptr(),
                        4096,
                    )
                };
                t
            }
            None => read_backing_page(registry, page, region, page_off)?,
        };
        let n = nr.to_le_bytes();
        if text[off..off + 7] != [0xb8, n[0], n[1], n[2], n[3], 0x0f, 0x05] {
            return Err(PlatformError::InvalidArgument);
        }
        let pool = match u.free_pool.pop() {
            Some(p) => p,
            None if u64::from(u.next_pool) < UT_POOL_PAGES => {
                u.next_pool += 1;
                u.next_pool - 1
            }
            None => return Err(PlatformError::OutOfMemory),
        };

        let slot = u.slot_sites.len() as u64;
        let tramp = self.stub_base + UT_TRAMP_OFFSET + slot * UT_SLOT_BYTES;
        let entry = self.stub_base + stub_symbol_offset(&raw const __rvisor_stub_ut_entry);
        let mut t = [0xccu8; UT_SLOT_BYTES as usize];
        t[..2].copy_from_slice(&[0x48, 0xb9]); // movabs rcx, imm64
        t[2..10].copy_from_slice(&((u64::from(nr) << 48) | (site + 7)).to_le_bytes());
        t[10] = 0xe9; // jmp rel32
        t[11..15].copy_from_slice(&((entry.wrapping_sub(tramp + 15)) as u32).to_le_bytes());
        let disp = (USERTRAP_TABLE.start + slot * 8) as u32;
        text[off..off + 3].copy_from_slice(&[0xff, 0x24, 0x25]); // jmp *disp32
        text[off + 3..off + 7].copy_from_slice(&disp.to_le_bytes());
        // SAFETY: Trampoline slot, table slot and pool slot all lie inside our live
        // `UT_MEM_SIZE` mapping; the stub maps the pool slot only after these writes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                t.as_ptr(),
                (base + (UT_MEM_TRAMP_OFF + slot * UT_SLOT_BYTES) as usize) as *mut u8,
                t.len(),
            );
            core::ptr::write_volatile((base + (slot * 8) as usize) as *mut u64, tramp);
            core::ptr::copy_nonoverlapping(text.as_ptr(), pool_addr(pool) as *mut u8, 4096);
        }
        u.slot_sites.push(site);

        let args = [
            page,
            4096,
            prot_to_linux(e.prot) as u64,
            u64::from(MAP_SHARED_FIXED),
            UT_MEM_POOL_OFF + u64::from(pool) * 4096,
            UT_FD,
        ];
        let mapped = {
            let mut mm = self.lock_mm();
            self.mm_rpc_locked(&mut mm, CMD_MMAP_FD, args, None)
        };
        if let Err(err) = mapped {
            u.free_pool.push(pool);
            return Err(err);
        }
        let key = (region, page_off);
        if let Some(old) = u.pages.insert(page, PatchedPage { pool, key }) {
            u.free_pool.push(old.pool);
        }
        u.sites.insert(site, nr);
        Ok(())
    }

    /// Turn a `#UD` that belongs to patching back into the syscall it stands for.
    fn ut_fix_sigill(&self, regs: &mut UserRegs) -> bool {
        let Some(ut) = &self.ut else {
            return false;
        };
        let fallback = self.stub_base + stub_symbol_offset(&raw const __rvisor_stub_ut_fallback);
        let (ret, nr) = if regs.rip == fallback {
            // `%gs` was not a VcpuShm page; rcx still holds the trampoline's encoding.
            let ret = regs.rcx & UT_RET_MASK;
            if !is_canonical_user_addr(ret) || X86_64_LAYOUT.stub_reserved.contains(ret) {
                return false;
            }
            (ret, regs.rcx >> 48)
        } else if lock_ut(ut).sites.contains_key(&regs.rip.wrapping_sub(5)) {
            // Jump to the old `syscall` of a patched site: the syscall in `rax`.
            (regs.rip + 2, regs.rax)
        } else {
            return false;
        };
        regs.rip = ret;
        regs.rcx = ret;
        regs.r11 = regs.eflags;
        regs.rax = nr;
        regs.orig_rax = nr;
        true
    }

    /// A synchronous signal at a trampoline entry is reported at its site.
    fn ut_rewind(&self, regs: &mut UserRegs) {
        let Some(ut) = &self.ut else {
            return;
        };
        let off = regs.rip.wrapping_sub(self.stub_base + UT_TRAMP_OFFSET);
        if off < UT_TRAMP_SIZE
            && let Some(&site) = lock_ut(ut).slot_sites.get((off / UT_SLOT_BYTES) as usize)
        {
            regs.rip = site;
        }
    }

    fn ut_stats(&self) -> UsertrapStats {
        let mut st = UsertrapStats {
            patched_sites: self.ut.as_ref().map_or(0, |ut| lock_ut(ut).sites.len()),
            ..UsertrapStats::default()
        };
        for t in self.created_threads() {
            st.sigsys_exits += t.sigsys_exits.load(Ordering::Relaxed);
            st.patched_exits += t.patched_exits.load(Ordering::Relaxed);
            st.ud_exits += t.ud_exits.load(Ordering::Relaxed);
        }
        st
    }
    /// Restore all patched usertrap pages back to their original backing mappings, unmap
    /// `USERTRAP_TABLE` and `UT_TRAMP_OFFSET`, close `UT_FD`, and snapshot `u.maps` for
    /// export. Leaves `u.maps` intact so Blue can re-patch seamlessly on rollback.
    ///
    /// Guest-transparency invariant: every quiescent vCPU is stopped at either:
    /// - `site + 7` (after `mov $nr, %eax; syscall`, whether exited via `SIGSYS`, patched
    ///   trampoline, or single-step `#UD` fixup in `ut_fix_sigill`), which is still the exact
    ///   next instruction after `syscall` once the original bytes are restored; or
    /// - `site` (rewound by `ut_rewind` on a synchronous fault/signal in the trampoline),
    ///   which re-executes the original `mov $nr, %eax; syscall`.
    fn ut_unpatch_all_for_export(
        &self,
        registry: &BackingRegistry,
    ) -> Result<Vec<LiveStubUtMapV1>, PlatformError> {
        let Some(ut) = &self.ut else {
            return Ok(Vec::new());
        };
        let mut u = lock_ut(ut);
        let pages: Vec<u64> = u.pages.keys().copied().collect();
        for page in pages {
            self.ut_restore(&mut u, registry, page)?;
        }
        if u.mem.take().is_some() {
            let mut mm = self.lock_mm();
            self.mm_rpc_locked(
                &mut mm,
                CMD_MUNMAP,
                [
                    USERTRAP_TABLE.start,
                    USERTRAP_TABLE.end - USERTRAP_TABLE.start,
                    0,
                    0,
                    0,
                    0,
                ],
                None,
            )?;
            self.mm_rpc_locked(
                &mut mm,
                CMD_MUNMAP,
                [self.stub_base + UT_TRAMP_OFFSET, UT_TRAMP_SIZE, 0, 0, 0, 0],
                None,
            )?;
            self.mm_rpc_locked(&mut mm, CMD_CLOSE, [0, 0, 0, 0, 0, UT_FD], None)?;
        }
        u.slot_sites.clear();
        u.free_pool.clear();
        u.next_pool = 0;
        u.hits.clear();

        let mut maps = Vec::with_capacity(u.maps.len());
        for (&start, e) in &u.maps {
            let (has_src, region_id, offset) = match e.src {
                Some((r, o)) => (true, r.0, o),
                None => (false, 0, 0),
            };
            maps.push(LiveStubUtMapV1 {
                start,
                end: e.end,
                prot: prot_to_u8(e.prot),
                has_src,
                region_id,
                offset,
            });
        }
        Ok(maps)
    }
}

impl Drop for StubProcess {
    fn drop(&mut self) {
        if !self.skips_teardown() {
            self.terminate_and_reap();
        }
        if let Some(ut) = &self.ut {
            for (&page, pp) in &lock_ut(ut).pages {
                self.ut_index.remove(pp.key, (self.space, page));
            }
        }
    }
}

/// Destroyed stubs left for a later sweep beyond which `destroy_address_space` reaps itself.
const MAX_DYING_STUBS: usize = 8;

/// Stubs already killed by `destroy_address_space` (guest memory unmapped, `SIGKILL` sent)
/// and not yet reaped. Swept without blocking on every space creation and destruction.
#[derive(Default)]
struct DyingStubs {
    stubs: Mutex<Vec<StubProcess>>,
    #[cfg(test)]
    defer_poll_exited: AtomicBool,
    #[cfg(test)]
    evicted_count: AtomicU64,
    #[cfg(test)]
    last_evicted_pid: core::sync::atomic::AtomicI32,
}

impl DyingStubs {
    /// Add `killed` (if any), reap every stub that has exited, and return the ones the
    /// caller must drop (reaping them) outside the lock: those exited, plus the oldest
    /// if more than [`MAX_DYING_STUBS`] remain.
    fn sweep(&self, killed: Option<StubProcess>) -> Vec<StubProcess> {
        let mut dying = self
            .stubs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dying.extend(killed);
        #[cfg(test)]
        let mut done: Vec<StubProcess> = if self.defer_poll_exited.load(Ordering::Acquire) {
            Vec::new()
        } else {
            dying.extract_if(.., |s| s.poll_stub_exited()).collect()
        };
        #[cfg(not(test))]
        let mut done: Vec<StubProcess> = dying.extract_if(.., |s| s.poll_stub_exited()).collect();
        if dying.len() > MAX_DYING_STUBS {
            let oldest = dying.remove(0);
            #[cfg(test)]
            {
                self.evicted_count.fetch_add(1, Ordering::Relaxed);
                self.last_evicted_pid.store(oldest.pid, Ordering::Relaxed);
            }
            done.push(oldest);
        }
        done
    }

    fn take_all(&self) -> Vec<StubProcess> {
        std::mem::take(
            &mut *self
                .stubs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.stubs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    fn evicted_count(&self) -> u64 {
        self.evicted_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn last_evicted_pid(&self) -> i32 {
        self.last_evicted_pid.load(Ordering::Relaxed)
    }
}

/// Initial and maximum backoff when the pool refill thread hits a spawn error.
const REFILL_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
const REFILL_BACKOFF_MAX: Duration = Duration::from_secs(2);

struct StubPoolState {
    ready: VecDeque<StubProcess>,
    shutdown: bool,
    last_failed: bool,
    take_gen: u64,
    #[cfg(test)]
    in_flight: bool,
    #[cfg(test)]
    fail_next_spawns: usize,
    #[cfg(test)]
    refill_attempts: u64,
    #[cfg(test)]
    refill_successes: u64,
    #[cfg(test)]
    take_hits: u64,
    #[cfg(test)]
    take_misses: u64,
}

struct StubPoolShared {
    /// Leaf lock: never held across `StubProcess::spawn`, `StubProcess::drop`, or any other
    /// platform/stub lock.
    state: Mutex<StubPoolState>,
    cv: Condvar,
    target: usize,
    config: SeccompTrapConfig,
    ut_index: Arc<UtIndex>,
}

impl StubPoolShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, StubPoolState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Small pool of pre-booted, never-used stub processes refilled off the caller's path.
struct StubPool {
    shared: Arc<StubPoolShared>,
    refill_thread: Option<std::thread::JoinHandle<()>>,
}

impl StubPool {
    fn new(target: usize, config: SeccompTrapConfig, ut_index: Arc<UtIndex>) -> Option<Self> {
        let target = target.min(SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        if target == 0 {
            return None;
        }
        let shared = Arc::new(StubPoolShared {
            state: Mutex::new(StubPoolState {
                ready: VecDeque::with_capacity(target),
                shutdown: false,
                last_failed: false,
                take_gen: 0,
                #[cfg(test)]
                in_flight: false,
                #[cfg(test)]
                fail_next_spawns: 0,
                #[cfg(test)]
                refill_attempts: 0,
                #[cfg(test)]
                refill_successes: 0,
                #[cfg(test)]
                take_hits: 0,
                #[cfg(test)]
                take_misses: 0,
            }),
            cv: Condvar::new(),
            target,
            config,
            ut_index,
        });
        let bg = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("rvisor-systrap-pool".into())
            .spawn(move || refill_loop(bg))
            .ok()?;
        Some(Self {
            shared,
            refill_thread: Some(handle),
        })
    }

    /// Take one ready stub without ever waiting for a refill.
    fn take(&self) -> Option<StubProcess> {
        let mut st = self.shared.lock();
        st.take_gen = st.take_gen.wrapping_add(1);
        st.last_failed = false;
        let stub = st.ready.pop_front();
        #[cfg(test)]
        {
            if stub.is_some() {
                st.take_hits += 1;
            } else {
                st.take_misses += 1;
            }
        }
        let should_wake = !st.shutdown && st.ready.len() < self.shared.target;
        drop(st);
        if should_wake {
            self.shared.cv.notify_one();
        }
        stub
    }

    fn pooled_pids(&self) -> Vec<i32> {
        self.shared.lock().ready.iter().map(|s| s.pid).collect()
    }
}

impl Drop for StubPool {
    fn drop(&mut self) {
        let drained: Vec<StubProcess> = {
            let mut st = self.shared.lock();
            st.shutdown = true;
            st.ready.drain(..).collect()
        };
        self.shared.cv.notify_all();
        drop(drained);
        if let Some(handle) = self.refill_thread.take() {
            let _ = handle.join();
        }
        let leftover: Vec<StubProcess> = self.shared.lock().ready.drain(..).collect();
        drop(leftover);
    }
}

fn spawn_for_pool(shared: &StubPoolShared) -> Result<StubProcess, PlatformError> {
    #[cfg(test)]
    {
        let mut st = shared.lock();
        st.refill_attempts += 1;
        if st.fail_next_spawns > 0 {
            st.fail_next_spawns -= 1;
            return Err(PlatformError::Backend(Errno::EAGAIN.raw()));
        }
    }
    StubProcess::spawn(shared.config, SpaceId(0), Arc::clone(&shared.ut_index))
}

fn refill_loop(shared: Arc<StubPoolShared>) {
    let mut backoff = REFILL_BACKOFF_INITIAL;
    let mut seen_take_gen = 0u64;
    loop {
        {
            let mut st = shared.lock();
            loop {
                if st.shutdown {
                    return;
                }
                if st.take_gen != seen_take_gen {
                    seen_take_gen = st.take_gen;
                    backoff = REFILL_BACKOFF_INITIAL;
                }
                if st.ready.len() < shared.target && !st.last_failed {
                    #[cfg(test)]
                    {
                        st.in_flight = true;
                    }
                    break;
                }
                if st.ready.len() < shared.target && st.last_failed {
                    let (guard, timeout) = shared
                        .cv
                        .wait_timeout(st, backoff)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = guard;
                    if st.shutdown {
                        return;
                    }
                    if st.take_gen != seen_take_gen {
                        seen_take_gen = st.take_gen;
                        st.last_failed = false;
                        backoff = REFILL_BACKOFF_INITIAL;
                    } else if timeout.timed_out() {
                        st.last_failed = false;
                        backoff = (backoff * 2).min(REFILL_BACKOFF_MAX);
                    }
                    continue;
                }
                st = shared
                    .cv
                    .wait(st)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }

        // Spawn outside `shared.state` so `take()` and `drop()` never wait on a spawn.
        let spawned = spawn_for_pool(&shared);

        let mut st = shared.lock();
        #[cfg(test)]
        {
            st.in_flight = false;
        }
        match spawned {
            Ok(stub) => {
                backoff = REFILL_BACKOFF_INITIAL;
                st.last_failed = false;
                #[cfg(test)]
                {
                    st.refill_successes += 1;
                }
                if st.shutdown || st.ready.len() >= shared.target {
                    drop(st);
                    drop(stub);
                } else {
                    st.ready.push_back(stub);
                }
            }
            Err(_) => {
                st.last_failed = true;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Per-vCPU state (movable across OS threads, race-free kick under contention)
// ---------------------------------------------------------------------------

struct VcpuKickState {
    /// True if a kick is pending (either pre-latched before `run()` or fired during `run()`).
    pending: bool,
    /// Raw pointer to the `StubProcess` and thread id currently executing this vCPU.
    /// Populated ONLY after acquiring the thread's `ThreadLease` from a live
    /// `&Arc<StubProcess>` owned by `Platform::run`, and ALWAYS cleared under `kick_mu`
    /// before releasing the lease or returning from `run_in_stub` (`ActiveGuard`, B5 + M1).
    active: Option<(*const StubProcess, i32)>,
}

// SAFETY: `active`'s raw pointer is only dereferenced while holding `VcpuState::kick_mu`, and
// `ActiveGuard` guarantees it is cleared under `kick_mu` before the `ThreadLease` is released
// and before the backing `Arc<StubProcess>` owned by `Platform::run` can be dropped.
unsafe impl Send for VcpuKickState {}

struct VcpuInner {
    /// `host_xsave().size`-byte image.
    fp: Vec<u8>,
    fp_dirty_to_stub: bool,
    /// `(space, slot)` of the vCPU thread whose signal frame holds this vCPU's live FP state.
    live: Option<(SpaceId, u32)>,
}

struct VcpuState {
    /// True while a thread is currently inside `Platform::run` for this vCPU.
    running: AtomicBool,
    /// Atomic mirror of `kick_mu.pending` (always updated under `kick_mu` with Release)
    /// so `Platform::run` entry skips locking `kick_mu` when no kick is pre-latched.
    kick_pending: AtomicBool,
    /// Lock order: `vcpu.kick_mu` -> `stub.reap_lock`.
    kick_mu: Mutex<VcpuKickState>,
    /// Atomic mirror of `inner.fp_dirty_to_stub` (always updated under `inner` with Release)
    /// so hot `run()` skips locking `inner`.
    fp_dirty: AtomicBool,
    /// Atomic mirror of `inner.live.map_or(0, |(s, _)| s.0)` (`SpaceId` starts at 1, never 0;
    /// always updated under `inner` with Release) so same-space `run()` skips locking `inner`.
    live_space: AtomicU64,
    /// Atomic hint mirror of `inner.live.map_or(0, |(_, slot)| slot)` (written with Relaxed
    /// under `inner` before `live_space.store(..., Release)`) so `lease_for_run` locates the
    /// vCPU's own thread without locking `inner`.
    live_slot: AtomicU32,
    /// Leaf lock: never acquires any other lock while held.
    inner: Mutex<VcpuInner>,
}

struct RunningGuard<'a>(&'a VcpuState);

impl Drop for RunningGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

struct ActiveGuard<'a> {
    vcpu: &'a VcpuState,
    armed: bool,
}

impl<'a> ActiveGuard<'a> {
    #[inline]
    fn new(vcpu: &'a VcpuState) -> Self {
        Self { vcpu, armed: true }
    }

    #[inline]
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut ks = self.vcpu.lock_kick();
        ks.active = None;
    }
}

impl VcpuState {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            kick_pending: AtomicBool::new(false),
            kick_mu: Mutex::new(VcpuKickState {
                pending: false,
                active: None,
            }),
            fp_dirty: AtomicBool::new(false),
            live_space: AtomicU64::new(0),
            live_slot: AtomicU32::new(0),
            inner: Mutex::new(VcpuInner {
                fp: host_xsave().init_image(),
                fp_dirty_to_stub: false,
                live: None,
            }),
        }
    }

    fn lock_kick(&self) -> std::sync::MutexGuard<'_, VcpuKickState> {
        self.kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, VcpuInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn take_pending_kick(&self) -> bool {
        if !self.kick_pending.load(Ordering::Acquire) {
            return false;
        }
        let mut ks = self.lock_kick();
        let was = core::mem::take(&mut ks.pending);
        if was {
            self.kick_pending.store(false, Ordering::Release);
        }
        was
    }
}

const MAP_SHARDS: usize = 64;

#[repr(align(128))]
struct MapShard<K, V>(RwLock<Vec<(K, Arc<V>)>>);

/// Cache-line-padded 64-shard map keyed by integer ID (`SpaceId` / `VcpuId`).
/// Eliminates SipHash overhead and cross-vCPU `RwLock` cache-line bouncing on `Platform::run`.
struct ShardedMap<K, V> {
    shards: Box<[MapShard<K, V>]>,
}

impl<K: Copy + Eq, V> ShardedMap<K, V> {
    fn new() -> Self {
        let mut shards = Vec::with_capacity(MAP_SHARDS);
        for _ in 0..MAP_SHARDS {
            shards.push(MapShard(RwLock::new(Vec::new())));
        }
        Self {
            shards: shards.into_boxed_slice(),
        }
    }

    #[inline]
    fn get(&self, key: K, idx: usize) -> Option<Arc<V>> {
        let guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, v) in guard.iter() {
            if *k == key {
                return Some(Arc::clone(v));
            }
        }
        None
    }

    fn insert(&self, key: K, idx: usize, val: Arc<V>) {
        let mut guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, v) in guard.iter_mut() {
            if *k == key {
                *v = val;
                return;
            }
        }
        guard.push((key, val));
    }

    fn insert_if_absent(&self, key: K, idx: usize, val: Arc<V>) -> bool {
        let mut guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.iter().any(|(k, _)| *k == key) {
            return false;
        }
        guard.push((key, val));
        true
    }

    fn remove(&self, key: K, idx: usize) -> Option<Arc<V>> {
        let mut guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pos = guard.iter().position(|(k, _)| *k == key)?;
        Some(guard.swap_remove(pos).1)
    }

    fn values(&self) -> Vec<Arc<V>> {
        let mut out = Vec::new();
        for shard in self.shards.iter() {
            let guard = shard
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            out.extend(guard.iter().map(|(_, v)| Arc::clone(v)));
        }
        out
    }

    fn drain_values(&self) -> Vec<Arc<V>> {
        let mut out = Vec::new();
        for shard in self.shards.iter() {
            let mut guard = shard
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            out.extend(guard.drain(..).map(|(_, v)| v));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Live stub handover (Blue -> Green): wire format, ABI digest, and staging
// ---------------------------------------------------------------------------

/// Magic header for [`LiveStubExportV1`] binary serialization.
// Mirrors `rvisor_protocol::magic::LIVE_STUB_EXPORT_MAGIC` (`"RVSE"`); kernel-platform does not
// depend on `rvisor-protocol` (Rule 1).
pub const LIVE_STUB_EXPORT_MAGIC: [u8; 4] = *b"RVSE";
/// Current wire format version for [`LiveStubExportV1`].
pub const LIVE_STUB_EXPORT_VERSION: u16 = 1;
/// Architecture tag for Linux x86-64 (`x86_64`) in [`LiveStubExportV1`].
pub const LIVE_STUB_ARCH_X86_64: u8 = 2;
/// Lifeline mode 1: MM-thread timed futex + `recvfrom(MSG_PEEK | MSG_DONTWAIT)` on `parent_sock`.
pub const LIVE_STUB_LIFELINE_SOCKET_PEEK: u8 = 1;
/// Exact number of file descriptors transferred per live x86-64 stub space:
/// `[pidfd, parent_sock, mm_req_fd, rw_shm_fd, reply_fd]`.
pub const LIVE_STUB_FD_COUNT: usize = 5;

const LIVE_STUB_EXPORT_HEADER_LEN: usize = 92;
const LIVE_STUB_UT_MAP_LEN: usize = 34;
const MAX_LIVE_STUB_UT_MAPS: usize = 65_536;

/// One parked vCPU thread slot inside a live x86-64 stub process.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveStubSlotV1 {
    pub index: u32,
    pub tid: i32,
}

#[inline]
fn prot_to_u8(prot: Prot) -> u8 {
    u8::from(prot.read()) | (u8::from(prot.write()) << 1) | (u8::from(prot.exec()) << 2)
}

#[inline]
fn prot_from_u8(bits: u8) -> Option<Prot> {
    if bits & !0x7 != 0 {
        return None;
    }
    let mut p = Prot::NONE;
    if bits & 1 != 0 {
        p = p.union(Prot::READ);
    }
    if bits & 2 != 0 {
        p = p.union(Prot::WRITE);
    }
    if bits & 4 != 0 {
        p = p.union(Prot::EXEC);
    }
    Some(p)
}

/// One guest mapping entry recorded by Blue's `Usertrap` tracker so Green can
/// re-patch hot syscall sites in pre-existing code VMAs without remapping them.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveStubUtMapV1 {
    pub start: u64,
    pub end: u64,
    pub prot: u8,
    pub has_src: bool,
    pub region_id: u64,
    pub offset: u64,
}

/// Platform-owned wire metadata describing one live x86-64 `SeccompTrapPlatform`
/// address space exported for Blue -> Green warden handover.
///
/// Accompanied by exactly [`LIVE_STUB_FD_COUNT`] (`5`) file descriptors sent over
/// `SCM_RIGHTS`, indexed by `*_idx` (`pidfd`, `parent_sock`, `mm_req_fd`, `rw_shm_fd`,
/// `reply_fd`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveStubExportV1 {
    pub version: u16,
    pub arch: u8,
    pub stub_abi_digest: [u8; 32],
    pub old_space_id: u64,
    pub stub_pid: i32,
    pub stub_base: u64,
    pub mm_seq: u32,
    pub lifeline_mode: u8,
    pub pidfd_idx: u32,
    pub parent_sock_idx: u32,
    pub mm_req_fd_idx: u32,
    pub rw_shm_fd_idx: u32,
    pub reply_fd_idx: u32,
    pub slots: Vec<LiveStubSlotV1>,
    pub ut_maps: Vec<LiveStubUtMapV1>,
}

impl LiveStubExportV1 {
    /// Deterministically serialize this descriptor into a little-endian byte buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            LIVE_STUB_EXPORT_HEADER_LEN
                + self.slots.len() * 8
                + self.ut_maps.len() * LIVE_STUB_UT_MAP_LEN,
        );
        out.extend_from_slice(&LIVE_STUB_EXPORT_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.push(self.arch);
        out.push(self.lifeline_mode);
        out.extend_from_slice(&self.stub_abi_digest);
        out.extend_from_slice(&self.old_space_id.to_le_bytes());
        out.extend_from_slice(&self.stub_pid.to_le_bytes());
        out.extend_from_slice(&self.mm_seq.to_le_bytes());
        out.extend_from_slice(&self.stub_base.to_le_bytes());
        out.extend_from_slice(&self.pidfd_idx.to_le_bytes());
        out.extend_from_slice(&self.parent_sock_idx.to_le_bytes());
        out.extend_from_slice(&self.mm_req_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.rw_shm_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.reply_fd_idx.to_le_bytes());
        out.extend_from_slice(&(self.slots.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.ut_maps.len() as u32).to_le_bytes());
        debug_assert_eq!(out.len(), LIVE_STUB_EXPORT_HEADER_LEN);
        for slot in &self.slots {
            out.extend_from_slice(&slot.index.to_le_bytes());
            out.extend_from_slice(&slot.tid.to_le_bytes());
        }
        for m in &self.ut_maps {
            out.extend_from_slice(&m.start.to_le_bytes());
            out.extend_from_slice(&m.end.to_le_bytes());
            out.push(m.prot);
            out.push(u8::from(m.has_src));
            out.extend_from_slice(&m.region_id.to_le_bytes());
            out.extend_from_slice(&m.offset.to_le_bytes());
        }
        out
    }

    /// Deserialize a [`LiveStubExportV1`] from bytes produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PlatformError> {
        if bytes.len() < LIVE_STUB_EXPORT_HEADER_LEN {
            return Err(PlatformError::InvalidArgument);
        }
        if bytes[0..4] != LIVE_STUB_EXPORT_MAGIC {
            return Err(PlatformError::InvalidArgument);
        }
        let read_u16 = |off: usize| u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());
        let read_u32 = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let read_i32 = |off: usize| i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let read_u64 = |off: usize| u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());

        let version = read_u16(4);
        let arch = bytes[6];
        let lifeline_mode = bytes[7];
        let mut stub_abi_digest = [0u8; 32];
        stub_abi_digest.copy_from_slice(&bytes[8..40]);
        let old_space_id = read_u64(40);
        let stub_pid = read_i32(48);
        let mm_seq = read_u32(52);
        let stub_base = read_u64(56);
        let pidfd_idx = read_u32(64);
        let parent_sock_idx = read_u32(68);
        let mm_req_fd_idx = read_u32(72);
        let rw_shm_fd_idx = read_u32(76);
        let reply_fd_idx = read_u32(80);
        let slot_count = read_u32(84) as usize;
        let ut_map_count = read_u32(88) as usize;
        if slot_count == 0
            || slot_count as u64 > MAX_VCPU_THREADS
            || ut_map_count > MAX_LIVE_STUB_UT_MAPS
        {
            return Err(PlatformError::InvalidArgument);
        }
        let slots_bytes = slot_count
            .checked_mul(8)
            .ok_or(PlatformError::InvalidArgument)?;
        let maps_bytes = ut_map_count
            .checked_mul(LIVE_STUB_UT_MAP_LEN)
            .ok_or(PlatformError::InvalidArgument)?;
        let expected_len = LIVE_STUB_EXPORT_HEADER_LEN
            .checked_add(slots_bytes)
            .and_then(|v| v.checked_add(maps_bytes))
            .ok_or(PlatformError::InvalidArgument)?;
        if bytes.len() != expected_len {
            return Err(PlatformError::InvalidArgument);
        }
        let mut slots = Vec::with_capacity(slot_count);
        for i in 0..slot_count {
            let off = LIVE_STUB_EXPORT_HEADER_LEN + i * 8;
            slots.push(LiveStubSlotV1 {
                index: read_u32(off),
                tid: read_i32(off + 4),
            });
        }
        let maps_base = LIVE_STUB_EXPORT_HEADER_LEN + slots_bytes;
        let mut ut_maps = Vec::with_capacity(ut_map_count);
        for i in 0..ut_map_count {
            let off = maps_base + i * LIVE_STUB_UT_MAP_LEN;
            let has_src_byte = bytes[off + 17];
            if has_src_byte > 1 {
                return Err(PlatformError::InvalidArgument);
            }
            ut_maps.push(LiveStubUtMapV1 {
                start: read_u64(off),
                end: read_u64(off + 8),
                prot: bytes[off + 16],
                has_src: has_src_byte != 0,
                region_id: read_u64(off + 18),
                offset: read_u64(off + 26),
            });
        }
        Ok(Self {
            version,
            arch,
            stub_abi_digest,
            old_space_id,
            stub_pid,
            stub_base,
            mm_seq,
            lifeline_mode,
            pidfd_idx,
            parent_sock_idx,
            mm_req_fd_idx,
            rw_shm_fd_idx,
            reply_fd_idx,
            slots,
            ut_maps,
        })
    }
}

/// An adopted live stub space that has been passively validated and mapped by Green
/// before `Commit`, with zero stub RPCs issued.
///
/// Dropping a [`StagedLiveSpace`] before activation closes only Green's duplicated
/// descriptors and mappings without killing or signalling the live stub, so Blue can
/// roll back cleanly.
pub struct StagedLiveSpace {
    stub: StubProcess,
}

impl StagedLiveSpace {
    /// Activate this staged space on `platform` after `Commit`, draining any stale
    /// `KICK_SIG`, confirming MM-thread liveness, and returning its freshly allocated
    /// [`SpaceId`].
    pub fn activate(self, platform: &SeccompTrapPlatform) -> Result<SpaceId, PlatformError> {
        platform.activate_live_space(self)
    }

    /// Return the OS PID of the staged stub process.
    pub fn stub_pid(&self) -> i32 {
        self.stub.pid
    }
}

/// Minimal FIPS 180-4 SHA-256 hasher (zero external dependencies) for `stub_abi_digest`.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (dst, &chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *dst = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k, &wi) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                Self::compress(&mut self.state, &self.buf);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn update_u32(&mut self, v: u32) {
        self.update(&v.to_le_bytes());
    }

    fn update_u64(&mut self, v: u64) {
        self.update(&v.to_le_bytes());
    }

    fn finalize(mut self) -> [u8; 32] {
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            Self::compress(&mut self.state, &self.buf);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        Self::compress(&mut self.state, &self.buf);
        let mut out = [0u8; 32];
        for (i, &word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Deterministic SHA-256 digest of the sealed x86-64 stub code bytes, layout constants,
/// command/state/exit opcodes, host XSAVE/FSGSBASE ABI, and BPF templates.
pub fn stub_abi_digest() -> [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    *DIGEST.get_or_init(|| {
        let mut h = Sha256::new();
        h.update(b"rvisor-x86_64-systrap-abi-v1");
        let start = (&raw const __rvisor_stub_code_start) as usize;
        let end = (&raw const __rvisor_stub_code_end) as usize;
        let len = end - start;
        // SAFETY: `start..end` is immutable `.text` embedded in this binary.
        let code_slice = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
        h.update_u64(len as u64);
        h.update(code_slice);

        let (entry_off, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let has_fsgsbase = has_kernel_fsgsbase();
        let xs = host_xsave();
        for v in [
            entry_off,
            mm_off,
            vcpu_off,
            end_off,
            STUB_CODE_OFFSET,
            STUB_CODE_SIZE,
            MM_REQ_OFFSET,
            MM_REQ_SIZE as u64,
            MM_REPLY_SIZE as u64,
            PROC_SHM_OFFSET,
            PROC_SHM_SIZE as u64,
            VCPU_SHM_OFFSET,
            VCPU_SHM_STRIDE,
            RW_SHM_SIZE as u64,
            ALTSTACK_OFFSET,
            ALTSTACK_STRIDE,
            MAX_VCPU_THREADS,
            UT_TRAMP_OFFSET,
            UT_TRAMP_SIZE,
            STUB_REGION_SIZE,
            STUB_SOCK_FD as u64,
            STUB_REPLY_FD as u64,
            FD_CACHE_BASE,
            FD_CACHE_SLOTS as u64,
            u64::from(has_fsgsbase),
            xs.size as u64,
            xs.user_mask,
            xs.guest_mask,
            u64::from(host_mxcsr_mask()),
        ] {
            h.update_u64(v);
        }
        for v in [
            STATE_BOOTING,
            STATE_STUB_READY,
            STATE_WARDEN_CMD,
            STATE_STUB_RUNNING,
            STATE_STUB_EXIT,
            STATE_STUB_DEAD,
            CMD_RESUME,
            CMD_MMAP,
            CMD_MPROTECT,
            CMD_MUNMAP,
            CMD_GET_FP,
            CMD_SET_FP,
            CMD_DRAIN_KICK,
            CMD_CLONE_VCPU,
            CMD_MMAP_INSTALL,
            CMD_MMAP_FD,
            CMD_CLOSE,
            EXIT_SYSCALL,
            EXIT_FAULT,
            EXIT_SIGNAL,
            EXIT_KICKED,
            EXIT_SYSCALL_PATCHED,
            KICK_SIG as u32,
            BOOT_SIG as u32,
        ] {
            h.update_u32(v);
        }
        let hash_filters = |h: &mut Sha256, insns: &[SockFilter], count: u16| {
            h.update_u32(u32::from(count));
            for insn in &insns[..count as usize] {
                h.update(&insn.code.to_le_bytes());
                h.update(&[insn.jt, insn.jf]);
                h.update_u32(insn.k);
            }
        };
        let (mf, mlen) = build_mm_bpf(
            0,
            mm_off as u32,
            vcpu_off as u32,
            end_off as u32,
            has_fsgsbase,
        );
        let (vf, vlen) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32);
        let (sf, slen) =
            build_standalone_vcpu_bpf(0, vcpu_off as u32, end_off as u32, has_fsgsbase);
        hash_filters(&mut h, &mf, mlen);
        hash_filters(&mut h, &vf, vlen);
        hash_filters(&mut h, &sf, slen);
        h.finalize()
    })
}

fn dup_cloexec_std(fd: i32) -> Result<std::os::fd::OwnedFd, PlatformError> {
    use std::os::fd::FromRawFd;
    let dup = sys::fcntl_dupfd_cloexec(fd).map_err(errno_to_platform_error)?;
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` just returned a fresh owned file descriptor.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) })
}

fn parse_pidfd_pid(pidfd: i32) -> Result<i32, PlatformError> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{pidfd}"))
        .map_err(|_| PlatformError::InvalidArgument)?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:"))
        .map(str::trim)
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&pid| pid > 0)
        .ok_or(PlatformError::InvalidArgument)
}

fn stat_regular_fd(fd: i32, expected_size: usize) -> Result<u64, PlatformError> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `fd` is a valid open descriptor owned by the caller; `ManuallyDrop` ensures
    // `File` never closes it.
    let file = core::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file
        .metadata()
        .map_err(|_| PlatformError::InvalidArgument)?;
    if !meta.file_type().is_file() || meta.len() != expected_size as u64 {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(meta.ino())
}

fn verify_socket_fd(fd: i32) -> Result<(), PlatformError> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileTypeExt;
    // SAFETY: `fd` is a valid open descriptor owned by the caller; `ManuallyDrop` ensures
    // `File` never closes it.
    let file = core::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file
        .metadata()
        .map_err(|_| PlatformError::InvalidArgument)?;
    if !meta.file_type().is_socket() {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(())
}

fn verify_stub_proc_maps(
    pid: i32,
    stub_base: u64,
    mm_req_ino: u64,
    rw_shm_ino: u64,
) -> Result<(), PlatformError> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .map_err(|_| PlatformError::InvalidArgument)?;
    let code_start = stub_base + STUB_CODE_OFFSET;
    let code_end = code_start + STUB_CODE_SIZE;
    let mm_req_start = stub_base + MM_REQ_OFFSET;
    let mm_req_end = mm_req_start + MM_REQ_SIZE as u64;
    let rw_shm_start = stub_base + PROC_SHM_OFFSET;
    let rw_shm_end = rw_shm_start + RW_SHM_SIZE as u64;

    let mut found_code = false;
    let mut found_mm_req = false;
    let mut found_rw_shm = false;

    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let Some(range) = fields.next() else {
            continue;
        };
        let Some(perms) = fields.next() else {
            continue;
        };
        let Some(offset_hex) = fields.next() else {
            continue;
        };
        let Some(_dev) = fields.next() else {
            continue;
        };
        let Some(inode_str) = fields.next() else {
            continue;
        };
        let Some((s_hex, e_hex)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end), Ok(off), Ok(ino)) = (
            u64::from_str_radix(s_hex, 16),
            u64::from_str_radix(e_hex, 16),
            u64::from_str_radix(offset_hex, 16),
            inode_str.parse::<u64>(),
        ) else {
            continue;
        };
        if start == code_start && end == code_end && perms == "r-xs" && off == 0 {
            found_code = true;
        } else if start == mm_req_start
            && end == mm_req_end
            && perms == "r--s"
            && off == 0
            && ino == mm_req_ino
        {
            found_mm_req = true;
        } else if start == rw_shm_start
            && end == rw_shm_end
            && perms == "rw-s"
            && off == 0
            && ino == rw_shm_ino
        {
            found_rw_shm = true;
        }
    }

    if found_code && found_mm_req && found_rw_shm {
        Ok(())
    } else {
        Err(PlatformError::InvalidArgument)
    }
}

fn verify_adopted_vcpu_thread(stub_pid: i32, tid: i32) -> bool {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{stub_pid}/task/{tid}/status")) else {
        return false;
    };
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::trim)
            .and_then(|v| v.parse::<i32>().ok())
    };
    field("Tgid:") == Some(stub_pid) && field("Pid:") == Some(tid)
}

// ---------------------------------------------------------------------------
// SeccompTrapPlatform
// ---------------------------------------------------------------------------

/// White-box virtual layout of a live stub process inside `stub_reserved`.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StubLayout {
    pub stub_base: u64,
    pub code_start: u64,
    pub mm_code_start: u64,
    pub vcpu_code_start: u64,
    pub code_end: u64,
    pub code_map_end: u64,
    pub mm_req_addr: u64,
    /// Process-wide RW page (`proc_state` at `+0x00`, `mm_ack_seq` / `mm_sleeping` /
    /// `mm_warden_sleeping` / `mm_ret` at `+0x40` / `+0x44` / `+0x48` / `+0x50`).
    pub proc_shm_addr: u64,
    /// Per-thread RW pages, slot `i` at `vcpu_shm_addr + i * 0x1000` (`state` at `+0x00`,
    /// `stub_sleeping` at `+0x04`, `rpc_ret` at `+0x28`, `stub_err` at `+0x30`,
    /// `sig_exit_kind` at `+0x80`; the same offsets the single-thread `ShmControl` used).
    pub vcpu_shm_addr: u64,
    pub vcpu_shm_stride: u64,
    pub altstack_addr: u64,
    pub altstack_stride: u64,
    pub max_vcpu_threads: u64,
    pub has_fsgsbase: bool,
}

/// Linux x86-64 `SECCOMP_RET_TRAP` execution platform implementing [`Platform`].
pub struct SeccompTrapPlatform {
    registry: Arc<BackingRegistry>,
    config: SeccompTrapConfig,
    next_space_id: AtomicU64,
    next_vcpu_id: AtomicU32,
    spaces: ShardedMap<SpaceId, StubProcess>,
    vcpus: ShardedMap<VcpuId, VcpuState>,
    ut_index: Arc<UtIndex>,
    dying: DyingStubs,
    stub_pool: Option<StubPool>,
    #[cfg(test)]
    destroy_fast_count: AtomicU64,
    #[cfg(test)]
    destroy_fallback_count: AtomicU64,
    #[cfg(test)]
    destroy_shared_blocking_count: AtomicU64,
}

impl SeccompTrapPlatform {
    /// Create a new x86-64 [`SeccompTrapPlatform`] with the global
    /// [`BackingRegistry`] and default [`SeccompTrapConfig`] (adaptive, `spin_ns = 50_000`).
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), SeccompTrapConfig::default())
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] with a custom [`SeccompTrapConfig`].
    pub fn with_config(config: SeccompTrapConfig) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), config)
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(registry, SeccompTrapConfig::default())
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] using a specific
    /// [`BackingRegistry`] and [`SeccompTrapConfig`].
    pub fn with_registry_and_config(
        registry: Arc<BackingRegistry>,
        config: SeccompTrapConfig,
    ) -> Result<Self, PlatformError> {
        // Guest 4 KiB `X86_64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != X86_64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        // Warm up sealed stub code memfd, raw-cloned spawner, TSC calibration,
        // MXCSR mask, and FSGSBASE capability once up front.
        let _ = stub_code_memfd()?;
        let _ = global_spawner()?;
        if config.spin_ns != 0 {
            let _ = tsc_ticks_per_ns_q16();
        }
        let _ = host_mxcsr_mask();
        let _ = has_kernel_fsgsbase();

        let mut config = config;
        config.stub_pool_size = config
            .stub_pool_size
            .min(SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        let ut_index = Arc::default();
        let stub_pool = StubPool::new(config.stub_pool_size, config, Arc::clone(&ut_index));

        Ok(Self {
            registry,
            config,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: ShardedMap::new(),
            vcpus: ShardedMap::new(),
            ut_index,
            dying: DyingStubs::default(),
            stub_pool,
            #[cfg(test)]
            destroy_fast_count: AtomicU64::new(0),
            #[cfg(test)]
            destroy_fallback_count: AtomicU64::new(0),
            #[cfg(test)]
            destroy_shared_blocking_count: AtomicU64::new(0),
        })
    }

    /// Return the active [`SeccompTrapConfig`].
    pub fn config(&self) -> SeccompTrapConfig {
        self.config
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the OS PID of the stub process backing `space`, if it is still alive.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        self.spaces.get(space, space.0 as usize).map(|s| s.pid)
    }

    /// Return the OS PIDs of stubs currently sitting ready in the stub pool.
    #[doc(hidden)]
    pub fn debug_pooled_stub_pids(&self) -> Vec<i32> {
        self.stub_pool
            .as_ref()
            .map(StubPool::pooled_pids)
            .unwrap_or_default()
    }

    /// Return the exact stub virtual layout and PIC section boundaries for `space`.
    /// Intended for white-box sandbox-boundary and adversarial tests.
    #[doc(hidden)]
    pub fn debug_stub_layout(&self, space: SpaceId) -> Option<StubLayout> {
        let stub = self.get_space(space).ok()?;
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        Some(StubLayout {
            stub_base: stub.stub_base,
            code_start: stub.stub_base + STUB_CODE_OFFSET,
            mm_code_start: stub.stub_base + mm_off,
            vcpu_code_start: stub.stub_base + vcpu_off,
            code_end: stub.stub_base + end_off,
            code_map_end: stub.stub_base + STUB_CODE_SIZE,
            mm_req_addr: stub.stub_base + MM_REQ_OFFSET,
            proc_shm_addr: stub.stub_base + PROC_SHM_OFFSET,
            vcpu_shm_addr: stub.stub_base + VCPU_SHM_OFFSET,
            vcpu_shm_stride: VCPU_SHM_STRIDE,
            altstack_addr: stub.stub_base + ALTSTACK_OFFSET,
            altstack_stride: ALTSTACK_STRIDE,
            max_vcpu_threads: MAX_VCPU_THREADS,
            has_fsgsbase: has_kernel_fsgsbase(),
        })
    }

    /// Syscall-site patching counters of `space`.
    #[doc(hidden)]
    pub fn debug_usertrap_stats(&self, space: SpaceId) -> Option<UsertrapStats> {
        self.get_space(space).ok().map(|s| s.ut_stats())
    }

    /// Replace the `MXCSR_MASK` `space`'s stub clamps with (tests of the stub-side clamp).
    #[doc(hidden)]
    pub fn debug_set_stub_mxcsr_mask(&self, space: SpaceId, mask: u32) {
        if let Ok(stub) = self.get_space(space) {
            // SAFETY: `mm_req_ptr` stays mapped for the lifetime of `StubProcess`.
            unsafe { core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).mxcsr_mask, mask) };
        }
    }

    /// Return `(slot, tid)` of every vCPU thread of `space`'s stub.
    #[doc(hidden)]
    pub fn debug_vcpu_threads(&self, space: SpaceId) -> Vec<(u32, i32)> {
        self.get_space(space)
            .map(|s| s.created_threads().map(|t| (t.slot, t.tid)).collect())
            .unwrap_or_default()
    }

    #[inline]
    fn get_space(&self, space: SpaceId) -> Result<Arc<StubProcess>, PlatformError> {
        self.spaces
            .get(space, space.0 as usize)
            .ok_or(PlatformError::InvalidArgument)
    }

    #[inline]
    fn get_vcpu(&self, vcpu: VcpuId) -> Result<Arc<VcpuState>, PlatformError> {
        self.vcpus
            .get(vcpu, vcpu.0 as usize)
            .ok_or(PlatformError::InvalidArgument)
    }

    /// Drop `vcpu`'s live stub-thread ownership in whichever space it last ran in.
    fn release_vcpu(&self, vcpu: VcpuId, state: &VcpuState) {
        let live = {
            let mut vi = state.lock_inner();
            let live = vi.live.take();
            vi.fp_dirty_to_stub = false;
            state.fp_dirty.store(false, Ordering::Release);
            state.live_slot.store(0, Ordering::Relaxed);
            state.live_space.store(0, Ordering::Release);
            live
        };
        if let Some((space_id, slot)) = live
            && let Ok(stub) = self.get_space(space_id)
        {
            stub.clear_fp_owner_if(slot, vcpu);
        }
    }

    /// Store FP state pulled off `(space, slot)` into `owner`'s cache, if still live there.
    fn store_pulled_fp(&self, owner: VcpuId, space: SpaceId, slot: u32, fp: Option<Vec<u8>>) {
        if let Ok(v) = self.get_vcpu(owner) {
            let mut vi = v.lock_inner();
            if vi.live == Some((space, slot)) {
                if let Some(fp) = fp
                    && !vi.fp_dirty_to_stub
                {
                    vi.fp = fp;
                }
                vi.live = None;
                v.live_space.store(0, Ordering::Release);
            }
        }
    }

    /// Export a live address space from Blue for Blue -> Green warden handover.
    ///
    /// Fences the space (`map`/`protect`/`unmap`/`run`/`get_fp_state`/`destroy_address_space`
    /// and cross-space FP pulls from this space return `EBUSY`), ensures slot 0 is ready,
    /// verifies every vCPU thread is idle and parked in `STATE_STUB_READY`, unpatches any
    /// active `Usertrap` syscall sites (restoring original guest pages while preserving
    /// `u.maps` for rollback and export), evicts the stub backing-fd cache via `CMD_CLOSE`,
    /// and duplicates the 5 stub descriptors (`pidfd`, `parent_sock`, `mm_req_fd`,
    /// `rw_shm_fd`, `reply_fd`) while keeping Blue's originals alive so
    /// [`Self::abort_space_handoff`] can roll back cleanly.
    pub fn export_space_live(
        &self,
        space: SpaceId,
    ) -> Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.lifeline_ns == 0 || stub.pidfd.is_none() {
            return Err(PlatformError::Unsupported);
        }
        if let Err(cur) = stub.handover_state.compare_exchange(
            HANDOVER_IDLE,
            HANDOVER_EXPORTING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            return Err(match cur {
                HANDOVER_COMMITTED | HANDOVER_STAGED | HANDOVER_DESTROYING => {
                    PlatformError::InvalidArgument
                }
                _ => PlatformError::Backend(Errno::EBUSY.raw()),
            });
        }

        let res: Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> = (|| {
            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            stub.ensure_slot0_ready()?;

            // Verify no thread is being created and lease every created vCPU thread
            // exclusively so no concurrent `run()` or `get_fp_state()` can touch any slot.
            let leases = {
                let pool = stub.lock_pool();
                if pool.creating {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                let mut leases = Vec::new();
                for t in stub.created_threads() {
                    let Some(lease) = stub.try_lease(t) else {
                        return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                    };
                    leases.push(lease);
                }
                leases
            };
            if leases.is_empty() {
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
            let mut exported_slots = Vec::with_capacity(leases.len());
            for lease in &leases {
                let st = lease.thread.state().load(Ordering::Acquire);
                if st == STATE_STUB_DEAD {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if st != STATE_STUB_READY && st != STATE_STUB_EXIT {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                exported_slots.push(LiveStubSlotV1 {
                    index: lease.thread.slot,
                    tid: lease.thread.tid,
                });
            }

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Restore any usertrap-patched pages back to their original backings and tear
            // down `USERTRAP_TABLE` / `UT_TRAMP_OFFSET` / `UT_FD` so Green needs zero `ut_fd`.
            let ut_maps = stub.ut_unpatch_all_for_export(&self.registry)?;

            let mut mm = stub.lock_mm();
            // Evict every occupied entry in the stub fd cache so Green starts clean.
            for i in 0..FD_CACHE_SLOTS {
                if mm.fd_cache[i].take().is_some() {
                    stub.mm_rpc_locked(
                        &mut mm,
                        CMD_CLOSE,
                        [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                        None,
                    )?;
                }
            }
            mm.next_victim = 0;

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            let pidfd_raw = stub
                .pidfd
                .as_ref()
                .ok_or(PlatformError::Unsupported)?
                .as_raw_fd();

            let fds = vec![
                dup_cloexec_std(pidfd_raw)?,
                dup_cloexec_std(stub.parent_sock.as_raw_fd())?,
                dup_cloexec_std(stub._mm_req_fd.as_raw_fd())?,
                dup_cloexec_std(stub._rw_shm_fd.as_raw_fd())?,
                dup_cloexec_std(stub._reply_fd.as_raw_fd())?,
            ];

            let export = LiveStubExportV1 {
                version: LIVE_STUB_EXPORT_VERSION,
                arch: LIVE_STUB_ARCH_X86_64,
                stub_abi_digest: stub_abi_digest(),
                old_space_id: space.0,
                stub_pid: stub.pid,
                stub_base: stub.stub_base,
                mm_seq: mm.mm_seq,
                lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
                pidfd_idx: 0,
                parent_sock_idx: 1,
                mm_req_fd_idx: 2,
                rw_shm_fd_idx: 3,
                reply_fd_idx: 4,
                slots: exported_slots,
                ut_maps,
            };
            Ok((export, fds))
        })(
        );

        if res.is_ok() {
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
        } else {
            stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
        }
        res
    }

    /// Finalize live handover on Blue after `Commit`: detach `space` from this platform
    /// and drop Blue's mappings/fds without killing or reaping the live stub.
    pub fn commit_space_handoff(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_FENCED,
                HANDOVER_COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        let removed = self.spaces.remove(space, space.0 as usize);
        // Clear any vCPU live-FP pointers referring to `space`.
        for state in self.vcpus.values() {
            let mut vi = state.lock_inner();
            if vi.live.is_some_and(|(s, _)| s == space) {
                vi.live = None;
                state.live_space.store(0, Ordering::Release);
            }
        }
        drop(removed);
        Ok(())
    }

    /// Roll back a fenced live handover on Blue before `Commit`: clear the fence so Blue
    /// can resume running `space` seamlessly.
    pub fn abort_space_handoff(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_FENCED,
                HANDOVER_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(())
    }

    /// Passively validate and stage a live stub space on Green before `Commit`.
    ///
    /// Issues ZERO stub RPCs so Blue's `mm_seq` and slot states remain untouched in case
    /// of rollback. Dropping the returned [`StagedLiveSpace`] closes only Green's
    /// descriptors and mappings without harming Blue's live stub.
    pub fn import_space_live(
        &self,
        export: &LiveStubExportV1,
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> Result<StagedLiveSpace, PlatformError> {
        use std::os::fd::IntoRawFd;

        if export.version != LIVE_STUB_EXPORT_VERSION
            || export.arch != LIVE_STUB_ARCH_X86_64
            || export.lifeline_mode != LIVE_STUB_LIFELINE_SOCKET_PEEK
            || export.stub_abi_digest != stub_abi_digest()
            || export.stub_pid <= 0
            || export.slots.is_empty()
            || export.slots.len() as u64 > MAX_VCPU_THREADS
            || export.ut_maps.len() > MAX_LIVE_STUB_UT_MAPS
        {
            return Err(PlatformError::InvalidArgument);
        }
        if !X86_64_LAYOUT
            .stub_reserved
            .contains_range(export.stub_base, STUB_REGION_SIZE)
            || !export.stub_base.is_multiple_of(STUB_BASE_STEP)
        {
            return Err(PlatformError::InvalidAddress);
        }
        if fds.len() != LIVE_STUB_FD_COUNT {
            return Err(PlatformError::InvalidArgument);
        }

        let indices = [
            export.pidfd_idx,
            export.parent_sock_idx,
            export.mm_req_fd_idx,
            export.rw_shm_fd_idx,
            export.reply_fd_idx,
        ];
        let mut seen = [false; LIVE_STUB_FD_COUNT];
        for &idx in &indices {
            let i = idx as usize;
            if i >= LIVE_STUB_FD_COUNT || seen[i] {
                return Err(PlatformError::InvalidArgument);
            }
            seen[i] = true;
        }
        let mut slots_fd: Vec<Option<OwnedFd>> = fds
            .into_iter()
            .map(|f| Some(OwnedFd::new(f.into_raw_fd())))
            .collect();
        let pidfd = slots_fd[export.pidfd_idx as usize].take().unwrap();
        let parent_sock = slots_fd[export.parent_sock_idx as usize].take().unwrap();
        let mm_req_fd = slots_fd[export.mm_req_fd_idx as usize].take().unwrap();
        let rw_shm_fd = slots_fd[export.rw_shm_fd_idx as usize].take().unwrap();
        let reply_fd = slots_fd[export.reply_fd_idx as usize].take().unwrap();

        // 1. Validate pidfd identity and liveness.
        if parse_pidfd_pid(pidfd.as_raw_fd())? != export.stub_pid {
            return Err(PlatformError::InvalidArgument);
        }
        if pidfd_exited(&pidfd) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        // 2. Validate socket fd type.
        verify_socket_fd(parent_sock.as_raw_fd())?;

        // 3. Validate memfd sizes, types, and exact `/proc/<stub_pid>/maps` inodes/offsets.
        let mm_req_ino = stat_regular_fd(mm_req_fd.as_raw_fd(), MM_REQ_SIZE)?;
        let rw_shm_ino = stat_regular_fd(rw_shm_fd.as_raw_fd(), RW_SHM_SIZE)?;
        let _reply_ino = stat_regular_fd(reply_fd.as_raw_fd(), MM_REPLY_SIZE)?;
        verify_stub_proc_maps(export.stub_pid, export.stub_base, mm_req_ino, rw_shm_ino)?;

        // 4. Map mm_req, rw_shm, and reply memfds RW (`MAP_SHARED`).
        let mm_req = SharedMapping::new(&mm_req_fd, MM_REQ_SIZE)?;
        let rw_shm = SharedMapping::new(&rw_shm_fd, RW_SHM_SIZE)?;
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        let mm_req_ptr = mm_req.addr as *mut MmReqPage;
        let proc_shm_ptr = rw_shm.addr as *mut ProcShm;
        let vcpu_shm_ptr = (rw_shm.addr + PROC_SHM_SIZE) as *mut VcpuShm;

        // 5. Cross-check stub-RO `MmReqPage` header using raw volatile/atomic reads.
        // SAFETY: `mm_req_ptr` is a page-aligned live mapping of `MM_REQ_SIZE`.
        let (ro_mm_seq, ro_stub_pid, ro_ut_shm_base, ro_life_sec, ro_life_nsec) = unsafe {
            (
                raw_atomic(&raw const (*mm_req_ptr).mm_seq).load(Ordering::Acquire),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).stub_pid),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).ut_shm_base),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_sec),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_nsec),
            )
        };
        if ro_mm_seq != export.mm_seq
            || ro_stub_pid != export.stub_pid as u32
            || ro_ut_shm_base != export.stub_base + VCPU_SHM_OFFSET
            || ro_life_sec < 0
            || !(0..1_000_000_000).contains(&ro_life_nsec)
            || (ro_life_sec == 0 && ro_life_nsec == 0)
        {
            return Err(PlatformError::InvalidArgument);
        }

        // 6. Validate optional `ut_maps` (must be sorted, page-aligned, valid guest ranges).
        let mut parsed_ut_maps = std::collections::BTreeMap::new();
        let mut prev_end = 0u64;
        for m in &export.ut_maps {
            if m.start >= m.end
                || m.start < prev_end
                || !m.start.is_multiple_of(X86_64_LAYOUT.page_size)
                || !m.end.is_multiple_of(X86_64_LAYOUT.page_size)
            {
                return Err(PlatformError::InvalidArgument);
            }
            validate_guest_range(&X86_64_LAYOUT, GuestRange::new(m.start, m.end - m.start))?;
            let prot = prot_from_u8(m.prot).ok_or(PlatformError::InvalidArgument)?;
            let src = m.has_src.then_some((RegionId(m.region_id), m.offset));
            parsed_ut_maps.insert(
                m.start,
                MapEntry {
                    end: m.end,
                    src,
                    prot,
                },
            );
            prev_end = m.end;
        }

        // 7. Verify every exported vCPU thread slot belongs to `export.stub_pid` and is ready.
        let thread_slots: Box<[OnceLock<StubThread>]> =
            (0..MAX_VCPU_THREADS).map(|_| OnceLock::new()).collect();
        let mut seen_tids = Vec::with_capacity(export.slots.len());
        for (expected_idx, slot_desc) in export.slots.iter().enumerate() {
            if slot_desc.index != expected_idx as u32
                || slot_desc.tid <= 0
                || seen_tids.contains(&slot_desc.tid)
            {
                return Err(PlatformError::InvalidArgument);
            }
            seen_tids.push(slot_desc.tid);
            if !verify_adopted_vcpu_thread(export.stub_pid, slot_desc.tid) {
                return Err(PlatformError::InvalidArgument);
            }
            let shm = vcpu_shm_ptr.wrapping_add(slot_desc.index as usize);
            // SAFETY: `slot_desc.index < MAX_VCPU_THREADS` lies within `rw_shm`.
            let state = unsafe { raw_atomic(&raw const (*shm).state) }.load(Ordering::Acquire);
            if state == STATE_STUB_DEAD {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            if state != STATE_STUB_READY && state != STATE_STUB_EXIT {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            let _ = thread_slots[expected_idx].set(StubThread {
                slot: slot_desc.index,
                tid: slot_desc.tid,
                shm,
                busy: AtomicBool::new(false),
                ready: AtomicBool::new(true),
                fp_owner: AtomicU32::new(0),
                sigsys_exits: AtomicU64::new(0),
                patched_exits: AtomicU64::new(0),
                ud_exits: AtomicU64::new(0),
                backoff: SpinBackoff::default(),
            });
        }

        // 8. Re-check stub liveness AFTER verifying all slots (prevents PID-recycling race).
        if pidfd_exited(&pidfd) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let imported_lifeline_ns = (ro_life_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ro_life_nsec as u64);
        let ut_on = has_kernel_fsgsbase() && self.config.patch_threshold != 0;
        let ut = ut_on.then(|| {
            Mutex::new(Usertrap {
                maps: parsed_ut_maps,
                ..Usertrap::default()
            })
        });

        let stub = StubProcess {
            pid: export.stub_pid,
            space: SpaceId(0),
            is_child: false,
            // Staged: dropping before `activate` MUST NOT kill Blue's live stub.
            handover_state: AtomicU8::new(HANDOVER_STAGED),
            lifeline_ns: imported_lifeline_ns,
            ut,
            ut_threshold: self.config.patch_threshold,
            ut_index: Arc::clone(&self.ut_index),
            stub_base: export.stub_base,
            pidfd: Some(pidfd),
            reap_lock: Mutex::new(false),
            spin_tsc: ns_to_tsc(self.config.spin_ns),
            spin_adaptive: self.config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            mm_req_ptr,
            proc_shm_ptr,
            vcpu_shm_ptr,
            mm_lock: Mutex::new(MmInner {
                mm_seq: export.mm_seq,
                vcpu_bpf_initialized: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
                stub_gone: false,
            }),
            slot0_init_lock: Mutex::new(()),
            thread_slots,
            threads: AtomicU32::new(export.slots.len() as u32),
            pool: Mutex::new(ThreadPool { creating: false }),
            pool_cv: Condvar::new(),
            waiters: AtomicUsize::new(0),
            _mm_req: mm_req,
            _rw_shm: rw_shm,
            _mm_reply: mm_reply,
            _reply_fd: reply_fd,
            _mm_req_fd: mm_req_fd,
            _rw_shm_fd: rw_shm_fd,
        };

        Ok(StagedLiveSpace { stub })
    }

    /// Activate a [`StagedLiveSpace`] on Green after `Commit`.
    ///
    /// Takes teardown ownership, updates stub-RO spin/usertrap/lifeline config from Green,
    /// drains any stale `KICK_SIG` on every vCPU thread, issues a lightweight no-op MM RPC
    /// (`mprotect(0, 0, 0)`) to verify lock-step MM-thread liveness, and publishes a fresh
    /// [`SpaceId`].
    pub fn activate_live_space(
        &self,
        mut staged: StagedLiveSpace,
    ) -> Result<SpaceId, PlatformError> {
        drop(self.dying.sweep(None));
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        staged.stub.space = id;
        if self.config.handover_lifeline_ns > 0 {
            staged.stub.lifeline_ns = self.config.handover_lifeline_ns;
        }
        let stub = Arc::new(staged.stub);
        // Green now owns teardown after `Commit`.
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_STAGED,
                HANDOVER_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }

        // Apply Green's spin/usertrap/lifeline settings to stub-RO `MmReqPage`.
        // Order the two lifeline volatile stores with a Release fence so the non-zero word
        // lands first; the `CMD_MPROTECT(0, 0, 0)` liveness RPC below immediately wakes
        // Thread 0 so its next sleep always reads the settled pair.
        let (life_sec, life_nsec) = ns_to_timespec(stub.lifeline_ns);
        let ut_on = stub.ut.is_some();
        // SAFETY: Green is now the sole writer of `MmReqPage` after `Commit`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).spin_tsc, stub.spin_tsc);
            core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).ut_on, u32::from(ut_on));
            if life_sec > 0 {
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_sec, life_sec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_nsec, life_nsec);
            } else {
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_nsec, life_nsec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_sec, life_sec);
            }
        }

        // Drain any stale `KICK_SIG (64)` left over from Blue on every vCPU thread.
        for t in stub.created_threads() {
            stub.rpc_drain_kick(t)?;
        }

        // Confirm MM thread is live and in lock-step with `mm_seq` via a zero-length mprotect.
        {
            let mut mm = stub.lock_mm();
            stub.mm_rpc_locked(&mut mm, CMD_MPROTECT, [0, 0, 0, 0, 0, 0], None)?;
        }

        self.spaces.insert(id, id.0 as usize, stub);
        Ok(id)
    }
}

impl Drop for SeccompTrapPlatform {
    fn drop(&mut self) {
        // Stop and join the refill thread and reap all pooled stubs first so no new
        // stub is spawned while live and dying spaces are torn down.
        drop(self.stub_pool.take());
        // Kill and synchronously reap all remaining non-handed-off stub processes.
        let remaining = self.spaces.drain_values();
        for stub in remaining {
            if !stub.skips_teardown() {
                stub.terminate_and_reap();
            }
        }
        drop(self.dying.take_all());
    }
}

impl Platform for SeccompTrapPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: true,
            vcpu_thread_movable: true,
            fp_state: host_xsave().layout(),
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        drop(self.dying.sweep(None));
        let stub = if let Some(mut pooled) = self.stub_pool.as_ref().and_then(StubPool::take) {
            pooled.space = id;
            pooled
        } else {
            StubProcess::spawn(self.config, id, Arc::clone(&self.ut_index))?
        };
        self.spaces.insert(id, id.0 as usize, Arc::new(stub));
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        {
            let stub = self.get_space(space)?;
            if let Err(cur) = stub.handover_state.compare_exchange(
                HANDOVER_IDLE,
                HANDOVER_DESTROYING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                return Err(match cur {
                    HANDOVER_COMMITTED | HANDOVER_STAGED | HANDOVER_DESTROYING => {
                        PlatformError::InvalidArgument
                    }
                    _ => PlatformError::Backend(Errno::EBUSY.raw()),
                });
            }
        }
        let Some(stub) = self.spaces.remove(space, space.0 as usize) else {
            return Err(PlatformError::InvalidArgument);
        };

        // Pull live FP state out of idle vCPU threads before killing the stub. Threads
        // still running guest code are skipped: their `run` returns an error once the stub
        // dies. Every RPC is bounded by `INTERNAL_RPC_TIMEOUT_NS` (B2).
        let owners: Vec<(u32, VcpuId)> = stub
            .created_threads()
            .filter_map(|t| Some((t.slot, t.owner()?)))
            .collect();
        for (slot, owner) in owners {
            let alive = !stub.proc_dead() && !stub.poll_stub_exited();
            let fp = match stub.lease_if_owner(slot, owner, false) {
                Some(lease) if alive => stub.rpc_get_fp(lease.thread).ok(),
                _ => None,
            };
            self.store_pulled_fp(owner, space, slot, fp);
        }

        // The caller may reuse the guest's frames as soon as this returns, so the stub must
        // have lost them by then. It is reaped by a later sweep, unless a concurrent call
        // still holds the stub and needs to see it dead.
        match Arc::try_unwrap(stub) {
            Ok(stub) if stub.revoke_guest_memory_and_kill() => {
                #[cfg(test)]
                self.destroy_fast_count.fetch_add(1, Ordering::Relaxed);
                drop(self.dying.sweep(Some(stub)));
            }
            Ok(stub) => {
                #[cfg(test)]
                self.destroy_fallback_count.fetch_add(1, Ordering::Relaxed);
                drop(stub);
            }
            Err(stub) => {
                #[cfg(test)]
                self.destroy_shared_blocking_count
                    .fetch_add(1, Ordering::Relaxed);
                stub.terminate_and_reap();
            }
        }
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let state = Arc::new(VcpuState::new());
        let id = if cfg.id.0 != 0 {
            if !self
                .vcpus
                .insert_if_absent(cfg.id, cfg.id.0 as usize, state)
            {
                return Err(PlatformError::InvalidArgument);
            }
            cfg.id
        } else {
            loop {
                let cand = VcpuId(self.next_vcpu_id.fetch_add(1, Ordering::Relaxed));
                if cand.0 != 0
                    && self
                        .vcpus
                        .insert_if_absent(cand, cand.0 as usize, Arc::clone(&state))
                {
                    break cand;
                }
            }
        };
        Ok(id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let Some(state) = self.vcpus.remove(vcpu, vcpu.0 as usize) else {
            return Err(PlatformError::InvalidArgument);
        };
        self.release_vcpu(vcpu, &state);
        Ok(())
    }

    fn reset_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let state = self.get_vcpu(vcpu)?;
        self.release_vcpu(vcpu, &state);
        {
            let mut ks = state.lock_kick();
            ks.pending = false;
            state.kick_pending.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        // Keep `resolved._fd_guard` alive across `sendmsg(SCM_RIGHTS)` and the stub `mmap` RPC!
        // A device descriptor never enters the fd cache: `CMD_MMAP` maps it and closes it.
        let (resolved, region) = match src {
            MapSource::Extents(run) => (
                resolve_map_source(&self.registry, &X86_64_LAYOUT, at, src)?,
                Some(run.region),
            ),
            MapSource::Device(dev) => (
                resolve_device_range(&self.registry, &X86_64_LAYOUT, at, dev)?,
                None,
            ),
        };
        let cache_key = region.zip(resolved._fd_guard.as_ref());
        let mut ut = stub.ut.as_ref().map(lock_ut);
        let res = stub.rpc_mmap(
            StubMmapArgs {
                addr: at.start,
                len: at.len,
                prot: prot_to_linux(prot) as u64,
                flags: resolved.flags as u64,
                fd: resolved.fd,
                offset: resolved.file_offset,
            },
            cache_key,
        );
        drop(resolved);
        let end = at.start + at.len;
        if let Some(u) = ut.as_deref_mut() {
            for page in u.changed(at.start, end) {
                if res.is_ok() {
                    stub.ut_forget(u, page, true);
                } else {
                    // The old mapping may still be there: never leave a copy untracked.
                    let _ = stub.ut_restore(u, &self.registry, page);
                }
            }
            // On failure keep the old entries: the old mapping may still be there, and a
            // stale entry only makes `writable_alias` more conservative.
            if res.is_ok() {
                u.remove(at.start, end);
                let src = match src {
                    MapSource::Extents(run) => Some((run.region, run.offset)),
                    MapSource::Device(_) => None,
                };
                u.maps.insert(at.start, MapEntry { end, src, prot });
            }
        }
        drop(ut);
        if res.is_ok()
            && prot.write()
            && let MapSource::Extents(run) = src
        {
            self.ut_drop_aliases(run.region, run.offset, run.offset + run.len);
        }
        res
    }

    // `mprotect` / `munmap` on Thread 0 return only after Linux has flushed the TLB of
    // every CPU running this mm, so no vCPU thread can observe the old mapping afterwards.
    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        let linux_prot = prot_to_linux(prot) as u64;
        let Some(ut) = &stub.ut else {
            return stub.rpc_mprotect(at.start, at.len, linux_prot);
        };
        let end = at.start + at.len;
        let mut u = lock_ut(ut);
        // Patched pages go back to their backing first, whatever the new protection.
        for page in u.changed(at.start, end) {
            stub.ut_restore(&mut u, &self.registry, page)?;
        }
        let res = stub.rpc_mprotect(at.start, at.len, linux_prot);
        let mut written = Vec::new();
        for k in u.carve(at.start, end) {
            let e = u.maps.get_mut(&k).expect("carved entry");
            // On failure Linux may have applied part of it: keep the union.
            e.prot = if res.is_ok() {
                prot
            } else {
                e.prot.union(prot)
            };
            if prot.write()
                && let Some((r, o)) = e.src
            {
                written.push((r, o, o + (e.end - k)));
            }
        }
        drop(u);
        for (r, lo, hi) in written {
            self.ut_drop_aliases(r, lo, hi);
        }
        res
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        let Some(ut) = &stub.ut else {
            return stub.rpc_munmap(at.start, at.len);
        };
        let end = at.start + at.len;
        let mut u = lock_ut(ut);
        let res = stub.rpc_munmap(at.start, at.len);
        for page in u.changed(at.start, end) {
            if res.is_ok() {
                stub.ut_forget(&mut u, page, true);
            } else {
                let _ = stub.ut_restore(&mut u, &self.registry, page);
            }
        }
        if res.is_ok() {
            u.remove(at.start, end);
        }
        res
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }

        // 1. Mark vCPU running & consume a pre-latched kick (without publishing `active`
        //    yet, preventing cross-vCPU spurious kicks — M1).
        if vcpu_state
            .running
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        let _running_guard = RunningGuard(&vcpu_state);
        if vcpu_state.kick_pending.load(Ordering::Acquire) {
            let mut ks = vcpu_state.lock_kick();
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
        }

        // 2. Validate guest registers before touching the stub (M3):
        //    - Reject non-canonical / >= TASK_SIZE_MAX `fs_base` or `gs_base` cleanly.
        if regs.fs_base >= LINUX_TASK_SIZE_MAX || regs.gs_base >= LINUX_TASK_SIZE_MAX {
            return Err(PlatformError::InvalidArgument);
        }
        //    - Non-canonical or kernel `rip` raises `#GP` (`SIGSEGV`, `SI_KERNEL`, `addr=0`).
        if !is_canonical_user_addr(regs.rip) {
            return Ok(Exit::Signal(SignalInfo {
                signo: SIGSEGV,
                code: SI_KERNEL,
                addr: 0,
            }));
        }
        //    - `rip` inside Rule H2 `stub_reserved` is unmapped from the guest's perspective.
        if X86_64_LAYOUT.stub_reserved.contains(regs.rip) {
            return Ok(Exit::Fault {
                addr: regs.rip,
                access: Access::EXEC,
            });
        }

        //    - Single-stepping onto a patched site: run its `mov` here and resume at the
        //      old `syscall` (`#UD`, turned back into the syscall).
        if regs.eflags & eflags::TF != 0
            && let Some(ut) = &stub.ut
            && let Some(&nr) = lock_ut(ut).sites.get(&regs.rip)
        {
            regs.rax = u64::from(nr);
            regs.rip += 5;
        }

        // 3. B6: pull `vcpu`'s live FP state out of another space BEFORE leasing a thread
        //    here, so one operation never holds two thread leases.
        self.pull_fp_from_other_space(vcpu, &vcpu_state, space)?;

        // 4. Execute on a vCPU thread of the target stub.
        self.run_in_stub(vcpu, &vcpu_state, space, &stub, regs)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = host_xsave().size;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let (live, dirty) = {
            let vi = vcpu_state.lock_inner();
            (vi.live, vi.fp_dirty_to_stub)
        };

        if let Some((space_id, slot)) = live
            && !dirty
            && let Ok(stub) = self.get_space(space_id)
        {
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if let Some(lease) = stub.lease_if_owner(slot, vcpu, true) {
                if stub.is_fenced() {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                let live_fp = stub.rpc_get_fp(lease.thread)?;
                out[..sz].copy_from_slice(&live_fp);
                vcpu_state.lock_inner().fp = live_fp;
            } else {
                out[..sz].copy_from_slice(&vcpu_state.lock_inner().fp);
            }
        } else {
            out[..sz].copy_from_slice(&vcpu_state.lock_inner().fp);
        }
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let xs = host_xsave();
        if data.len() < xs.size {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let mut vi = vcpu_state.lock_inner();
        xs.filter(data, xs.guest_mask, &mut vi.fp);
        vi.fp_dirty_to_stub = true;
        vcpu_state.fp_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        // Hold `kick_mu` across the thread-directed `tgkill` (lock order: `kick_mu` ->
        // `reap_lock`) so `run()` exit + `rpc_drain_kick()` can never run before `KICK_SIG`
        // is enqueued on this vCPU's own thread, and never on a reaped stub (B5 + M1).
        let mut ks = vcpu_state.lock_kick();
        if ks.pending {
            return Ok(());
        }
        ks.pending = true;
        vcpu_state.kick_pending.store(true, Ordering::Release);
        if let Some((stub_ptr, tid)) = ks.active {
            // SAFETY: Holding `kick_mu` guarantees `run_in_stub` cannot release the
            // `ThreadLease` or return and drop the `Arc<StubProcess>` backing `stub_ptr`
            // until we release `kick_mu`.
            let stub = unsafe { &*stub_ptr };
            match stub.send_thread_signal(tid, KICK_SIG) {
                Ok(()) => {}
                Err(e) if e == Errno::ESRCH.raw() => {}
                Err(e) => return Err(errno_to_platform_error(e)),
            }
        }
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

impl SeccompTrapPlatform {
    /// Count a `SIGSYS` syscall at its site and patch the site once it is hot.
    fn ut_note_trap(&self, stub: &StubProcess, regs: &UserRegs) {
        let Some(ut) = &stub.ut else {
            return;
        };
        let site = regs.rip.wrapping_sub(7);
        let Ok(nr) = u32::try_from(regs.orig_rax) else {
            return;
        };
        let mut u = lock_ut(ut);
        if nr > UT_MAX_NR || u.sites.contains_key(&site) {
            return;
        }
        if u.hits.len() >= 4096 && !u.hits.contains_key(&site) {
            u.hits.clear();
        }
        let n = u.hits.entry(site).or_insert(0);
        if *n == u32::MAX {
            return;
        }
        *n += 1;
        if *n < stub.ut_threshold {
            return;
        }
        let page = site & !0xfff;
        let backing = u.entry(page).and_then(|(start, e)| {
            let (r, o) = e.src?;
            Some((r, o + (page - start)))
        });
        // A new copy is in the index before the other spaces are checked, so a writable
        // mapping made after the check finds it and drops it (`ut_drop_aliases`).
        let fresh = backing.filter(|_| !u.pages.contains_key(&page));
        if let Some(key) = fresh {
            stub.ut_index.add(key, (stub.space, page));
        }
        let next = match backing.map(|(r, o)| self.ut_writable_elsewhere(stub.space, r, o)) {
            Some(Some(false)) => match stub.ut_patch(&mut u, &self.registry, site, nr) {
                Ok(()) => None,
                Err(_) => Some(u32::MAX),
            },
            Some(None) => Some(0), // another space is busy: count again
            _ => Some(u32::MAX),
        };
        if let Some(key) = fresh
            && !u.pages.contains_key(&page)
        {
            stub.ut_index.remove(key, (stub.space, page));
        }
        match next {
            Some(n) => {
                u.hits.insert(site, n);
            }
            None => {
                u.hits.remove(&site);
            }
        }
    }

    /// Whether the backing page `(region, off)` is mapped writable in another space
    /// (`None` if one of them is busy; the caller holds its own space's state).
    fn ut_writable_elsewhere(&self, me: SpaceId, region: RegionId, off: u64) -> Option<bool> {
        for shard in self.spaces.shards.iter() {
            let guard = shard
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &(id, ref stub) in guard.iter() {
                if id == me {
                    continue;
                }
                let Some(ut) = &stub.ut else {
                    continue;
                };
                match ut.try_lock() {
                    Ok(u) if u.writable_alias(region, off, off + 4096) => return Some(true),
                    Ok(_) => {}
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        if p.into_inner().writable_alias(region, off, off + 4096) {
                            return Some(true);
                        }
                    }
                    Err(std::sync::TryLockError::WouldBlock) => return None,
                }
            }
        }
        Some(false)
    }

    /// `[lo, hi)` of `region` was just mapped writable: drop every patched copy of it.
    fn ut_drop_aliases(&self, region: RegionId, lo: u64, hi: u64) {
        for (space, page) in self.ut_index.hits(region, lo, hi) {
            let Ok(stub) = self.get_space(space) else {
                continue;
            };
            if stub.is_fenced() {
                continue;
            }
            let Some(ut) = &stub.ut else {
                continue;
            };
            let mut u = lock_ut(ut);
            if u.pages
                .get(&page)
                .is_some_and(|pp| pp.key.0 == region && pp.key.1 + 4096 > lo && pp.key.1 < hi)
            {
                let _ = stub.ut_restore(&mut u, &self.registry, page);
            }
        }
    }

    /// Pull `vcpu`'s live FP state out of a different space BEFORE leasing a thread in the
    /// target space, eliminating lease-order deadlocks during concurrent A<->B migrations (B6).
    #[inline]
    fn pull_fp_from_other_space(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        if vcpu_state.fp_dirty.load(Ordering::Acquire) {
            return Ok(());
        }
        let ls = vcpu_state.live_space.load(Ordering::Acquire);
        if ls == 0 || ls == target_space.0 {
            return Ok(());
        }
        self.pull_fp_from_other_space_slow(vcpu, vcpu_state, target_space)
    }

    #[cold]
    #[inline(never)]
    fn pull_fp_from_other_space_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        let (dirty, live) = {
            let vi = vcpu_state.lock_inner();
            (vi.fp_dirty_to_stub, vi.live)
        };
        if dirty {
            return Ok(());
        }
        let Some((other_space, slot)) = live else {
            return Ok(());
        };
        if other_space == target_space {
            return Ok(());
        }
        let Ok(other_stub) = self.get_space(other_space) else {
            return Ok(());
        };
        if other_stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if let Some(lease) = other_stub.lease_if_owner(slot, vcpu, true) {
            if other_stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            let pulled = other_stub.rpc_get_fp(lease.thread)?;
            // Store before releasing: until then the thread holds the only current copy.
            self.store_pulled_fp(vcpu, other_space, slot, Some(pulled));
            #[cfg(test)]
            run_fp_handoff_hook();
            other_stub.set_fp_owner(lease.thread, None);
        }
        Ok(())
    }

    fn run_in_stub(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &Arc<StubProcess>,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let Some(lease) = stub.lease_for_run(vcpu, vcpu_state, space)? else {
            return Ok(Exit::Kicked);
        };

        // Lazily synchronize FP state ONLY on vCPU/thread switch or explicit `set_fp_state`.
        self.sync_fp_on_thread(vcpu, vcpu_state, space, stub, &lease)?;

        // Publish `active` only now that we own the thread; re-check `pending` atomically
        // under `kick_mu` so no kick during lease or FP sync is ever lost (M1).
        {
            let mut ks = vcpu_state.lock_kick();
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
            ks.active = Some((core::ptr::from_ref(stub.as_ref()), lease.thread.tid));
        }
        // Declared after `lease` so even on unwind `ks.active` is cleared under `kick_mu`
        // before `lease` is released and before `run_in_stub` returns.
        let mut active_guard = ActiveGuard::new(vcpu_state);

        let t = lease.thread;
        stub.write_resume_cmd(t, regs);
        stub.signal_cmd(t);
        let result = stub.wait_for_guest_exit(t).and_then(|()| {
            let (exit_kind, signo, code, addr, err, trapno) = stub.read_exit_state(t, regs);
            match exit_kind {
                EXIT_SYSCALL => {
                    t.sigsys_exits.fetch_add(1, Ordering::Relaxed);
                    self.ut_note_trap(stub, regs);
                    Ok(Exit::Syscall)
                }
                EXIT_SYSCALL_PATCHED => {
                    t.patched_exits.fetch_add(1, Ordering::Relaxed);
                    Ok(Exit::Syscall)
                }
                EXIT_SIGNAL if signo == SIGILL && stub.ut_fix_sigill(regs) => {
                    t.ud_exits.fetch_add(1, Ordering::Relaxed);
                    Ok(Exit::Syscall)
                }
                EXIT_FAULT => {
                    stub.ut_rewind(regs);
                    Ok(Exit::Fault {
                        addr,
                        access: decode_x86_fault_access(trapno, err),
                    })
                }
                EXIT_SIGNAL => {
                    stub.ut_rewind(regs);
                    Ok(Exit::Signal(SignalInfo { signo, code, addr }))
                }
                EXIT_KICKED => Ok(Exit::Kicked),
                _ => {
                    // Invalid `sig_exit_kind` indicates corrupted/forged SHM; kill fail-closed.
                    stub.terminate_and_reap();
                    Err(PlatformError::Backend(Errno::EIO.raw()))
                }
            }
        });

        // Clear `active` BEFORE releasing the lease (B5 + M1). If `kick()` raced with a
        // non-Kicked exit, leave `pending` set so the next `run()` returns `Exit::Kicked`, and
        // drain any queued `KICK_SIG (64)` so it can never reach the next vCPU on this thread.
        let kick_fired = {
            let mut ks = vcpu_state.lock_kick();
            ks.active = None;
            active_guard.disarm();
            let was_pending = ks.pending;
            if matches!(result, Ok(Exit::Kicked)) {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
            }
            was_pending
        };
        if kick_fired && !matches!(result, Ok(Exit::Kicked)) && result.is_ok() {
            let _ = stub.rpc_drain_kick(t);
        }

        result
    }

    #[inline]
    fn sync_fp_on_thread(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        lease: &ThreadLease<'_>,
    ) -> Result<(), PlatformError> {
        // Hot path: same vCPU, same thread, FP untouched by warden -> zero syscalls,
        // zero `vcpu_state.inner` lock, zero XSAVE buffer copy!
        if lease.thread.owner() == Some(vcpu) && !vcpu_state.fp_dirty.load(Ordering::Acquire) {
            return Ok(());
        }
        self.sync_fp_on_thread_slow(vcpu, vcpu_state, space, stub, lease)
    }

    #[cold]
    #[inline(never)]
    fn sync_fp_on_thread_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        lease: &ThreadLease<'_>,
    ) -> Result<(), PlatformError> {
        let current_owner = lease.thread.owner();
        let fp_to_load = {
            let vi = vcpu_state.lock_inner();
            if current_owner == Some(vcpu) && !vi.fp_dirty_to_stub {
                return Ok(());
            }
            vi.fp.clone()
        };

        // 1. If a DIFFERENT vCPU owns this thread's FPU, save its live FP state first.
        if let Some(other) = current_owner
            && other != vcpu
        {
            let saved = stub.rpc_get_fp(lease.thread)?;
            // Store before releasing: `other` waits for this thread only while it owns it.
            self.store_pulled_fp(other, space, lease.thread.slot, Some(saved));
            #[cfg(test)]
            run_fp_handoff_hook();
            stub.set_fp_owner(lease.thread, None);
        }

        // 2. Push `vcpu`'s FP state into this thread.
        stub.rpc_set_fp(lease.thread, &fp_to_load)?;
        stub.set_fp_owner(lease.thread, Some(vcpu));
        let mut vi = vcpu_state.lock_inner();
        vi.fp = fp_to_load;
        vi.fp_dirty_to_stub = false;
        let now = (space, lease.thread.slot);
        let left = vi.live.replace(now).filter(|&old| old != now);
        vcpu_state.fp_dirty.store(false, Ordering::Release);
        vcpu_state
            .live_slot
            .store(lease.thread.slot, Ordering::Relaxed);
        vcpu_state.live_space.store(space.0, Ordering::Release);
        drop(vi);
        // A new image replaced what the thread left behind holds: free it for other vCPUs.
        if let Some((old_space, old_slot)) = left
            && let Ok(old) = self.get_space(old_space)
        {
            old.clear_fp_owner_if(old_slot, vcpu);
        }
        Ok(())
    }
}

// Keep unused-signal-constant warnings away while documenting handled signal set.
const _: [i32; 7] = [SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG];

#[cfg(test)]
thread_local! {
    /// Runs once on this thread where FP state taken off a stub thread has been stored and
    /// the thread is not yet released.
    static FP_HANDOFF_HOOK: core::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { core::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_fp_handoff_hook() {
    if let Some(hook) = FP_HANDOFF_HOOK.with(|h| h.borrow_mut().take()) {
        hook();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Between the moment FP state is taken off a stub thread and the moment that thread is
    /// released, `get_fp_state` of the vCPU it belonged to returns the taken state, at both
    /// places that take it: the pull out of another space and the take-over of a thread.
    #[test]
    fn fp_taken_off_a_thread_is_stored_before_the_thread_is_released() {
        const XMM0: core::ops::Range<usize> = 160..176;
        const XSTATE_BV: usize = 512;
        const STALE: u8 = 0x5e;

        let plat = Arc::new(SeccompTrapPlatform::new().expect("SeccompTrapPlatform::new"));
        let space = plat.new_address_space().expect("new_address_space");
        let elsewhere = plat.new_address_space().expect("second new_address_space");
        let [a, b] = [1, 2].map(|id| {
            plat.new_vcpu(&VcpuConfig {
                id: VcpuId(id),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu")
        });
        let a_state = plat.get_vcpu(a).expect("vcpu a");
        let b_state = plat.get_vcpu(b).expect("vcpu b");
        let stub = plat.get_space(space).expect("get_space");

        let size = host_xsave().size;
        let mut init = vec![0u8; size];
        plat.get_fp_state(a, &mut init).expect("initial FP state");
        let image = |byte: u8| {
            let mut img = init.clone();
            img[XMM0].fill(byte);
            if host_xsave().has_header() {
                img[XSTATE_BV] |= 0b11;
            }
            img
        };
        // The hook reads `a`'s FP state as another thread could at that moment.
        let read_a_in_hook = || {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (plat, out) = (Arc::clone(&plat), Arc::clone(&seen));
            FP_HANDOFF_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    let mut fp = vec![0u8; size];
                    plat.get_fp_state(a, &mut fp).expect("get_fp_state in hook");
                    *out.lock().expect("seen") = fp;
                }));
            });
            seen
        };
        // `a`'s state goes onto a stub thread; its cached copy then goes stale, as it does
        // once the guest has run.
        let put_a_on_a_thread = |byte: u8| {
            plat.set_fp_state(a, &image(byte)).expect("set_fp_state a");
            let lease = stub
                .lease_for_run(a, &a_state, space)
                .expect("lease")
                .expect("no kick pending");
            plat.sync_fp_on_thread_slow(a, &a_state, space, &stub, &lease)
                .expect("sync a");
            a_state.lock_inner().fp[XMM0].fill(STALE);
            lease
        };

        drop(put_a_on_a_thread(0xa1));
        let seen = read_a_in_hook();
        plat.pull_fp_from_other_space_slow(a, &a_state, elsewhere)
            .expect("pull out of the space");
        assert_eq!(seen.lock().expect("seen")[XMM0], [0xa1; 16], "pull");

        let lease = put_a_on_a_thread(0xa2);
        plat.set_fp_state(b, &image(0xb3)).expect("set_fp_state b");
        let seen = read_a_in_hook();
        plat.sync_fp_on_thread_slow(b, &b_state, space, &stub, &lease)
            .expect("b takes the thread over");
        assert_eq!(seen.lock().expect("seen")[XMM0], [0xa2; 16], "take-over");
        drop(lease);

        plat.destroy_vcpu(a).expect("destroy a");
        plat.destroy_vcpu(b).expect("destroy b");
    }

    /// Exact classic-BPF evaluator matching Linux `seccomp_run_filters` for `seccomp_data`.
    fn eval_bpf(prog: &[SockFilter], nr: u32, arch: u32, ip: u64) -> u32 {
        let mut acc: u32 = 0;
        let mut pc: usize = 0;
        let ip_lo = ip as u32;
        let ip_hi = (ip >> 32) as u32;
        loop {
            let insn = prog[pc];
            match insn.code {
                BPF_LD_W_ABS => {
                    acc = match insn.k {
                        SECCOMP_DATA_NR => nr,
                        SECCOMP_DATA_ARCH => arch,
                        SECCOMP_DATA_IP_LO => ip_lo,
                        SECCOMP_DATA_IP_HI => ip_hi,
                        SECCOMP_DATA_ARG0_LO | SECCOMP_DATA_ARG0_HI | SECCOMP_DATA_ARG3_LO
                        | SECCOMP_DATA_ARG3_HI | SECCOMP_DATA_ARG4_LO | SECCOMP_DATA_ARG4_HI => 0,
                        other => panic!("unexpected BPF_LD_W_ABS offset {other}"),
                    };
                    pc += 1;
                }
                BPF_JMP_JEQ_K => {
                    pc += 1 + if acc == insn.k {
                        insn.jt as usize
                    } else {
                        insn.jf as usize
                    };
                }
                BPF_JMP_JGE_K => {
                    pc += 1 + if acc >= insn.k {
                        insn.jt as usize
                    } else {
                        insn.jf as usize
                    };
                }
                BPF_RET_K => return insn.k,
                other => panic!("unexpected BPF opcode {other:#x}"),
            }
        }
    }

    /// Every instruction from the return of the patched-mode command loop to the guest
    /// resume (the latch check, both resume paths, the slow-resume `ud2`) lies inside
    /// `[__rvisor_stub_ut_tail, __rvisor_stub_ut_tail_end)`, where the signal handler
    /// reports a kick at once instead of latching it.
    #[test]
    fn usertrap_resume_tail_covers_everything_after_the_command_loop() {
        let start = (&raw const __rvisor_stub_code_start) as usize;
        let tail = (&raw const __rvisor_stub_ut_tail) as usize;
        let end = (&raw const __rvisor_stub_ut_tail_end) as usize;
        let slow = (&raw const __rvisor_stub_ut_slow_resume) as usize;
        // SAFETY: All three symbols lie inside the stub's `.text` blob.
        let byte = |a: usize| unsafe { core::ptr::read((a) as *const u8) };
        // The tail starts right after `call rel32` (`e8`) into the command loop.
        assert_eq!(byte(tail - 5), 0xe8);
        let rel = i32::from_le_bytes([
            byte(tail - 4),
            byte(tail - 3),
            byte(tail - 2),
            byte(tail - 1),
        ]);
        let target = tail.wrapping_add_signed(rel as isize);
        assert!(target >= (&raw const __rvisor_stub_vcpu_start) as usize && target < tail);
        // ...and ends with `jmp gs:[ut_ret]` (`65 ff 24 25 disp32`), then the slow-resume `ud2`.
        assert_eq!([byte(slow), byte(slow + 1)], [0x0f, 0x0b]);
        assert_eq!(slow + 2, end);
        assert_eq!(
            [
                byte(slow - 8),
                byte(slow - 7),
                byte(slow - 6),
                byte(slow - 5)
            ],
            [0x65, 0xff, 0x24, 0x25]
        );
        assert!(start < tail && tail < slow);
    }

    #[test]
    fn decode_rpc_i64_and_stub_dead_error_handle_hostile_extremes() {
        assert_eq!(decode_rpc_i64(0), Ok(0));
        assert_eq!(decode_rpc_i64(1), Ok(1));
        assert_eq!(decode_rpc_i64(i64::MAX), Ok(i64::MAX as u64));
        assert_eq!(
            decode_rpc_i64(-(Errno::ENOMEM.raw() as i64)),
            Err(PlatformError::OutOfMemory)
        );
        assert_eq!(
            decode_rpc_i64(-(Errno::EINVAL.raw() as i64)),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(decode_rpc_i64(-1), Err(PlatformError::Backend(1)));
        assert_eq!(decode_rpc_i64(-4095), Err(PlatformError::Backend(4095)));
        assert_eq!(
            decode_rpc_i64(-4096),
            Err(PlatformError::Backend(Errno::EIO.raw()))
        );
        assert_eq!(
            decode_rpc_i64(i64::MIN),
            Err(PlatformError::Backend(Errno::EIO.raw()))
        );

        assert_eq!(
            decode_stub_dead_error(-(Errno::ENOMEM.raw() as i64)),
            PlatformError::OutOfMemory
        );
        assert_eq!(
            decode_stub_dead_error(-(Errno::EINVAL.raw() as i64)),
            PlatformError::InvalidArgument
        );
        assert_eq!(
            decode_stub_dead_error(0),
            PlatformError::Backend(Errno::EIO.raw())
        );
        assert_eq!(
            decode_stub_dead_error(123),
            PlatformError::Backend(Errno::EIO.raw())
        );
        assert_eq!(
            decode_stub_dead_error(-4096),
            PlatformError::Backend(Errno::EIO.raw())
        );
        assert_eq!(
            decode_stub_dead_error(i64::MIN),
            PlatformError::Backend(Errno::EIO.raw())
        );
    }

    #[test]
    fn drain_kick_loop_drains_multiple_queued_rt_kicks_in_one_rpc() {
        let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let stub = plat.get_space(space).expect("get_space");

        // Enqueue 3 real-time KICK_SIG (64) signals on the parked vCPU thread (Linux queues
        // all 3 without coalescing), then invoke `rpc_drain_kick` ONCE.
        {
            let lease = stub
                .lease_for_run(vcpu, &plat.get_vcpu(vcpu).expect("vcpu"), space)
                .expect("lease")
                .expect("no kick pending");
            for _ in 0..3 {
                stub.send_thread_signal(lease.thread.tid, KICK_SIG)
                    .expect("send KICK_SIG");
            }
            stub.rpc_drain_kick(lease.thread).expect("rpc_drain_kick");
        }

        // Now run a single guest `SYS_GETPID`; if any of the 3 queued `KICK_SIG` instances
        // survived `.Lst_cmd_drain_kick_loop`, `run()` would return `Exit::Kicked` instead!
        use rvisor_kernel_core::Host;
        let host = crate::LinuxHost::with_registry(plat.registry());
        let mem = host.alloc_backing(4096).expect("alloc_backing");
        let code_va = 0x00d0_0000u64;
        // mov eax, 39 (SYS_GETPID); syscall
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `mem.base` points to 4096 writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), mem.base as *mut u8, code.len());
        }
        plat.map(
            space,
            GuestRange::new(code_va, 4096),
            MapSource::Extents(rvisor_kernel_core::ExtentRun {
                region: mem.id,
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let mut regs =
            <rvisor_kernel_arch::x86_64::X86_64 as rvisor_kernel_arch::Arch>::init_user_regs(
                code_va,
                code_va + 4096,
            );
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Syscall),
            "all 3 queued SIGRTMAX (64) kicks must be drained in a single CMD_DRAIN_KICK RPC"
        );
        assert_eq!(regs.orig_rax, 39);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release_region");
    }

    /// Linux runs every stacked filter and keeps the highest-precedence action
    /// (`KILL_PROCESS` < ... < `TRAP` < `ALLOW` as signed 32-bit values).
    fn eval_stack(progs: &[&[SockFilter]], nr: u32, arch: u32, ip: u64) -> u32 {
        progs
            .iter()
            .map(|p| eval_bpf(p, nr, arch, ip))
            .min_by_key(|&k| k as i32)
            .expect("at least one filter")
    }

    fn patched_mm_bpf(stub_base: u64, has_fsgsbase: bool) -> ([SockFilter; MAX_BPF_INSNS], u16) {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let (mut f, len) = build_mm_bpf(
            0,
            mm_off as u32,
            vcpu_off as u32,
            end_off as u32,
            has_fsgsbase,
        );
        // Simulate exact spawner-child patching.
        f[1].k = (stub_base >> 32) as u32;
        for insn in &mut f[3..=6] {
            insn.k = insn.k.wrapping_add(stub_base as u32);
        }
        (f, len)
    }

    /// The stacked MM-thread + vCPU filters of a vCPU thread enforce exactly the old
    /// single vCPU filter's table: TRAP outside `[vcpu_start + 2 .. code_end)`, the vCPU
    /// allowlist inside it, KILL_PROCESS for anything else inside it.
    #[test]
    fn vcpu_bpf_enforces_exact_ip_bounds_and_disallows_mm_syscalls() {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (17u64 << STUB_BASE_STEP_SHIFT);

        for has_fsgsbase in [true, false] {
            let (m, m_len) = patched_mm_bpf(stub_base, has_fsgsbase);
            let (v, v_len) = build_vcpu_bpf(stub_base, vcpu_off as u32, end_off as u32);
            let stack: [&[SockFilter]; 2] = [&m[..m_len as usize], &v[..v_len as usize]];
            let eval = |nr, arch, ip| eval_stack(&stack, nr, arch, ip);

            let vcpu_start = stub_base + vcpu_off;
            let vcpu_end = stub_base + end_off;
            let mm_start = stub_base + mm_off;

            // Outside the vCPU window -> ALWAYS TRAP (even for allowed nrs or foreign arch).
            for ip in [
                0x0040_0002,
                stub_base + 16,
                mm_start + 2,
                mm_start + 8,
                vcpu_start - 1,
                vcpu_start,
                vcpu_start + 1,
                vcpu_end,
                vcpu_end + 1,
                stub_base + STUB_CODE_SIZE - 4,
                (vcpu_start + 8) ^ (1u64 << 32),
            ] {
                for &nr in &[39u32, 15, 9, 56, 157, 205, 130, 131] {
                    assert_eq!(
                        eval(nr, AUDIT_ARCH_X86_64, ip),
                        SECCOMP_RET_TRAP,
                        "expected TRAP for nr={nr} at ip={ip:#x}"
                    );
                }
                assert_eq!(eval(1, 0x4000_0003, ip), SECCOMP_RET_TRAP);
            }
            // The exact `clone` the MM thread uses must also TRAP from a vCPU thread.
            assert_eq!(
                eval_stack(&stack, 56, AUDIT_ARCH_X86_64, mm_start + 8),
                SECCOMP_RET_TRAP
            );

            // Inside [vcpu_start + 2 .. vcpu_end):
            for ip in [vcpu_start + 2, vcpu_start + 16, vcpu_end - 1] {
                for &nr in &[15u32, 202, 128, 231] {
                    assert_eq!(
                        eval(nr, AUDIT_ARCH_X86_64, ip),
                        SECCOMP_RET_ALLOW,
                        "expected ALLOW for vCPU nr={nr} at ip={ip:#x}"
                    );
                }
                assert_eq!(
                    eval(158, AUDIT_ARCH_X86_64, ip),
                    if has_fsgsbase {
                        SECCOMP_RET_KILL_PROCESS
                    } else {
                        SECCOMP_RET_ALLOW
                    }
                );
                for &forbidden in &[3u32, 9, 10, 11, 39, 47, 56, 59, 130, 131, 157, 205, 257] {
                    assert_eq!(
                        eval(forbidden, AUDIT_ARCH_X86_64, ip),
                        SECCOMP_RET_KILL_PROCESS,
                        "expected KILL_PROCESS for forbidden vCPU nr={forbidden} at ip={ip:#x}"
                    );
                }
                assert_eq!(eval(15, 0x4000_0003, ip), SECCOMP_RET_KILL_PROCESS);
            }
        }
    }

    fn patched_standalone_vcpu_bpf(
        stub_base: u64,
        has_fsgsbase: bool,
    ) -> ([SockFilter; MAX_SLOT0_VCPU_BPF_INSNS], u16) {
        let (_, _, vcpu_off, end_off) = stub_section_offsets();
        let (mut f, len) =
            build_standalone_vcpu_bpf(0, vcpu_off as u32, end_off as u32, has_fsgsbase);
        // Simulate exact spawner-child patching.
        f[1].k = (stub_base >> 32) as u32;
        f[3].k = f[3].k.wrapping_add(stub_base as u32);
        f[4].k = f[4].k.wrapping_add(stub_base as u32);
        (f, len)
    }

    /// Slot 0's standalone vCPU filter enforces the exact same policy as stacked
    /// `build_mm_bpf` + `build_vcpu_bpf` for every `(ip, arch, nr)` region.
    #[test]
    fn standalone_slot0_vcpu_bpf_matches_stacked_vcpu_policy() {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (17u64 << STUB_BASE_STEP_SHIFT);
        let mm_start = stub_base + mm_off;
        let vcpu_start = stub_base + vcpu_off;
        let vcpu_end = stub_base + end_off;

        let ips = [
            0x0040_0002,
            stub_base,
            stub_base + 16,
            mm_start,
            mm_start + 2,
            mm_start + 8,
            vcpu_start - 1,
            vcpu_start,
            vcpu_start + 1,
            vcpu_start + 2,
            vcpu_start + 16,
            vcpu_end - 1,
            vcpu_end,
            vcpu_end + 1,
            stub_base + STUB_CODE_SIZE - 4,
            (vcpu_start + 8) ^ (1u64 << 32),
        ];
        let nrs = [
            0u32, 3, 9, 10, 11, 15, 18, 39, 47, 56, 59, 128, 130, 131, 157, 158, 186, 200, 202,
            205, 231, 257, 292,
        ];
        let archs = [AUDIT_ARCH_X86_64, 0x4000_0003];

        for has_fsgsbase in [true, false] {
            let (m, m_len) = patched_mm_bpf(stub_base, has_fsgsbase);
            let (v, v_len) = build_vcpu_bpf(stub_base, vcpu_off as u32, end_off as u32);
            let stack: [&[SockFilter]; 2] = [&m[..m_len as usize], &v[..v_len as usize]];

            let (s, s_len) = patched_standalone_vcpu_bpf(stub_base, has_fsgsbase);
            let standalone = &s[..s_len as usize];

            for &ip in &ips {
                for &arch in &archs {
                    for &nr in &nrs {
                        assert_eq!(
                            eval_bpf(standalone, nr, arch, ip),
                            eval_stack(&stack, nr, arch, ip),
                            "mismatch for has_fsgsbase={has_fsgsbase} ip={ip:#x} arch={arch:#x} nr={nr}"
                        );
                    }
                }
            }
        }
    }

    /// Thread 0 runs under the MM-thread filter alone. With every signal permanently
    /// blocked on Thread 0, a TRAP there kills the process just like KILL_PROCESS.
    #[test]
    fn mm_bpf_enforces_exact_ip_bounds_and_kills_on_any_violation() {
        let (_, mm_off, vcpu_off, _) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (2049u64 << STUB_BASE_STEP_SHIFT);
        let (f, len) = patched_mm_bpf(stub_base, true);
        let prog = &f[..len as usize];

        let mm_start = stub_base + mm_off;
        let mm_end = stub_base + vcpu_off;

        // Outside [mm_start + 2 .. mm_end) (and the vCPU window) -> never ALLOW.
        for ip in [
            0x0040_0002,
            stub_base + 16,
            mm_start,
            mm_start + 1,
            mm_end,
            mm_end + 1,
            (mm_start + 8) ^ (1u64 << 32),
        ] {
            for nr in [9u32, 56, 157, 205] {
                assert_ne!(
                    eval_bpf(prog, nr, AUDIT_ARCH_X86_64, ip),
                    SECCOMP_RET_ALLOW,
                    "MM filter must not ALLOW nr={nr} outside the MM window at ip={ip:#x}"
                );
            }
        }

        // Inside [mm_start + 2 .. mm_end):
        for ip in [mm_start + 2, mm_start + 16, mm_end - 1] {
            for &nr in MM_ALLOWED_SYSCALLS {
                assert_eq!(eval_bpf(prog, nr, AUDIT_ARCH_X86_64, ip), SECCOMP_RET_ALLOW);
            }
            for &forbidden in &[0u32, 1, 15, 59, 128, 158, 257, 317] {
                assert_ne!(
                    eval_bpf(prog, forbidden, AUDIT_ARCH_X86_64, ip),
                    SECCOMP_RET_ALLOW
                );
            }
            assert_ne!(eval_bpf(prog, 9, 0x4000_0003, ip), SECCOMP_RET_ALLOW);
        }
    }

    #[test]
    fn mm_bpf_allows_only_exact_clone_flags_and_set_seccomp_prctl() {
        let (_, mm_off, _, _) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (5u64 << STUB_BASE_STEP_SHIFT);
        let (f, len) = patched_mm_bpf(stub_base, true);
        let prog = &f[..len as usize];
        let ip = stub_base + mm_off + 16;
        let eval_arg0 = |nr: u32, arg0: u32| {
            let mut acc: u32 = 0;
            let mut pc = 0usize;
            loop {
                let insn = prog[pc];
                match insn.code {
                    BPF_LD_W_ABS => {
                        acc = match insn.k {
                            SECCOMP_DATA_NR => nr,
                            SECCOMP_DATA_ARCH => AUDIT_ARCH_X86_64,
                            SECCOMP_DATA_IP_LO => ip as u32,
                            SECCOMP_DATA_IP_HI => (ip >> 32) as u32,
                            SECCOMP_DATA_ARG0_LO => arg0,
                            other => panic!("unexpected offset {other}"),
                        };
                        pc += 1;
                    }
                    BPF_JMP_JEQ_K => {
                        pc += 1 + if acc == insn.k { insn.jt } else { insn.jf } as usize;
                    }
                    BPF_JMP_JGE_K => {
                        pc += 1 + if acc >= insn.k { insn.jt } else { insn.jf } as usize;
                    }
                    BPF_RET_K => return insn.k,
                    other => panic!("unexpected opcode {other:#x}"),
                }
            }
        };
        assert_eq!(eval_arg0(56, VCPU_CLONE_FLAGS as u32), SECCOMP_RET_ALLOW);
        for flags in [
            0x11u32,
            CLONE_THREAD_FLAGS as u32,
            VCPU_CLONE_FLAGS as u32 | 0x0010_0000,
        ] {
            assert_eq!(eval_arg0(56, flags), SECCOMP_RET_TRAP);
        }
        assert_eq!(eval_arg0(18, STUB_REPLY_FD as u32), SECCOMP_RET_ALLOW);
        for fd in [0u32, 1, 2, 3, 16] {
            assert_eq!(eval_arg0(18, fd), SECCOMP_RET_TRAP);
        }
        assert_eq!(eval_arg0(1, STUB_REPLY_FD as u32), SECCOMP_RET_TRAP);
        assert_eq!(eval_arg0(157, PR_SET_SECCOMP), SECCOMP_RET_ALLOW);
        for opt in [1u32, 38, 0x5967_7a00] {
            assert_eq!(eval_arg0(157, opt), SECCOMP_RET_TRAP);
        }
    }

    #[test]
    fn stub_code_memfd_is_readonly_and_sealed_for_pre_6_13_map_shared() {
        const F_GETFL: usize = 3;
        const F_GET_SEALS: usize = 1034;
        const O_ACCMODE: usize = 3;

        let fd = stub_code_memfd().expect("stub_code_memfd").as_raw_fd();
        // SAFETY: `fd` is the live cached stub-code memfd.
        let fl = sys::decode_ret(unsafe {
            sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GETFL, 0)
        })
        .expect("fcntl(F_GETFL)");
        assert_eq!(
            fl & O_ACCMODE,
            sys::O_RDONLY,
            "stub_code_memfd must be O_RDONLY so MAP_SHARED clears VM_MAYWRITE on Linux < 6.13 (#581)"
        );

        // SAFETY: `fd` is a sealed memfd.
        let seals = sys::decode_ret(unsafe {
            sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GET_SEALS, 0)
        })
        .expect("fcntl(F_GET_SEALS)");
        let want_seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL;
        assert_eq!(seals & want_seals, want_seals);

        // SAFETY: `MAP_SHARED | PROT_READ | PROT_EXEC` of the O_RDONLY sealed memfd at an
        // OS-chosen address; unmapped before returning.
        let addr = unsafe {
            sys::mmap(
                0,
                STUB_CODE_SIZE as usize,
                (PROT_READ | PROT_EXEC) as usize,
                MAP_SHARED as usize,
                fd,
                0,
            )
        }
        .expect("MAP_SHARED PROT_READ|PROT_EXEC of O_RDONLY sealed stub_code_memfd");
        // SAFETY: `addr` is our fresh shared mapping of `STUB_CODE_SIZE`.
        let prot_res = unsafe {
            sys::mprotect(
                addr,
                STUB_CODE_SIZE as usize,
                (PROT_READ | PROT_WRITE) as usize,
            )
        };
        // SAFETY: unmap the temporary test mapping.
        let _ = unsafe { sys::munmap(addr, STUB_CODE_SIZE as usize) };
        assert_eq!(
            prot_res,
            Err(Errno::EACCES.raw()),
            "mprotect(PROT_WRITE) on stub_code VMA must fail with EACCES (!VM_MAYWRITE)"
        );
    }

    #[test]
    fn mm_bpf_allows_only_lifeline_recvfrom_with_exact_args() {
        let (_, mm_off, _, _) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (5u64 << STUB_BASE_STEP_SHIFT);
        let (f, len) = patched_mm_bpf(stub_base, true);
        let prog = &f[..len as usize];
        let ip = stub_base + mm_off + 16;
        let eval_args = |nr: u32, a0: u64, a3: u64, a4: u64| {
            let mut acc: u32 = 0;
            let mut pc = 0usize;
            loop {
                let insn = prog[pc];
                match insn.code {
                    BPF_LD_W_ABS => {
                        acc = match insn.k {
                            SECCOMP_DATA_NR => nr,
                            SECCOMP_DATA_ARCH => AUDIT_ARCH_X86_64,
                            SECCOMP_DATA_IP_LO => ip as u32,
                            SECCOMP_DATA_IP_HI => (ip >> 32) as u32,
                            SECCOMP_DATA_ARG0_LO => a0 as u32,
                            SECCOMP_DATA_ARG0_HI => (a0 >> 32) as u32,
                            SECCOMP_DATA_ARG3_LO => a3 as u32,
                            SECCOMP_DATA_ARG3_HI => (a3 >> 32) as u32,
                            SECCOMP_DATA_ARG4_LO => a4 as u32,
                            SECCOMP_DATA_ARG4_HI => (a4 >> 32) as u32,
                            other => panic!("unexpected offset {other}"),
                        };
                        pc += 1;
                    }
                    BPF_JMP_JEQ_K => {
                        pc += 1 + if acc == insn.k { insn.jt } else { insn.jf } as usize;
                    }
                    BPF_JMP_JGE_K => {
                        pc += 1 + if acc >= insn.k { insn.jt } else { insn.jf } as usize;
                    }
                    BPF_RET_K => return insn.k,
                    other => panic!("unexpected opcode {other:#x}"),
                }
            }
        };
        assert_eq!(
            eval_args(
                SYS_RECVFROM_NR,
                STUB_SOCK_FD as u64,
                u64::from(MSG_PEEK_DONTWAIT),
                0
            ),
            SECCOMP_RET_ALLOW
        );
        // Any deviation in fd, upper 32 bits, flags, or src_addr must trap.
        assert_eq!(
            eval_args(SYS_RECVFROM_NR, 4, u64::from(MSG_PEEK_DONTWAIT), 0),
            SECCOMP_RET_TRAP
        );
        assert_eq!(
            eval_args(
                SYS_RECVFROM_NR,
                (1u64 << 32) | STUB_SOCK_FD as u64,
                u64::from(MSG_PEEK_DONTWAIT),
                0
            ),
            SECCOMP_RET_TRAP
        );
        assert_eq!(
            eval_args(SYS_RECVFROM_NR, STUB_SOCK_FD as u64, 0, 0),
            SECCOMP_RET_TRAP
        );
        assert_eq!(
            eval_args(
                SYS_RECVFROM_NR,
                STUB_SOCK_FD as u64,
                (1u64 << 32) | u64::from(MSG_PEEK_DONTWAIT),
                0
            ),
            SECCOMP_RET_TRAP
        );
        assert_eq!(
            eval_args(
                SYS_RECVFROM_NR,
                STUB_SOCK_FD as u64,
                u64::from(MSG_PEEK_DONTWAIT),
                0x1000
            ),
            SECCOMP_RET_TRAP
        );
    }

    #[test]
    fn live_stub_export_v1_roundtrip_and_digest_determinism() {
        let d1 = stub_abi_digest();
        let d2 = stub_abi_digest();
        assert_eq!(d1, d2);
        assert_ne!(d1, [0u8; 32]);

        let export = LiveStubExportV1 {
            version: LIVE_STUB_EXPORT_VERSION,
            arch: LIVE_STUB_ARCH_X86_64,
            stub_abi_digest: d1,
            old_space_id: 42,
            stub_pid: 12345,
            stub_base: STUB_RESERVED_START + (3u64 << STUB_BASE_STEP_SHIFT),
            mm_seq: 9,
            lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
            pidfd_idx: 0,
            parent_sock_idx: 1,
            mm_req_fd_idx: 2,
            rw_shm_fd_idx: 3,
            reply_fd_idx: 4,
            slots: vec![
                LiveStubSlotV1 {
                    index: 0,
                    tid: 12346,
                },
                LiveStubSlotV1 {
                    index: 1,
                    tid: 12347,
                },
            ],
            ut_maps: vec![LiveStubUtMapV1 {
                start: 0x0040_0000,
                end: 0x0040_1000,
                prot: prot_to_u8(Prot::READ.union(Prot::EXEC)),
                has_src: true,
                region_id: 7,
                offset: 0,
            }],
        };
        let bytes = export.to_bytes();
        let decoded = LiveStubExportV1::from_bytes(&bytes).expect("roundtrip decode");
        assert_eq!(decoded, export);

        // Corrupt magic and truncated payload must fail cleanly.
        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xFF;
        assert_eq!(
            LiveStubExportV1::from_bytes(&bad_magic),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            LiveStubExportV1::from_bytes(&bytes[..bytes.len() - 1]),
            Err(PlatformError::InvalidArgument)
        );

        let mut empty_slots = export;
        empty_slots.slots.clear();
        assert_eq!(
            LiveStubExportV1::from_bytes(&empty_slots.to_bytes()),
            Err(PlatformError::InvalidArgument)
        );
    }

    #[test]
    fn sharded_map_supports_insert_collision_remove_and_drain_across_shards() {
        let map: ShardedMap<u64, u64> = ShardedMap::new();
        // Insert 200 keys so multiple keys share each of the 64 shards.
        for k in 1u64..=200 {
            assert!(map.insert_if_absent(k, k as usize, Arc::new(k * 10)));
            assert!(!map.insert_if_absent(k, k as usize, Arc::new(k * 99)));
            assert_eq!(map.get(k, k as usize).as_deref(), Some(&(k * 10)));
        }
        // Overwrite an existing key with `insert`.
        map.insert(65, 65, Arc::new(6500));
        assert_eq!(map.get(65, 65).as_deref(), Some(&6500));
        // Remove half the keys (including collisions inside the same shard).
        for k in (1u64..=200).step_by(2) {
            assert_eq!(
                map.remove(k, k as usize).as_deref(),
                Some(&(if k == 65 { 6500 } else { k * 10 }))
            );
            assert!(map.get(k, k as usize).is_none());
            assert!(map.remove(k, k as usize).is_none());
        }
        let mut snap: Vec<u64> = map.values().into_iter().map(|v| *v).collect();
        snap.sort_unstable();
        let expected: Vec<u64> = (2u64..=200).step_by(2).map(|k| k * 10).collect();
        assert_eq!(snap, expected);
        for k in (2u64..=200).step_by(2) {
            assert_eq!(map.get(k, k as usize).as_deref(), Some(&(k * 10)));
        }
        let mut drained: Vec<u64> = map.drain_values().into_iter().map(|v| *v).collect();
        drained.sort_unstable();
        assert_eq!(drained, expected);
        assert!(map.drain_values().is_empty());
    }

    fn is_our_child(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let rest = stat.rsplit_once(')')?.1.to_owned();
                rest.split_whitespace().nth(1)?.parse::<u32>().ok()
            })
            .is_some_and(|ppid| ppid == std::process::id())
    }

    // Read-only on purpose: a `wait4` here could reap another test's child if the pid was reused.
    fn assert_pid_fully_reaped(pid: i32) {
        assert!(
            !is_our_child(pid),
            "stub pid {pid} still has our pid as ppid in /proc/{pid}/stat"
        );
    }

    fn guest_vma_lines(pid: i32, limit: u64) -> Option<Vec<String>> {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
        if maps.is_empty() {
            return None;
        }
        Some(
            maps.lines()
                .filter(|line| {
                    line.split_once('-')
                        .and_then(|(lo, _)| u64::from_str_radix(lo, 16).ok())
                        .is_some_and(|lo| lo < limit)
                })
                .map(str::to_owned)
                .collect(),
        )
    }

    #[test]
    fn a_range_is_cut_into_back_to_back_pieces_of_bounded_length() {
        const MAX: u64 = MM_RANGE_RPC_MAX_BYTES;
        let pieces = |addr, len| mm_range_pieces(addr, len).collect::<Vec<_>>();
        assert_eq!(pieces(0x1000, 0), [(0x1000, 0)]);
        assert_eq!(pieces(0x1000, 0x1000), [(0x1000, 0x1000)]);
        assert_eq!(pieces(0x1000, MAX), [(0x1000, MAX)]);
        assert_eq!(
            pieces(0x1000, MAX + 0x1000),
            [(0x1000, MAX), (0x1000 + MAX, 0x1000)]
        );
        assert_eq!(
            pieces(0, 3 * MAX - 0x1000),
            [(0, MAX), (MAX, MAX), (2 * MAX, MAX - 0x1000)]
        );
        // The longest range a caller can pass: the pieces tile it exactly.
        let (addr, len) = (0x1000u64, (1u64 << 47) - 0x2000);
        let mut next = addr;
        for (at, piece) in mm_range_pieces(addr, len) {
            assert_eq!(at, next);
            assert!(piece > 0 && piece <= MAX);
            next = at + piece;
        }
        assert_eq!(next, addr + len);
    }

    #[test]
    fn unmap_and_protect_send_a_long_range_in_bounded_pieces() {
        use crate::host::LinuxHost;
        use rvisor_kernel_core::Host;

        const MIB: u64 = 1024 * 1024;
        const SOLID_BASE: u64 = 0x8_0000_0000;
        const SOLID_LEN: u64 = 160 * MIB;
        const SPARSE_BASE: u64 = 0x10_0000_0000;
        const SPARSE_LEN: u64 = 3 * 1024 * MIB;
        const SMALL_LEN: u64 = 256 * 1024;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let solid = host
            .alloc_backing(SOLID_LEN as usize)
            .expect("alloc solid backing");
        let small = host
            .alloc_backing(SMALL_LEN as usize)
            .expect("alloc small backing");
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        let stub = plat.get_space(space).expect("get_space");
        let rpcs = || stub.lock_mm().mm_seq;
        let vmas_in = |lo: u64, len: u64| -> Vec<String> {
            guest_vma_lines(pid, lo + len)
                .expect("live stub must have /proc/pid/maps")
                .into_iter()
                .filter(|line| {
                    line.split_once('-')
                        .and_then(|(start, _)| u64::from_str_radix(start, 16).ok())
                        .is_some_and(|start| start >= lo)
                })
                .collect()
        };

        // One mapping longer than two pieces: `protect` reaches all of it, in three RPCs.
        plat.map(
            space,
            GuestRange::new(SOLID_BASE, SOLID_LEN),
            MapSource::Extents(ExtentRun {
                region: solid.id,
                offset: 0,
                len: SOLID_LEN,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map solid");
        let before = rpcs();
        plat.protect(space, GuestRange::new(SOLID_BASE, SOLID_LEN), Prot::READ)
            .expect("protect solid");
        assert_eq!(
            u64::from(rpcs().wrapping_sub(before)),
            SOLID_LEN.div_ceil(MM_RANGE_RPC_MAX_BYTES)
        );
        let solid_vmas = vmas_in(SOLID_BASE, SOLID_LEN);
        assert!(!solid_vmas.is_empty());
        for line in &solid_vmas {
            let perms = line.split_whitespace().nth(1).expect("perms column");
            assert!(perms.starts_with("r--"), "not read-only: {line}");
        }
        plat.unmap(space, GuestRange::new(SOLID_BASE, SOLID_LEN))
            .expect("unmap solid");
        assert_eq!(vmas_in(SOLID_BASE, SOLID_LEN), Vec::<String>::new());

        // 3 GiB holding one small mapping per MiB, with a mapping right below and right above:
        // one `unmap` removes every one of the first and neither of the second.
        let small_mappings = SPARSE_LEN / MIB;
        let guards = [SPARSE_BASE - SMALL_LEN, SPARSE_BASE + SPARSE_LEN];
        for at in (0..small_mappings)
            .map(|i| SPARSE_BASE + i * MIB)
            .chain(guards)
        {
            plat.map(
                space,
                GuestRange::new(at, SMALL_LEN),
                MapSource::Extents(ExtentRun {
                    region: small.id,
                    offset: 0,
                    len: SMALL_LEN,
                }),
                Prot::READ,
            )
            .expect("map small");
        }
        assert_eq!(
            vmas_in(SPARSE_BASE, SPARSE_LEN).len() as u64,
            small_mappings
        );
        let before = rpcs();
        plat.unmap(space, GuestRange::new(SPARSE_BASE, SPARSE_LEN))
            .expect("unmap sparse");
        assert_eq!(
            u64::from(rpcs().wrapping_sub(before)),
            SPARSE_LEN / MM_RANGE_RPC_MAX_BYTES
        );
        assert_eq!(vmas_in(SPARSE_BASE, SPARSE_LEN), Vec::<String>::new());
        for at in guards {
            assert_eq!(vmas_in(at, SMALL_LEN).len(), 1, "guard at {at:#x}");
        }

        plat.destroy_address_space(space)
            .expect("destroy_address_space");
    }

    #[test]
    fn a_failed_later_piece_ends_the_stub_and_a_failed_first_piece_does_not() {
        use crate::host::LinuxHost;
        use rvisor_kernel_core::Host;

        const BASE: u64 = 0x8_0000_0000;
        const HOLE: u64 = 0x10_0000_0000;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let backing = host
            .alloc_backing(MM_RANGE_RPC_MAX_BYTES as usize)
            .expect("alloc backing");
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        plat.map(
            space,
            GuestRange::new(BASE, MM_RANGE_RPC_MAX_BYTES),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: MM_RANGE_RPC_MAX_BYTES,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map one piece");

        // Nothing is mapped at `HOLE`: the first piece fails and the stub is as it was.
        assert!(
            plat.protect(
                space,
                GuestRange::new(HOLE, 2 * MM_RANGE_RPC_MAX_BYTES),
                Prot::READ
            )
            .is_err()
        );
        assert!(guest_vma_lines(pid, BASE + MM_RANGE_RPC_MAX_BYTES).is_some());
        plat.protect(
            space,
            GuestRange::new(BASE, MM_RANGE_RPC_MAX_BYTES),
            Prot::READ,
        )
        .expect("the stub still answers after a failed first piece");

        // The first piece is mapped and the second is not: the range is applied in part.
        assert!(
            plat.protect(
                space,
                GuestRange::new(BASE, 2 * MM_RANGE_RPC_MAX_BYTES),
                Prot::READ.union(Prot::WRITE)
            )
            .is_err()
        );
        assert_eq!(
            guest_vma_lines(pid, BASE + MM_RANGE_RPC_MAX_BYTES),
            None,
            "the stub outlived a range applied in part"
        );
    }

    #[test]
    fn requests_to_an_ended_stub_fail_without_waiting() {
        use crate::host::LinuxHost;
        use rvisor_kernel_core::Host;
        use std::time::Instant;

        const BASE: u64 = 0x8_0000_0000;
        const LATER: usize = 20;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let backing = host
            .alloc_backing(MM_RANGE_RPC_MAX_BYTES as usize)
            .expect("alloc backing");
        let one_page =
            |space: SpaceId| plat.protect(space, GuestRange::new(BASE, 4096), Prot::READ);
        let gone: Result<(), PlatformError> = Err(PlatformError::Backend(Errno::ESRCH.raw()));
        // Without the note that the stub is gone, each request waits out one 50 ms poll.
        let budget = Duration::from_nanos(FUTEX_POLL_NS as u64 * LATER as u64 / 2);

        // Ended by the platform: a range applied in part.
        let space = plat.new_address_space().expect("new_address_space");
        plat.map(
            space,
            GuestRange::new(BASE, MM_RANGE_RPC_MAX_BYTES),
            MapSource::Extents(ExtentRun {
                region: backing.id,
                offset: 0,
                len: MM_RANGE_RPC_MAX_BYTES,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map one piece");
        one_page(space).expect("the stub answers");
        assert!(
            plat.protect(
                space,
                GuestRange::new(BASE, 2 * MM_RANGE_RPC_MAX_BYTES),
                Prot::READ
            )
            .is_err()
        );
        // Noted by the call that ended it, so not even the next request waits.
        assert!(
            plat.spaces
                .get(space, space.0 as usize)
                .expect("space")
                .lock_mm()
                .stub_gone
        );
        let start = Instant::now();
        for _ in 0..LATER {
            assert_eq!(one_page(space), gone);
        }
        assert!(start.elapsed() < budget, "{:?}", start.elapsed());

        // Ended from outside: one request finds out, at a poll, and the ones after it do not
        // wait.
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        one_page(space).expect_err("nothing is mapped there");
        sys::kill(pid, SIGKILL).expect("kill the stub");
        let deadline = Instant::now() + Duration::from_secs(10);
        while one_page(space) != gone {
            assert!(Instant::now() < deadline, "the killed stub still answers");
        }
        let start = Instant::now();
        for _ in 0..LATER {
            assert_eq!(one_page(space), gone);
        }
        assert!(start.elapsed() < budget, "{:?}", start.elapsed());
    }

    #[test]
    fn destroy_address_space_takes_nonblocking_path_when_unshared() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let code_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc_backing");
        // `mov eax, 39; syscall` (getpid).
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `code_reg.base` is a freshly allocated writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }

        // Unrun space destroyed with no other holder must take the non-blocking path.
        let s1 = plat.new_address_space().expect("new_address_space 1");
        let pid1 = plat.stub_pid(s1).expect("stub_pid 1");
        plat.destroy_address_space(s1)
            .expect("destroy_address_space 1");
        assert_eq!(
            plat.destroy_fast_count.load(Ordering::Relaxed),
            1,
            "expected non-blocking destroy path for unshared space 1"
        );
        assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
            0
        );

        // Space that ran guest code and whose vCPU finished must also take the non-blocking path.
        let s2 = plat.new_address_space().expect("new_address_space 2");
        let pid2 = plat.stub_pid(s2).expect("stub_pid 2");
        plat.map(
            s2,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, s2, &mut regs), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(s2)
            .expect("destroy_address_space 2");
        assert_eq!(
            plat.destroy_fast_count.load(Ordering::Relaxed),
            2,
            "expected non-blocking destroy path for unshared space 2"
        );
        assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
            0
        );

        drop(plat);
        assert_pid_fully_reaped(pid1);
        assert_pid_fully_reaped(pid2);
        host.release_region(code_reg.id).expect("release_region");
    }

    #[test]
    fn destroy_address_space_blocks_when_vcpu_is_running_and_unblocks_run() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;
        use std::time::{Duration, Instant};

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat =
            Arc::new(SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform"));
        let code_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc code backing");
        let data_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc data backing");
        // `mov qword ptr [rdi], 1; .L: jmp .L`
        let code: [u8; 9] = [0x48, 0xc7, 0x07, 0x01, 0x00, 0x00, 0x00, 0xeb, 0xfe];
        // SAFETY: `code_reg.base` is a freshly allocated writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }

        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        plat.map(
            space,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");
        plat.map(
            space,
            GuestRange::new(0x0040_1000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");

        let (tx, rx) = std::sync::mpsc::channel();
        let plat_bg = Arc::clone(&plat);
        let worker = std::thread::spawn(move || {
            let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
            regs.rdi = 0x0040_1000;
            let res = plat_bg.run(vcpu, space, &mut regs);
            let _ = tx.send(res);
        });

        let start = Instant::now();
        // SAFETY: `data_reg.base` is a live, page-aligned `PAGE_SIZE` backing owned by `host`.
        let marker = unsafe { &*(data_reg.base as *const AtomicU64) };
        while marker.load(Ordering::Acquire) == 0 {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "vCPU never entered guest spin loop"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let destroy_start = Instant::now();
        plat.destroy_address_space(space)
            .expect("destroy_address_space while vCPU running");
        assert!(
            destroy_start.elapsed() < Duration::from_secs(5),
            "destroy_address_space hung: {:?}",
            destroy_start.elapsed()
        );
        assert_eq!(
            plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
            1,
            "expected blocking destroy arm while another thread holds the space"
        );
        assert_eq!(plat.destroy_fast_count.load(Ordering::Relaxed), 0);
        assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);

        let run_res = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Platform::run hung after destroy_address_space");
        worker.join().expect("join vCPU thread");
        assert!(
            run_res.is_err(),
            "Platform::run must return Err on destroyed space, got {run_res:?}"
        );

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        drop(plat);
        assert_pid_fully_reaped(pid);
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    }

    #[test]
    fn destroy_address_space_churn_bounds_dying_stubs_and_reaps_all_on_drop() {
        const ROUNDS: usize = 256;
        let plat = SeccompTrapPlatform::new().expect("platform");
        let mut pids = Vec::with_capacity(ROUNDS);

        for _ in 0..ROUNDS {
            let space = plat.new_address_space().expect("new_address_space");
            pids.push(plat.stub_pid(space).expect("stub_pid"));
            plat.destroy_address_space(space)
                .expect("destroy_address_space");
            let queued = plat.dying.len();
            assert!(
                queued <= MAX_DYING_STUBS,
                "dying queue grew to {queued} > MAX_DYING_STUBS ({MAX_DYING_STUBS})"
            );
            let unreaped_children = pids.iter().filter(|&&p| is_our_child(p)).count();
            assert!(
                unreaped_children <= MAX_DYING_STUBS,
                "{unreaped_children} unreaped child stubs > MAX_DYING_STUBS ({MAX_DYING_STUBS})"
            );
        }

        assert_eq!(
            plat.destroy_fast_count.load(Ordering::Relaxed),
            ROUNDS as u64
        );
        assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
            0
        );

        drop(plat);
        for pid in pids {
            assert_pid_fully_reaped(pid);
        }
    }

    #[test]
    fn destroy_address_space_revokes_guest_frames_before_returning() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let code_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc code backing");
        let data_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc data backing");
        let tramp_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc trampoline backing");

        // `mov rax, [rdi]; mov [rdi], rsi; mov eax, 39; syscall`
        let code: [u8; 13] = [
            0x48, 0x8b, 0x07, // mov rax, [rdi]
            0x48, 0x89, 0x37, // mov [rdi], rsi
            0xb8, 0x27, 0x00, 0x00, 0x00, // mov eax, 39
            0x0f, 0x05, // syscall
        ];
        // SAFETY: `code_reg.base` is a freshly allocated writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }
        // SAFETY: `data_reg.base` is a live, page-aligned `PAGE_SIZE` backing owned by `host`.
        let data_word = unsafe { &*(data_reg.base as *const AtomicU64) };

        // Part A: verify the `CMD_MUNMAP(0, stub_base)` step of `revoke_guest_memory_and_kill`
        // revokes every guest VMA (user_mappable and vdso_reserved) and flushes TLBs BEFORE
        // `SIGKILL` is sent.
        let s1 = plat.new_address_space().expect("new_address_space 1");
        let pid1 = plat.stub_pid(s1).expect("stub_pid 1");
        plat.map(
            s1,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code 1");
        plat.map(
            s1,
            GuestRange::new(0x0040_1000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data 1");
        plat.map(
            s1,
            GuestRange::new(X86_64_LAYOUT.sigreturn_trampoline_page, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: tramp_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map tramp 1");

        let vcpu1 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu 1");
        data_word.store(0xdead_beef_cafe_babe, Ordering::Release);
        let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        regs.rdi = 0x0040_1000;
        regs.rsi = 0x1122_3344_5566_7788;
        assert_eq!(plat.run(vcpu1, s1, &mut regs), Ok(Exit::Syscall));
        assert_eq!(data_word.load(Ordering::Acquire), 0x1122_3344_5566_7788);

        let stub_base = {
            let stub = plat.get_space(s1).expect("get_space 1");
            let before =
                guest_vma_lines(pid1, stub.stub_base).expect("live stub must have /proc/pid/maps");
            assert!(
                before.len() >= 3,
                "expected at least 3 guest VMAs before revoke, got {before:?}"
            );
            {
                let mut mm = stub.lock_mm();
                stub.mm_rpc_locked(&mut mm, CMD_MUNMAP, [0, stub.stub_base, 0, 0, 0, 0], None)
                    .expect("CMD_MUNMAP(0, stub_base)");
            }
            let after = guest_vma_lines(pid1, stub.stub_base)
                .expect("stub still alive before SIGKILL must have /proc/pid/maps");
            assert!(
                after.is_empty(),
                "guest VMAs remained after CMD_MUNMAP(0, stub_base): {after:?}"
            );
            stub.stub_base
        };
        let mut regs_after = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        regs_after.rdi = 0x0040_1000;
        assert_eq!(
            plat.run(vcpu1, s1, &mut regs_after),
            Ok(Exit::Fault {
                addr: 0x0040_0000,
                access: Access::EXEC,
            })
        );
        plat.destroy_vcpu(vcpu1).expect("destroy_vcpu 1");
        plat.destroy_address_space(s1)
            .expect("destroy_address_space 1");
        assert_eq!(plat.destroy_fast_count.load(Ordering::Relaxed), 1);
        assert!(stub_base >= X86_64_LAYOUT.guest_max_addr);

        // Part B: end-to-end on the non-blocking `destroy_address_space` path — immediately
        // after return, no guest VMA below `guest_max_addr` can remain in `/proc/{pid}/maps`.
        let s2 = plat.new_address_space().expect("new_address_space 2");
        let pid2 = plat.stub_pid(s2).expect("stub_pid 2");
        plat.map(
            s2,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code 2");
        plat.map(
            s2,
            GuestRange::new(0x0040_1000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: data_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map data 2");
        let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu 2");
        let mut regs2 = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        regs2.rdi = 0x0040_1000;
        regs2.rsi = 0x9988_7766_5544_3322;
        assert_eq!(plat.run(vcpu2, s2, &mut regs2), Ok(Exit::Syscall));
        assert_eq!(data_word.load(Ordering::Acquire), 0x9988_7766_5544_3322);
        plat.destroy_vcpu(vcpu2).expect("destroy_vcpu 2");

        plat.destroy_address_space(s2)
            .expect("destroy_address_space 2");
        assert_eq!(plat.destroy_fast_count.load(Ordering::Relaxed), 2);
        assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
            0
        );
        if let Some(remaining) = guest_vma_lines(pid2, X86_64_LAYOUT.guest_max_addr) {
            assert!(
                remaining.is_empty(),
                "guest VMAs remained after non-blocking destroy_address_space: {remaining:?}"
            );
        }

        drop(plat);
        assert_pid_fully_reaped(pid1);
        assert_pid_fully_reaped(pid2);
        host.release_region(tramp_reg.id).expect("release tramp");
        host.release_region(data_reg.id).expect("release data");
        host.release_region(code_reg.id).expect("release code");
    }

    struct TestChildGuard(Option<std::process::Child>);

    impl Drop for TestChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn wait_for_pool_ready(plat: &SeccompTrapPlatform, target: usize, timeout: Duration) {
        let start = std::time::Instant::now();
        while plat.debug_pooled_stub_pids().len() < target {
            assert!(
                start.elapsed() < timeout,
                "timed out waiting for pool to reach {target} (got {})",
                plat.debug_pooled_stub_pids().len()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn max_backoff_attempts(elapsed: Duration) -> u64 {
        const EXPECTED_INITIAL: Duration = Duration::from_millis(50);
        const EXPECTED_MAX: Duration = Duration::from_secs(2);
        let mut remaining = elapsed;
        let mut delay = EXPECTED_INITIAL;
        // +2 slack for an already-waking retry at measurement start plus timer jitter.
        let mut allowed = 2u64;
        while remaining >= delay {
            remaining -= delay;
            allowed += 1;
            delay = (delay * 2).min(EXPECTED_MAX);
        }
        allowed
    }

    fn wait_child_bounded(
        guard: &mut TestChildGuard,
        timeout: Duration,
    ) -> std::process::ExitStatus {
        let start = std::time::Instant::now();
        let child = guard.0.as_mut().expect("child present");
        loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => {
                    guard.0 = None;
                    return status;
                }
                None => {
                    assert!(
                        start.elapsed() < timeout,
                        "helper child timed out after {timeout:?}"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn stub_pool_no_leak_on_drop_right_after_creation_and_during_refill() {
        const HELPER_ENV: &str = "RVISOR_SYSTRAP_POOL_LEAK_HELPER";
        const PR_SET_CHILD_SUBREAPER: c_int = 36;
        unsafe extern "C" {
            fn prctl(option: c_int, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> c_int;
            fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        }

        if std::env::var_os(HELPER_ENV).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(HELPER_ENV, "1")
                .args([
                    "--exact",
                    "systrap::x86_64::tests::stub_pool_no_leak_on_drop_right_after_creation_and_during_refill",
                    "--nocapture",
                ])
                .spawn()
                .expect("spawn subreaper helper");
            let mut guard = TestChildGuard(Some(child));
            let status = wait_child_bounded(&mut guard, Duration::from_secs(30));
            assert!(status.success(), "pool leak helper failed: {status}");
            return;
        }

        fn count_self_fds() -> usize {
            std::fs::read_dir("/proc/self/fd")
                .expect("read /proc/self/fd")
                .filter_map(Result::ok)
                .count()
        }

        fn count_self_tasks() -> usize {
            std::fs::read_dir("/proc/self/task")
                .expect("read /proc/self/task")
                .filter_map(Result::ok)
                .count()
        }

        fn wait_for_task_count(expected: usize, timeout: Duration) -> usize {
            let start = std::time::Instant::now();
            loop {
                let count = count_self_tasks();
                if count == expected || start.elapsed() >= timeout {
                    return count;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)` takes integer arguments.
        let rc = unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
        assert_eq!(rc, 0, "PR_SET_CHILD_SUBREAPER failed");

        // Warm up process-global singletons (sealed code memfd, raw spawner) before baseline.
        drop(
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(0))
                .expect("warmup platform"),
        );
        let fds_before = count_self_fds();
        let tasks_before = count_self_tasks();

        // 1. Drop immediately after creation.
        for _ in 0..16 {
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default().with_stub_pool_size(2),
            )
            .expect("platform");
            drop(plat);
        }

        // 2. Drop while a refill spawn is actively in flight (or has just populated).
        for _ in 0..16 {
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default().with_stub_pool_size(4),
            )
            .expect("platform");
            let pool = plat.stub_pool.as_ref().expect("pool enabled");
            let start = std::time::Instant::now();
            loop {
                let st = pool.shared.lock();
                if st.in_flight || !st.ready.is_empty() {
                    break;
                }
                drop(st);
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "refill thread never started spawning within 5s"
                );
                if start.elapsed() < Duration::from_millis(10) {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            drop(plat);
        }

        // 3. Drop after full pool, takes, and partial destroys.
        {
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default().with_stub_pool_size(3),
            )
            .expect("platform");
            wait_for_pool_ready(&plat, 3, Duration::from_secs(5));
            // Wait for any already-joined refill thread from step 2 to unlink from /proc/self/task.
            let tasks_during = wait_for_task_count(tasks_before + 1, Duration::from_secs(5));
            assert_eq!(
                tasks_during,
                tasks_before + 1,
                "expected one refill thread while pool is alive: before={tasks_before}, during={tasks_during}"
            );
            let s1 = plat.new_address_space().expect("s1");
            let s2 = plat.new_address_space().expect("s2");
            let _s3 = plat.new_address_space().expect("s3");
            let _s4 = plat.new_address_space().expect("s4");
            plat.destroy_address_space(s1).expect("destroy s1");
            plat.destroy_address_space(s2).expect("destroy s2");
            drop(plat);
        }

        let mut status: c_int = 0;
        // SAFETY: `waitpid(-1, &mut status, WNOHANG)` checks for any remaining child process.
        let wrc = unsafe {
            waitpid(-1, &raw mut status, 1 /* WNOHANG */)
        };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        assert!(
            wrc == -1 && err == Errno::ECHILD.raw(),
            "leaked child/zombie after pool drops: waitpid(-1)={wrc}, errno={err}"
        );
        let fds_after = count_self_fds();
        assert_eq!(
            fds_after, fds_before,
            "fd leak after pool drops: before={fds_before}, after={fds_after}"
        );
        // pthread_join wakes on clear_child_tid before the kernel unlinks the task from /proc/self/task.
        let tasks_after = wait_for_task_count(tasks_before, Duration::from_secs(5));
        assert_eq!(
            tasks_after, tasks_before,
            "thread leak after pool drops: before={tasks_before}, after={tasks_after}"
        );
    }

    #[test]
    fn stub_pool_lifeline_kills_unused_pooled_stubs_on_warden_sigkill() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;

        const HELPER_ENV: &str = "RVISOR_SYSTRAP_POOL_LIFELINE_NS";

        if let Ok(ns_str) = std::env::var(HELPER_ENV) {
            let lifeline_ns: u64 = ns_str.parse().expect("parse lifeline_ns");
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default()
                    .with_stub_pool_size(2)
                    .with_handover_lifeline_ns(lifeline_ns),
            )
            .expect("helper platform");
            wait_for_pool_ready(&plat, 2, Duration::from_secs(5));
            let pids = plat.debug_pooled_stub_pids();
            assert_eq!(pids.len(), 2);
            println!("{} {}", pids[0], pids[1]);
            std::io::stdout().flush().expect("flush");
            // Keep platform alive until parent sends SIGKILL; bounded to prevent orphans.
            std::thread::sleep(Duration::from_secs(30));
            return;
        }

        for lifeline_ns in [0u64, 50_000_000u64] {
            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(HELPER_ENV, lifeline_ns.to_string())
                .args([
                    "--exact",
                    "systrap::x86_64::tests::stub_pool_lifeline_kills_unused_pooled_stubs_on_warden_sigkill",
                    "--nocapture",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn lifeline helper");
            let mut guard = TestChildGuard(Some(child));
            let stdout = guard
                .0
                .as_mut()
                .expect("child")
                .stdout
                .take()
                .expect("piped stdout");
            let (tx, rx) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let parts: Vec<i32> = line
                        .split_whitespace()
                        .filter_map(|t| t.parse().ok())
                        .collect();
                    if parts.len() == 2 {
                        let _ = tx.send(parts);
                        return;
                    }
                    line.clear();
                }
            });
            let pids = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("timed out reading pooled stub pids from helper");

            let pidfds: Vec<OwnedFd> = pids
                .iter()
                .map(|&p| try_pidfd_open(p).expect("pidfd_open pooled stub"))
                .collect();
            for (&pid, pidfd) in pids.iter().zip(&pidfds) {
                assert!(
                    !poll_in(pidfd.as_raw_fd(), 0),
                    "pooled stub {pid} (lifeline_ns={lifeline_ns}) exited before warden SIGKILL"
                );
            }

            // SIGKILL the helper warden and reap it; unused pooled stubs must die via lifeline.
            let mut child = guard.0.take().expect("child");
            child.kill().expect("SIGKILL helper warden");
            let _ = child.wait();
            let _ = reader.join();

            for (&pid, pidfd) in pids.iter().zip(&pidfds) {
                assert!(
                    poll_in(pidfd.as_raw_fd(), 5_000_000_000),
                    "pooled stub {pid} (lifeline_ns={lifeline_ns}) survived warden SIGKILL"
                );
            }
        }
    }

    #[test]
    fn stub_pool_is_bounded_and_never_runs_ahead_of_target() {
        // Target 0: no pool, no refill thread, inline spawn works.
        let plat0 =
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(0))
                .expect("plat0");
        assert!(plat0.stub_pool.is_none());
        assert!(plat0.debug_pooled_stub_pids().is_empty());
        let s0 = plat0.new_address_space().expect("s0");
        let p0 = plat0.stub_pid(s0).expect("p0");
        plat0.destroy_address_space(s0).expect("destroy s0");
        drop(plat0);
        assert_pid_fully_reaped(p0);

        // Cap at MAX_STUB_POOL_SIZE even if struct field is set directly past the cap.
        let over = SeccompTrapConfig {
            stub_pool_size: 20,
            ..SeccompTrapConfig::default()
        };
        let plat_cap = SeccompTrapPlatform::with_config(over).expect("plat_cap");
        assert_eq!(
            plat_cap.config().stub_pool_size,
            SeccompTrapConfig::MAX_STUB_POOL_SIZE
        );
        assert_eq!(
            plat_cap.stub_pool.as_ref().expect("pool").shared.target,
            SeccompTrapConfig::MAX_STUB_POOL_SIZE
        );
        drop(plat_cap);

        // Target 2: stops at target, sleeps without extra attempts, and stays bounded.
        const TARGET: usize = 2;
        let plat = SeccompTrapPlatform::with_config(
            SeccompTrapConfig::default().with_stub_pool_size(TARGET),
        )
        .expect("plat");
        wait_for_pool_ready(&plat, TARGET, Duration::from_secs(5));
        let pool = plat.stub_pool.as_ref().expect("pool");
        let attempts_at_full = {
            let st = pool.shared.lock();
            assert_eq!(st.ready.len(), TARGET);
            assert!(!st.in_flight);
            st.refill_attempts
        };
        std::thread::sleep(Duration::from_millis(60));
        {
            let st = pool.shared.lock();
            assert_eq!(st.ready.len(), TARGET);
            assert!(!st.in_flight);
            assert_eq!(
                st.refill_attempts, attempts_at_full,
                "refill thread ran ahead of target while pool was full"
            );
        }

        let count_live_spaces = || -> usize {
            plat.spaces
                .shards
                .iter()
                .map(|s| {
                    s.0.read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .len()
                })
                .sum()
        };

        let mut all_pids = plat.debug_pooled_stub_pids();
        for _ in 0..24 {
            let space = plat.new_address_space().expect("new_address_space");
            all_pids.push(plat.stub_pid(space).expect("stub_pid"));
            let live = count_live_spaces();
            assert_eq!(live, 1, "expected 1 live space after create");
            let (ready, in_flight) = {
                let st = pool.shared.lock();
                (st.ready.len(), usize::from(st.in_flight))
            };
            let dying = plat.dying.len();
            assert!(
                ready + in_flight <= TARGET,
                "ready+in_flight={} > target={TARGET}",
                ready + in_flight
            );
            assert!(dying <= MAX_DYING_STUBS);
            assert!(
                live + ready + in_flight + dying <= 1 + TARGET + MAX_DYING_STUBS,
                "total tracked stubs {} exceeded bound",
                live + ready + in_flight + dying
            );

            plat.destroy_address_space(space)
                .expect("destroy_address_space");
            let live = count_live_spaces();
            assert_eq!(live, 0, "expected 0 live spaces after destroy");
            let (ready, in_flight) = {
                let st = pool.shared.lock();
                (st.ready.len(), usize::from(st.in_flight))
            };
            let dying = plat.dying.len();
            assert!(ready + in_flight <= TARGET);
            assert!(dying <= MAX_DYING_STUBS);
            assert!(
                live + ready + in_flight + dying <= TARGET + MAX_DYING_STUBS,
                "total tracked stubs {} exceeded bound",
                live + ready + in_flight + dying
            );
        }
        all_pids.extend(plat.debug_pooled_stub_pids());
        drop(plat);
        all_pids.sort_unstable();
        all_pids.dedup();
        for pid in all_pids {
            assert_pid_fully_reaped(pid);
        }
    }

    #[test]
    fn stub_pool_refill_failure_backs_off_and_inline_fallback_works() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default().with_stub_pool_size(2),
        )
        .expect("plat");
        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("backing");
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }

        wait_for_pool_ready(&plat, 2, Duration::from_secs(5));
        let pool = plat.stub_pool.as_ref().expect("pool");
        {
            let mut st = pool.shared.lock();
            st.fail_next_spawns = 100;
        }

        // Drain both ready stubs so refill attempts fail.
        let s1 = plat.new_address_space().expect("s1");
        let s2 = plat.new_address_space().expect("s2");
        let mut pids = vec![
            plat.stub_pid(s1).expect("p1"),
            plat.stub_pid(s2).expect("p2"),
        ];

        // Wait for the refill thread to observe failure and enter backoff.
        let start = std::time::Instant::now();
        let attempts_after_fail = loop {
            let st = pool.shared.lock();
            if st.last_failed {
                break st.refill_attempts;
            }
            drop(st);
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "refill thread never recorded injected failure"
            );
            std::thread::sleep(Duration::from_millis(1));
        };

        // Must back off rather than spin while failing.
        let sleep_start = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(180));
        let attempts_after_sleep = pool.shared.lock().refill_attempts;
        let elapsed = sleep_start.elapsed();
        let max_allowed = max_backoff_attempts(elapsed);
        assert!(
            attempts_after_sleep - attempts_after_fail <= max_allowed,
            "refill thread spun during failure: {} extra attempts in {elapsed:?} (max {max_allowed})",
            attempts_after_sleep - attempts_after_fail
        );

        // Inline spawn still works while refill is failing.
        let s3 = plat.new_address_space().expect("inline s3");
        pids.push(plat.stub_pid(s3).expect("p3"));
        plat.map(
            s3,
            GuestRange::new(0x0040_0000, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map s3");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, s3, &mut regs), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");

        // Clear fault injection; the next take wakes refill immediately and fills the pool.
        pool.shared.lock().fail_next_spawns = 0;
        let s4 = plat.new_address_space().expect("s4 triggers retry");
        pids.push(plat.stub_pid(s4).expect("p4"));
        wait_for_pool_ready(&plat, 2, Duration::from_secs(5));

        let hits_before = pool.shared.lock().take_hits;
        let s5 = plat.new_address_space().expect("s5 from recovered pool");
        pids.push(plat.stub_pid(s5).expect("p5"));
        assert_eq!(pool.shared.lock().take_hits, hits_before + 1);

        for s in [s1, s2, s3, s4, s5] {
            plat.destroy_address_space(s).expect("destroy");
        }
        pids.extend(plat.debug_pooled_stub_pids());
        drop(plat);
        pids.sort_unstable();
        pids.dedup();
        for pid in pids {
            assert_pid_fully_reaped(pid);
        }
        host.release_region(code_reg.id).expect("release");
    }

    #[test]
    fn stub_pool_real_emfile_failure_propagates_inline_error_and_recovers() {
        const HELPER_ENV: &str = "RVISOR_SYSTRAP_POOL_EMFILE_HELPER";
        const RLIMIT_NOFILE: c_int = 7;

        #[repr(C)]
        struct Rlimit {
            rlim_cur: u64,
            rlim_max: u64,
        }
        unsafe extern "C" {
            fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
            fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
        }

        if std::env::var_os(HELPER_ENV).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(HELPER_ENV, "1")
                .args([
                    "--exact",
                    "systrap::x86_64::tests::stub_pool_real_emfile_failure_propagates_inline_error_and_recovers",
                    "--nocapture",
                ])
                .spawn()
                .expect("spawn emfile helper");
            let mut guard = TestChildGuard(Some(child));
            let status = wait_child_bounded(&mut guard, Duration::from_secs(30));
            assert!(status.success(), "emfile helper failed: {status}");
            return;
        }

        let plat =
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(1))
                .expect("plat");
        wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
        let pool = plat.stub_pool.as_ref().expect("pool");

        // Tighten soft RLIMIT_NOFILE (per-process only) and fill up to 2 FDs short of the limit.
        let mut rlim = Rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `rlim` is a valid out-pointer to `Rlimit`.
        assert_eq!(unsafe { getrlimit(RLIMIT_NOFILE, &raw mut rlim) }, 0);
        let cur_open = std::fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .count() as u64;
        let new_soft = (cur_open + 32).min(rlim.rlim_cur);
        let tight = Rlimit {
            rlim_cur: new_soft,
            rlim_max: rlim.rlim_max,
        };
        // SAFETY: `tight` lowers only the soft limit within `rlim_max`.
        assert_eq!(unsafe { setrlimit(RLIMIT_NOFILE, &raw const tight) }, 0);

        let mut fillers = Vec::new();
        while let Ok(f) = std::fs::File::open("/dev/null") {
            fillers.push(f);
        }
        // Leave 2 FDs free (not enough for the 5+ FDs `StubProcess::spawn` needs).
        fillers.pop();
        fillers.pop();

        // Taking the already-booted pooled stub succeeds even at EMFILE.
        let s1 = plat.new_address_space().expect("pooled s1 under EMFILE");
        let pid1 = plat.stub_pid(s1).expect("pid1");

        // Second space misses the empty pool and propagates the inline EMFILE error.
        let err = plat
            .new_address_space()
            .expect_err("inline spawn must fail with EMFILE");
        assert_eq!(err, PlatformError::Backend(Errno::EMFILE.raw()));

        // Wait for refill to fail and confirm it backs off without spinning.
        let start = std::time::Instant::now();
        let attempts_after_fail = loop {
            let st = pool.shared.lock();
            if st.last_failed {
                break st.refill_attempts;
            }
            drop(st);
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        };
        let sleep_start = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(150));
        let attempts_after_sleep = pool.shared.lock().refill_attempts;
        let elapsed = sleep_start.elapsed();
        let max_allowed = max_backoff_attempts(elapsed);
        assert!(
            attempts_after_sleep - attempts_after_fail <= max_allowed,
            "refill thread spun under EMFILE: {} attempts in {elapsed:?} (max {max_allowed})",
            attempts_after_sleep - attempts_after_fail
        );

        // Restore FD headroom; inline spawn works again and wakes the refill thread to recover.
        drop(fillers);
        // SAFETY: restoring original `rlim` read from `getrlimit`.
        let _ = unsafe { setrlimit(RLIMIT_NOFILE, &raw const rlim) };

        let s2 = plat.new_address_space().expect("s2 after EMFILE recovery");
        let pid2 = plat.stub_pid(s2).expect("pid2");
        wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
        let pooled_pid = plat.debug_pooled_stub_pids()[0];

        plat.destroy_address_space(s1).expect("destroy s1");
        plat.destroy_address_space(s2).expect("destroy s2");
        drop(plat);
        assert_pid_fully_reaped(pid1);
        assert_pid_fully_reaped(pid2);
        assert_pid_fully_reaped(pooled_pid);
    }

    #[test]
    fn stub_pool_taken_space_supports_live_handover_and_pooled_stubs_are_not_exported() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        const LIFELINE_NS: u64 = 100_000_000;
        let reg_blue = Arc::new(BackingRegistry::new());
        let host_blue = LinuxHost::with_registry(Arc::clone(&reg_blue));
        let plat_blue = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&reg_blue),
            SeccompTrapConfig::default()
                .with_handover_lifeline_ns(LIFELINE_NS)
                .with_stub_pool_size(2),
        )
        .expect("plat_blue");

        wait_for_pool_ready(&plat_blue, 2, Duration::from_secs(5));
        let initial_pooled = plat_blue.debug_pooled_stub_pids();

        let space_blue = plat_blue.new_address_space().expect("space_blue");
        let handed_pid = plat_blue.stub_pid(space_blue).expect("handed_pid");
        assert!(
            initial_pooled.contains(&handed_pid),
            "expected space_blue pid {handed_pid} to come from pool {initial_pooled:?}"
        );
        wait_for_pool_ready(&plat_blue, 2, Duration::from_secs(5));
        let unused_blue_pooled = plat_blue.debug_pooled_stub_pids();
        assert!(!unused_blue_pooled.contains(&handed_pid));

        let code_reg = host_blue.alloc_backing(PAGE_SIZE as usize).expect("code");
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }
        plat_blue
            .map(
                space_blue,
                GuestRange::new(0x0040_0000, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: code_reg.id,
                    offset: 0,
                    len: PAGE_SIZE,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map");
        let vcpu_blue = plat_blue.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        assert_eq!(export.stub_pid, handed_pid);

        let plat_green = SeccompTrapPlatform::with_registry_and_config(
            Arc::new(BackingRegistry::new()),
            SeccompTrapConfig::default()
                .with_handover_lifeline_ns(LIFELINE_NS)
                .with_stub_pool_size(2),
        )
        .expect("plat_green");
        let staged = plat_green
            .import_space_live(&export, export_fds)
            .expect("import_space_live");
        plat_blue
            .commit_space_handoff(space_blue)
            .expect("commit_space_handoff");
        let space_green = staged.activate(&plat_green).expect("activate");
        let handed_pidfd = try_pidfd_open(handed_pid).expect("pidfd_open handed stub");

        // Dropping Blue reaps its unused pooled stubs without harming the handed-off stub.
        drop(plat_blue);
        for pid in unused_blue_pooled {
            assert_pid_fully_reaped(pid);
        }
        assert!(
            !poll_in(handed_pidfd.as_raw_fd(), 0),
            "handed-off stub died when Blue dropped"
        );

        let vcpu_green = plat_green
            .new_vcpu(&VcpuConfig::default())
            .expect("vcpu_green");
        let mut regs_green = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(
            plat_green.run(vcpu_green, space_green, &mut regs_green),
            Ok(Exit::Syscall)
        );

        plat_green.destroy_vcpu(vcpu_green).expect("destroy_vcpu");
        plat_green
            .destroy_address_space(space_green)
            .expect("destroy_address_space");
        let green_pooled = plat_green.debug_pooled_stub_pids();
        drop(plat_green);
        assert!(
            poll_in(handed_pidfd.as_raw_fd(), 5_000_000_000),
            "handed-off stub did not exit after Green dropped"
        );
        for pid in green_pooled {
            assert_pid_fully_reaped(pid);
        }
        host_blue.release_region(code_reg.id).expect("release");
    }

    #[test]
    fn stub_pool_concurrent_multithreaded_create_run_destroy() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        const THREADS: usize = 4;
        const ITERS_PER_THREAD: usize = 16;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = Arc::new(
            SeccompTrapPlatform::with_registry_and_config(
                Arc::clone(&registry),
                SeccompTrapConfig::default().with_stub_pool_size(2),
            )
            .expect("plat"),
        );
        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("backing");
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }

        wait_for_pool_ready(&plat, 2, Duration::from_secs(5));
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let plat = Arc::clone(&plat);
            let barrier = Arc::clone(&barrier);
            let region = code_reg.id;
            handles.push(std::thread::spawn(move || {
                let mut pids = Vec::with_capacity(ITERS_PER_THREAD);
                barrier.wait();
                for _ in 0..ITERS_PER_THREAD {
                    let space = plat.new_address_space().expect("new_address_space");
                    pids.push(plat.stub_pid(space).expect("stub_pid"));
                    plat.map(
                        space,
                        GuestRange::new(0x0040_0000, PAGE_SIZE),
                        MapSource::Extents(ExtentRun {
                            region,
                            offset: 0,
                            len: PAGE_SIZE,
                        }),
                        Prot::READ.union(Prot::EXEC),
                    )
                    .expect("map");
                    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                    let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
                    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
                    plat.destroy_address_space(space)
                        .expect("destroy_address_space");
                }
                pids
            }));
        }

        let mut all_pids = Vec::new();
        for h in handles {
            all_pids.extend(h.join().expect("worker thread"));
        }
        assert_eq!(
            plat.destroy_fast_count.load(Ordering::Relaxed),
            (THREADS * ITERS_PER_THREAD) as u64
        );
        all_pids.extend(plat.debug_pooled_stub_pids());
        drop(plat);
        all_pids.sort_unstable();
        all_pids.dedup();
        for pid in all_pids {
            assert_pid_fully_reaped(pid);
        }
        host.release_region(code_reg.id).expect("release");
    }

    #[test]
    fn stub_pool_pooled_space_writable_alias_drops_usertrap_patches() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        if !has_kernel_fsgsbase() {
            eprintln!("skipping: no FSGSBASE, patching is off");
            return;
        }

        const CODE_VA: u64 = 0x0100_0000;
        const ALIAS_VA: u64 = 0x0200_0000;
        const SYS_GETPID: u64 = 39;
        let threshold = SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default()
                .with_patch_threshold(threshold)
                .with_stub_pool_size(1),
        )
        .expect("plat");

        wait_for_pool_ready(&plat, 1, Duration::from_secs(5));
        let pooled_pids = plat.debug_pooled_stub_pids();
        let space = plat.new_address_space().expect("pooled space");
        let pid = plat.stub_pid(space).expect("stub pid");
        assert!(
            pooled_pids.contains(&pid),
            "expected pooled stub hit: pid {pid} not in {pooled_pids:?}"
        );

        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
        // `L: mov eax, 39; syscall; jmp L`
        let code: [u8; 9] = [0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf7];
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }

        plat.map(
            space,
            GuestRange::new(CODE_VA, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code");

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let hammer = |n: u32| {
            for _ in 0..n {
                let mut regs = X86_64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                assert_eq!(regs.orig_rax, SYS_GETPID);
            }
        };

        hammer(threshold + 2);
        assert_eq!(
            plat.debug_usertrap_stats(space)
                .expect("usertrap stats")
                .patched_sites,
            1
        );

        let code_mapping = || -> String {
            let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).expect("maps");
            let want = format!("{CODE_VA:08x}-");
            maps.lines()
                .find(|l| l.starts_with(&want))
                .unwrap_or_default()
                .to_owned()
        };
        assert!(code_mapping().contains("rvisor-usertrap"));

        let other = plat.new_address_space().expect("second space");
        let other_pid = plat.stub_pid(other).expect("other pid");
        plat.map(
            other,
            GuestRange::new(ALIAS_VA, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("writable alias in second space");

        assert_eq!(
            plat.debug_usertrap_stats(space)
                .expect("usertrap stats")
                .patched_sites,
            0,
            "writable alias in second space must drop patched site in pooled space"
        );
        assert!(
            !code_mapping().contains("rvisor-usertrap"),
            "pooled space still maps rvisor-usertrap after writable alias"
        );

        hammer(threshold * 2);
        assert_eq!(
            plat.debug_usertrap_stats(space)
                .expect("usertrap stats")
                .patched_sites,
            0,
            "a page with a writable alias is never re-patched"
        );

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(other).expect("destroy other");
        plat.destroy_address_space(space).expect("destroy space");
        let mut pids = vec![pid, other_pid];
        pids.extend(plat.debug_pooled_stub_pids());
        drop(plat);
        pids.sort_unstable();
        pids.dedup();
        for p in pids {
            assert_pid_fully_reaped(p);
        }
        host.release_region(code_reg.id).expect("release");
    }

    #[test]
    fn destroy_address_space_burst_reaches_max_dying_stubs_and_evicts() {
        const EXTRA: usize = 4;
        const TOTAL: usize = MAX_DYING_STUBS + EXTRA;

        for pool_target in [0usize, 2usize] {
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default().with_stub_pool_size(pool_target),
            )
            .expect("plat");
            if pool_target > 0 {
                wait_for_pool_ready(&plat, pool_target, Duration::from_secs(5));
            }

            // Treat no dying stub as exited during `sweep` so `MAX_DYING_STUBS + EXTRA`
            // sequential destroys deterministically trigger `EXTRA` oldest-entry evictions.
            plat.dying.defer_poll_exited.store(true, Ordering::Release);

            let mut pids = Vec::with_capacity(TOTAL);
            for i in 0..TOTAL {
                let s = plat.new_address_space().expect("new_address_space");
                let pid = plat.stub_pid(s).expect("stub_pid");
                pids.push(pid);
                plat.destroy_address_space(s)
                    .expect("destroy_address_space");

                let expected_len = (i + 1).min(MAX_DYING_STUBS);
                let expected_evicted = (i + 1).saturating_sub(MAX_DYING_STUBS) as u64;
                assert_eq!(
                    plat.dying.len(),
                    expected_len,
                    "pool={pool_target} step={i}: dying len"
                );
                assert_eq!(
                    plat.dying.evicted_count(),
                    expected_evicted,
                    "pool={pool_target} step={i}: evicted count"
                );
                if i >= MAX_DYING_STUBS {
                    let expected_oldest = pids[i - MAX_DYING_STUBS];
                    assert_eq!(
                        plat.dying.last_evicted_pid(),
                        expected_oldest,
                        "pool={pool_target} step={i}: evicted stub must be oldest"
                    );
                    assert_pid_fully_reaped(expected_oldest);
                }
            }

            assert_eq!(
                plat.destroy_fast_count.load(Ordering::Relaxed),
                TOTAL as u64,
                "pool={pool_target}: expected all {TOTAL} destroys on fast path"
            );
            assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);
            assert_eq!(
                plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
                0
            );

            // Restore normal exit polling and confirm the remaining `MAX_DYING_STUBS` killed
            // stubs are reaped by normal sweeps with zero further evictions.
            plat.dying.defer_poll_exited.store(false, Ordering::Release);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while plat.dying.len() > 0 {
                drop(plat.dying.sweep(None));
                if plat.dying.len() == 0 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "pool={pool_target}: timed out reaping remaining {} dying stubs",
                    plat.dying.len()
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                plat.dying.evicted_count(),
                EXTRA as u64,
                "pool={pool_target}: normal sweep must not evict"
            );
            for &pid in &pids[EXTRA..] {
                assert_pid_fully_reaped(pid);
            }

            pids.extend(plat.debug_pooled_stub_pids());
            drop(plat);
            pids.sort_unstable();
            pids.dedup();
            for pid in pids {
                assert_pid_fully_reaped(pid);
            }
        }
    }

    #[test]
    fn reset_vcpu_releases_fp_owner_and_space_takes_nonblocking_destroy_path() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
        use rvisor_kernel_core::Host;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry(Arc::clone(&registry)).expect("platform");
        let code_reg = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code: [u8; 7] = [0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), code_reg.base as *mut u8, code.len());
        }

        let space_a = plat.new_address_space().expect("space_a");
        let space_b = plat.new_address_space().expect("space_b");
        let pid_a = plat.stub_pid(space_a).expect("pid_a");
        let pid_b = plat.stub_pid(space_b).expect("pid_b");
        for space in [space_a, space_b] {
            plat.map(
                space,
                GuestRange::new(0x0040_0000, PAGE_SIZE),
                MapSource::Extents(ExtentRun {
                    region: code_reg.id,
                    offset: 0,
                    len: PAGE_SIZE,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map code");
        }

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut regs = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, space_a, &mut regs), Ok(Exit::Syscall));

        let vcpu_state = plat.get_vcpu(vcpu).expect("get_vcpu");
        assert_eq!(vcpu_state.live_space.load(Ordering::Acquire), space_a.0);
        {
            let stub_a = plat.get_space(space_a).expect("stub_a");
            assert_eq!(stub_a.thread(0).and_then(|t| t.owner()), Some(vcpu));
        }

        plat.kick(vcpu).expect("pre-kick");
        plat.reset_vcpu(vcpu).expect("reset_vcpu");

        assert_eq!(vcpu_state.live_space.load(Ordering::Acquire), 0);
        assert_eq!(vcpu_state.live_slot.load(Ordering::Acquire), 0);
        assert!(!vcpu_state.fp_dirty.load(Ordering::Acquire));
        assert!(!vcpu_state.kick_pending.load(Ordering::Acquire));
        assert!(vcpu_state.lock_inner().live.is_none());
        {
            let stub_a = plat.get_space(space_a).expect("stub_a");
            assert_eq!(
                stub_a.thread(0).and_then(|t| t.owner()),
                None,
                "reset_vcpu must clear fp_owner on space_a's stub thread"
            );
        }
        drop(vcpu_state);

        // Destroying space_a must take the non-blocking fast path (no blocking, no fallback).
        plat.destroy_address_space(space_a)
            .expect("destroy space_a");
        assert_eq!(plat.destroy_fast_count.load(Ordering::Relaxed), 1);
        assert_eq!(plat.destroy_fallback_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            plat.destroy_shared_blocking_count.load(Ordering::Relaxed),
            0
        );

        let mut regs_b = X86_64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, space_b, &mut regs_b), Ok(Exit::Syscall));

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space_b)
            .expect("destroy space_b");
        let mut pids = plat.debug_pooled_stub_pids();
        pids.push(pid_a);
        pids.push(pid_b);
        drop(plat);
        pids.sort_unstable();
        pids.dedup();
        for pid in pids {
            assert_pid_fully_reaped(pid);
        }
        host.release_region(code_reg.id).expect("release_region");
    }
}
