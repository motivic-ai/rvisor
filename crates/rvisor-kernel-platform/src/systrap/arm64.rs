//! Linux arm64 (`aarch64`) `SECCOMP_RET_TRAP` (`SeccompTrapPlatform`) execution backend.
//!
//! Architecture overview (strict peer of `systrap/x86_64.rs`):
//! - Each guest [`SpaceId`] owns an isolated stub child process: an MM thread,
//!   a register-only spawner thread, and one vCPU thread per bound vCPU slot
//!   (up to `MAX_VCPU_SLOTS`), each vCPU thread its own thread group sharing the
//!   stub's mm (`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SETTLS | SIGCHLD`,
//!   without `CLONE_THREAD | CLONE_SIGHAND`, so traps on different vCPUs never
//!   share a `siglock`). Each slot is a child of the stub, so the kernel kills
//!   it when its stub dies (`PR_SET_PDEATHSIG(SIGKILL)`, in both normal and
//!   lifeline modes), and the stub ignores `SIGCHLD`, so the kernel reaps a
//!   slot that exits while its stub lives (`do_notify_parent`) without the
//!   stub waiting. On teardown the warden kills every slot and waits, bounded,
//!   for every slot's `pidfd` to report exit before it kills the stub
//!   (`terminate_and_reap`, `revoke_guest_memory_and_kill`): a slot still
//!   exiting when its stub dies is reparented instead. Not covered: a stub that
//!   dies before its slots without the warden having killed it (its slots that
//!   exit after its last thread are reparented to PID 1 or the nearest
//!   subreaper), and whatever a warden that itself dies leaves behind. Because
//!   exited slots are reaped at once, a slot's tid can be reused while its stub
//!   lives: a tid read from `spawn_ret` names a candidate only. vCPUs in one
//!   space run truly
//!   concurrently; MM RPCs serialize only against each other. The entire runtime
//!   footprint (sealed RX PIC assembly text, read-only MM request page and
//!   per-slot user-notif handoff, RW shared-memory control pages, `PROT_NONE`
//!   guard pages, per-slot 64 KiB `sigaltstack`s, MM and spawner stacks) lives
//!   strictly inside [`ARM64_LAYOUT.stub_reserved`]
//!   (`[0x0000_7f00_0000_0000, 0x0001_0000_0000_0000)`, probing 4096 slots at
//!   256 MiB stride in `[0x7f00_0000_0000, 0x8000_0000_0000)`). All mappings
//!   outside the stub window are unmapped before seccomp installation and guest
//!   entry.
//! - Stub processes are forked by a process-lifetime raw-cloned spawner thread
//!   (`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS(0)`)
//!   with a `PROT_NONE` stack guard page, all maskable signals blocked, and
//!   `rseq == NULL`. Zero compiled Rust code executes in the post-clone child
//!   before pivoting to the PIC stub entry inside `stub_reserved`. The child
//!   does NOT share `CLONE_FILES` with the warden, places its Unix socket at
//!   `STUB_SOCK_FD (3)`, closes fds `0, 1, 2`, and runs `close_range(4, ~0, 0)`
//!   (with bounded `RLIMIT_NOFILE` fallback). After boot the warden installs the MM
//!   reply memfd as `STUB_REPLY_FD (4)`; backing fds the MM thread keeps for later maps
//!   live at `FD_CACHE_BASE..+FD_CACHE_SLOTS` (16..80), at warden-chosen numbers.
//!   A device descriptor (`MapSource::Device`) never enters that cache: it comes with its
//!   `CMD_MMAP`, is mapped at exactly `DeviceRange::offset` and is closed again.
//! - The shared PIC stub code `memfd` is populated via `sys::write_all` (never
//!   mapped `MAP_SHARED | PROT_WRITE`, so `i_mmap_writable == 0` permanently
//!   even under concurrent `fork`/`clone`) and sealed with
//!   `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` and re-opened
//!   `O_RDONLY | O_CLOEXEC` via `/proc/self/fd/<fd>` before any stub maps it
//!   `MAP_SHARED | PROT_READ | PROT_EXEC` (`VM_MAYWRITE` cleared without
//!   hitting pre-6.13 `shmem_mmap` `F_SEAL_WRITE` `-EPERM`).
//!   The per-space [`MmReqPage`] (`mm_seq`, `mm_cmd`, `spin_ticks`, `mm_spin_hint`,
//!   `mm_arg0..5`, spawn request, stub pid, no-clone filter) and the per-slot [`SlotRo`]
//!   (`USER_NOTIF` handoff `run_gen`/`notif_gen`/`notif_x0`/`notif_pc`, `spin_hint`)
//!   are likewise mapped `PROT_READ` only in the stub via an `O_RDONLY`
//!   `/proc/self/fd/<fd>` (`VM_MAYWRITE` cleared) and RW in the warden.
//! - Trust: every vCPU of a space can run guest code while the warden waits on any other
//!   stub thread, and all RW stub memory is guest-writable. So nothing that reaches outside
//!   the space comes from RW memory: an MM RPC completes on one byte the MM thread
//!   `pwrite64`s from a sealed-code table into the reply memfd, which the stub never
//!   maps and only the MM filter lets anyone write (only on that fd), the MM thread
//!   reads its inputs only from stub-RO memory and its received fd number is fixed, and
//!   vCPU process identities come from `pidfd_open` plus `/proc/<tid>/status` (`PPid`,
//!   `Tgid`). RW exit reports (`state`, `regs`, `sig_*`) remain guest-forgeable: a
//!   `run()` return does not prove that guest code of the space has stopped, and the
//!   handler's slot (derived from `sp`) can be steered onto a sibling slot. Both only
//!   affect the guest's own vCPUs in that space; confirming either from the kernel costs a
//!   syscall or more per trap. Likewise the MM wake hints (`mm_ack_seq`,
//!   `mm_warden_sleeping`) are RW: a guest that rewrites them can make its own space's MM
//!   RPCs wait out the 50 ms futex poll whenever the warden skips or finishes its spin
//!   (every RPC with `spin_ns = 0`, and up to 1,023 skipped RPCs in a row after timed-out
//!   spins under `adaptive`), never complete one early.
//! - With `SeccompTrapConfig::adaptive` the warden decides every spin from warden memory
//!   ([`SpinBackoff`]) and tells each stub thread per request, in stub-RO memory
//!   (`spin_hint` / `mm_spin_hint`), whether to spin on its next wait, so a guest can
//!   neither change the hint nor make any wait spin past `spin_ticks`.
//! - The PIC stub text is partitioned into three strictly ordered regions, each
//!   terminated with `udf #0` (`0x0000_0000`):
//!   1. Bootstrap-only (`[__rvisor_arm64_stub_code_start .. __rvisor_arm64_stub_mm_start)`):
//!      never included in any runtime seccomp IP allowlist.
//!   2. MM-thread runtime (`[__rvisor_arm64_stub_mm_start .. __rvisor_arm64_stub_vcpu_start)`):
//!      executed exclusively by Thread 0 (all signals permanently blocked, never
//!      runs guest code). Its dedicated seccomp filter requires
//!      `AUDIT_ARCH_AARCH64` and exact `ip_hi == stub_hi && (mm_start + 4) <= ip_lo < vcpu_start`,
//!      allowing ONLY `{futex, mmap, mprotect, munmap, recvmsg, close, dup3, exit_group}`
//!      and `pwrite64` on `STUB_REPLY_FD`,
//!      and killing the process (`SECCOMP_RET_KILL_PROCESS`) otherwise.
//!   3. vCPU-thread runtime (`[__rvisor_arm64_stub_vcpu_start .. __rvisor_arm64_stub_code_end)`):
//!      executed by the spawner and every vCPU thread (runs guest code). Its dedicated seccomp filter is
//!      installed via `SYS_seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_NEW_LISTENER, ...)`:
//!      - Requires `AUDIT_ARCH_AARCH64` (else `SECCOMP_RET_KILL_PROCESS`).
//!      - Inside `ip_hi == stub_hi && (vcpu_start + 4) <= ip_lo < code_end`:
//!        allows ONLY `{rt_sigreturn, futex, rt_sigtimedwait, exit_group, getppid}` plus
//!        exact-argument `clone`, `prctl(PR_SET_PDEATHSIG, SIGKILL)` and `seccomp`
//!        (which each vCPU thread revokes for itself with a stacked no-clone filter),
//!        else `SECCOMP_RET_KILL_PROCESS`.
//!      - Outside that exact window (including guest code, TBI0 tagged PCs such as
//!        `0x0100_0000_0040_0000`, bootstrap code, and MM code):
//!        - Normal guest `svc #0` takes the fast `SECCOMP_RET_TRAP` path.
//!        - Sign-extended and zero-extended `-514` (`-ERESTARTNOHAND`) and `-516`
//!          (`-ERESTART_RESTARTBLOCK`), i.e. `args[0]_hi in {0, 0xFFFF_FFFF}`, stay
//!          on the fast `SECCOMP_RET_TRAP | tag` path (decoded from `siginfo.si_errno`
//!          so warden restores exact `x0` after Linux arm64 `do_signal()` clobbers
//!          it to `-EINTR`). Because `seccomp_run_filters()` picks the minimum action
//!          across stacked filters (`TRAP 0x0003_0000 < ERRNO 0x0005_0000 < USER_NOTIF
//!          0x7FC0_0000`), `SECCOMP_RET_TRAP | tag` also beats outer container
//!          `SECCOMP_RET_ERRNO` filters (Docker default / Kubernetes `RuntimeDefault`).
//!        - ONLY non-trivial upper 32 bits (`args[0]_hi != 0 && args[0]_hi != 0xFFFF_FFFF`,
//!          such as `0x0000_7EFD_FFFF_FDFC`) route to `SECCOMP_RET_USER_NOTIF`, where
//!          the single background `NotifWatcher` thread recovers the exact arbitrary
//!          64-bit `x0` and `svc_pc + 4`. Under an outer container `SECCOMP_RET_ERRNO`
//!          profile, the outer filter can preempt `USER_NOTIF` only if a guest invokes
//!          a container-blocked syscall number with both `args[0]_lo in {-514, -516}`
//!          and a non-trivial `args[0]_hi`.
//! - Asynchronous kicks use `KICK_SIG = 64` (`SIGRTMAX`), strictly above every
//!   synchronous trap signal (`SIGILL=4 .. SIGSYS=31`), with `SA_RESTART` on
//!   both `SIGSYS` and `KICK_SIG`. `.Lst_arm64_cmd_drain_kick_loop` drains all
//!   queued `KICK_SIG (64)` instances until `-EAGAIN`.
//! - Warden and stub exchange registers, fault/signal metadata (`ESR_MAGIC`),
//!   lazy FP/SIMD state (on demand & vCPU switch ONLY — zero 528-byte copy on
//!   hot `run()`), and MM RPCs over raw-pointer-accessed shared memory with zero
//!   `&ShmControl` / `&MmReqPage` aliasing UB.

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::ffi::{c_int, c_void};
use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{
    SEGV_ACCERR, SEGV_MAPERR, SIG_SETMASK, SIGBUS, SIGCHLD, SIGFPE, SIGILL, SIGKILL, SIGSEGV,
    SIGSYS, SIGTRAP,
};
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, Timespec};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, DEFAULT_FP_LAYOUT, FPSIMD_MAGIC, FpState, validate_user_pstate,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use super::SeccompTrapConfig;
use crate::host::{BackingRegistry, OwnedFd};
use crate::ptrace::{
    prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range,
};
use crate::sys;

// ---------------------------------------------------------------------------
// Stub virtual address layout inside ARM64_LAYOUT.stub_reserved
// ---------------------------------------------------------------------------

/// Base of `ARM64_LAYOUT.stub_reserved` (`0x0000_7f00_0000_0000`).
/// Probing 4096 slots at 256 MiB stride covers the lower 1 TiB
/// `[0x0000_7f00_0000_0000, 0x0000_8000_0000_0000)`, staying clear of arm64
/// PIE binaries (`0xaaaa_...`) and high libraries (`0xffff_...`).
const STUB_RESERVED_START: u64 = ARM64_LAYOUT.stub_reserved.start;
/// 256 MiB stride (`1 << 28`) across 4096 aligned slots inside `stub_reserved`.
const STUB_BASE_STEP_SHIFT: u32 = 28;
const STUB_BASE_STEP: u64 = 1u64 << STUB_BASE_STEP_SHIFT;
const STUB_BASE_SLOTS: u64 = 4096;
const STUB_BASE_SLOT_MASK: u64 = STUB_BASE_SLOTS - 1;
/// Probe every 256 MiB slot before giving up.
const STUB_BASE_PROBES: u64 = STUB_BASE_SLOTS;

/// Maximum vCPU threads (slots) per stub; a slot is bound to one vCPU until `destroy_vcpu` or
/// `reset_vcpu`.
const MAX_VCPU_SLOTS: u64 = 1024;

/// Sealed read+exec PIC stub code mapping (`+0x00000..+0x04000`, 16 KiB).
const STUB_CODE_OFFSET: u64 = 0x0_0000;
const STUB_CODE_SIZE: u64 = 0x0_4000;
/// Stub read-only memfd at `+0x04000`: the global [`MmReqPage`] followed by one
/// 128-byte [`SlotRo`] per vCPU slot.
const MM_REQ_OFFSET: u64 = 0x0_4000;
const MM_REQ_SIZE: usize = 0x0_1000;
const SLOT_RO_SHIFT: u32 = 7;
const SLOT_RO_STRIDE: u64 = 1 << SLOT_RO_SHIFT;
const SLOT_RO_OFFSET: u64 = MM_REQ_OFFSET + MM_REQ_SIZE as u64;
const RO_SIZE: usize = MM_REQ_SIZE + (MAX_VCPU_SLOTS * SLOT_RO_STRIDE) as usize;
/// RW shared memfd: the global [`ShmControl`] page followed by one [`VcpuShm`] page per slot.
const SHM_OFFSET: u64 = MM_REQ_OFFSET + RO_SIZE as u64;
const SHM_GLOBAL_SIZE: usize = 0x0_1000;
const SLOT_SHM_SHIFT: u32 = 12;
const SLOT_SHM_STRIDE: u64 = 1 << SLOT_SHM_SHIFT;
const SLOT_SHM_OFFSET: u64 = SHM_OFFSET + SHM_GLOBAL_SIZE as u64;
const SHM_SIZE: usize = SHM_GLOBAL_SIZE + (MAX_VCPU_SLOTS * SLOT_SHM_STRIDE) as usize;
/// 4 KiB `PROT_NONE` guard page below the 32 KiB MM/bootstrap stack.
const STUB_MM_STACK_OFFSET: u64 = SHM_OFFSET + SHM_SIZE as u64 + 0x1000;
const STUB_MM_STACK_SIZE: u64 = 0x0_8000;
const STUB_MM_STACK_TOP: u64 = STUB_MM_STACK_OFFSET + STUB_MM_STACK_SIZE;
/// 4 KiB `PROT_NONE` guard page below the 32 KiB spawner-thread stack.
const STUB_SPAWNER_STACK_OFFSET: u64 = STUB_MM_STACK_TOP + 0x1000;
const STUB_SPAWNER_STACK_SIZE: u64 = 0x0_8000;
const STUB_SPAWNER_STACK_TOP: u64 = STUB_SPAWNER_STACK_OFFSET + STUB_SPAWNER_STACK_SIZE;
/// Per-slot `sigaltstack`s: slot `k` owns `[ALTSTACKS + k * 64 KiB, +64 KiB)`, a 4 KiB
/// `PROT_NONE` guard followed by a 60 KiB stack made RW (MM `mprotect`) when the slot spawns;
/// slot 0's is made RW by the stub bootstrap itself, so its spawn needs no MM RPC.
/// The signal handler recovers `k` from `sp`.
const ALTSTACKS_OFFSET: u64 = 0x0100_0000;
const ALTSTACK_SHIFT: u32 = 16;
const ALTSTACK_STRIDE: u64 = 1 << ALTSTACK_SHIFT;
const ALTSTACK_GUARD: u64 = 0x1000;
const ALTSTACK_SIZE: u64 = ALTSTACK_STRIDE - ALTSTACK_GUARD;
/// Total virtual footprint of one stub process inside `stub_reserved` (80 MiB, reserved
/// `PROT_NONE` and populated lazily).
const STUB_REGION_SIZE: u64 = ALTSTACKS_OFFSET + MAX_VCPU_SLOTS * ALTSTACK_STRIDE;
/// `rt_sigframe` (4,688 bytes) plus a 16-byte frame record, built by a freshly spawned
/// vCPU thread at the top of its altstack so its first `rt_sigreturn` enters the guest.
const FAKE_SIGFRAME_SIZE: u64 = 4704;

/// 48-bit Linux arm64 `TASK_SIZE` (`1 << 48`).
const LINUX_TASK_SIZE_MAX: u64 = 0x0001_0000_0000_0000;

/// Fixed file descriptor number inside the stub process for the Unix socketpair.
const STUB_SOCK_FD: i32 = 3;
/// Stub fd of the MM reply memfd: installed during child bootstrap and never mapped in the
/// stub; the MM thread `pwrite64`s each MM status byte into it.
const STUB_REPLY_FD: i32 = 4;
const _: () = assert!(STUB_SOCK_FD == 3 && STUB_REPLY_FD == 4);
/// Size of the MM reply memfd; the warden reads byte 0.
const MM_REPLY_SIZE: usize = 4096;

/// Raw-cloned spawner thread stack geometry (4 KiB `PROT_NONE` guard + 16 KiB RW stack).
const SPAWNER_GUARD_SIZE: usize = 4096;
const SPAWNER_STACK_SIZE: usize = 16 * 1024;
const SPAWNER_MAP_SIZE: usize = SPAWNER_GUARD_SIZE + SPAWNER_STACK_SIZE;

/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`.
const CLONE_THREAD_FLAGS: usize = sys::CLONE_VM
    | sys::CLONE_FS
    | sys::CLONE_FILES
    | sys::CLONE_SIGHAND
    | sys::CLONE_THREAD
    | sys::CLONE_SETTLS;
/// Exact `clone` flags the stub spawner thread uses for vCPU threads (`movz/movk 0x0008_0711`):
/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SETTLS | SIGCHLD`. Without
/// `CLONE_THREAD | CLONE_SIGHAND` every vCPU thread is its own thread group with its own
/// `sighand`, so SIGSYS delivery and `rt_sigreturn` never contend on one `siglock`; with
/// exit signal `SIGCHLD` and the stub ignoring `SIGCHLD`, Linux auto-reaps each exited slot
/// (`do_notify_parent`) without the stub ever waiting.
const CLONE_VCPU_FLAGS: usize =
    sys::CLONE_VM | sys::CLONE_FS | sys::CLONE_FILES | sys::CLONE_SETTLS | (SIGCHLD as usize);
const _: () = assert!(CLONE_VCPU_FLAGS == 0x0008_0711);

// Exhaustively verify every candidate slot inside `ARM64_LAYOUT.stub_reserved` at compile time:
// - strictly within `stub_reserved` and below `LINUX_TASK_SIZE_MAX`,
// - high 32 bits constant across `[code_start, code_end]` (so seccomp `ip_lo` never wraps 32 bits),
// - guard pages strictly non-overlapping inside `STUB_REGION_SIZE`.
const _: () = {
    assert!(STUB_CODE_OFFSET == 0);
    assert!(STUB_CODE_OFFSET + STUB_CODE_SIZE == MM_REQ_OFFSET);
    assert!(SLOT_RO_OFFSET + MAX_VCPU_SLOTS * SLOT_RO_STRIDE == SHM_OFFSET);
    assert!(SLOT_SHM_OFFSET + MAX_VCPU_SLOTS * SLOT_SHM_STRIDE + 0x1000 == STUB_MM_STACK_OFFSET);
    assert!(STUB_SPAWNER_STACK_TOP <= ALTSTACKS_OFFSET);
    assert!(STUB_REGION_SIZE <= STUB_BASE_STEP);
    assert!(STUB_CODE_SIZE.is_multiple_of(0x1000) && SHM_OFFSET.is_multiple_of(0x1000));
    assert!(ALTSTACKS_OFFSET.is_multiple_of(ALTSTACK_STRIDE));
    assert!(FAKE_SIGFRAME_SIZE.is_multiple_of(16) && FAKE_SIGFRAME_SIZE < ALTSTACK_SIZE);
    assert!(STUB_BASE_SLOTS.is_power_of_two());
    assert!(
        STUB_BASE_SLOTS * STUB_BASE_STEP
            <= ARM64_LAYOUT.stub_reserved.end - ARM64_LAYOUT.stub_reserved.start
    );

    let mut slot = 0u64;
    while slot < STUB_BASE_SLOTS {
        let cand = STUB_RESERVED_START + (slot << STUB_BASE_STEP_SHIFT);
        let code_start = cand + STUB_CODE_OFFSET;
        let code_end = code_start + STUB_CODE_SIZE;
        assert!(cand >= ARM64_LAYOUT.stub_reserved.start);
        assert!(cand + STUB_REGION_SIZE <= ARM64_LAYOUT.stub_reserved.end);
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
/// Sentinel stored in `shm.boot_notif_fd` before Thread 1 publishes its `SECCOMP_FILTER_FLAG_NEW_LISTENER` fd.
const BOOT_NOTIF_FD_PENDING: u32 = u32::MAX;

// vCPU-thread commands (in `ShmControl::cmd`).
const CMD_RESUME: u32 = 1;
const CMD_GET_FP: u32 = 5;
const CMD_SET_FP: u32 = 6;
const CMD_DRAIN_KICK: u32 = 7;

// MM-thread commands (in stub-RO `MmReqPage::mm_cmd`).
const CMD_MMAP: u32 = 2;
const CMD_MPROTECT: u32 = 3;
const CMD_MUNMAP: u32 = 4;
/// Move the `SCM_RIGHTS` fd (always fd 0) to cache fd `mm_arg5`, then map it.
const CMD_MMAP_INSTALL: u32 = 8;
/// Map cache fd `mm_arg5`.
const CMD_MMAP_FD: u32 = 9;
/// Close cache fd `mm_arg5`.
const CMD_CLOSE: u32 = 10;

const EXIT_SYSCALL: u32 = 1;
const EXIT_FAULT: u32 = 2;
const EXIT_SIGNAL: u32 = 3;
const EXIT_KICKED: u32 = 4;
/// Guest `svc #0` with `args[0]_lo == -514 || -516` intercepted via `SECCOMP_RET_USER_NOTIF`
/// and interrupted cleanly with `KICK_SIG (64)` after `NotifWatcher` published `notif_gen == run_gen`.
const EXIT_NOTIF_SYSCALL: u32 = 5;

// ---------------------------------------------------------------------------
// Linux arm64 ABI / syscall / BPF / sealing / seccomp_notif / epoll constants
// ---------------------------------------------------------------------------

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
const PROT_R: u32 = PROT_READ;
const PROT_RX: u32 = PROT_READ | PROT_EXEC;
const PROT_RW: u32 = PROT_READ | PROT_WRITE;

const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;
const SOCK_CLOEXEC: usize = 0x8_0000;
const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_PEEK: usize = 0x02;
const MSG_DONTWAIT: usize = 0x40;
const MSG_PEEK_DONTWAIT: u32 = (MSG_PEEK | MSG_DONTWAIT) as u32;
const MSG_NOSIGNAL: usize = 0x4000;
const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;

const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;

/// Per-iteration futex timeout (50 ms) so warden periodically checks stub liveness
/// and re-issues `FUTEX_WAKE` if a hostile guest cleared `mm_sleeping`/`stub_sleeping`.
const FUTEX_POLL_NS: i64 = 50_000_000;
/// Hard deadline (500 ms) for bounded internal stub RPCs (`STATE_STUB_READY`,
/// `mm_ack_seq`). Internal RPCs normally finish in ~2 µs; exceeding 500 ms
/// indicates a compromised or wedged stub, which warden kills and reaps fail-closed.
const INTERNAL_RPC_TIMEOUT_NS: u64 = 500_000_000;
const MAX_MM_RANGE_RPC_LEN: u64 = 64 * 1024 * 1024;

/// Adaptive spin: after `n` consecutive timed-out spins a waiter skips spinning for
/// its next `2^min(n, SPIN_MAX_LEVEL) - 1` waits.
const SPIN_MAX_LEVEL: u32 = 10;
/// A running vCPU that has not stopped this long after a kick is killed with its space.
const KICK_DEADLINE_NS: u64 = 2_000_000_000;

const RLIMIT_NOFILE: usize = 7;
const FALLBACK_MAX_FD_CAP: u64 = 65_536;

/// Linux `si_code` for seccomp-generated `SIGSYS`.
const SYS_SECCOMP: i32 = 1;

/// Magic number for `struct esr_context` inside arm64 `sigcontext.__reserved`.
const ESR_MAGIC: u32 = 0x4553_5201;

/// Asynchronous vCPU kick signal (`SIGRTMAX = 64`).
///
/// Using `SIGRTMAX (64)` ensures every synchronous fault/trap signal
/// (`SIGILL=4`, `SIGTRAP=5`, `SIGBUS=7`, `SIGFPE=8`, `SIGSEGV=11`, `SIGSYS=31`)
/// has BOTH `SYNCHRONOUS_MASK` priority AND a strictly lower signal number than
/// `KICK_SIG`, so an asynchronous kick can never preempt a synchronous fault or
/// syscall trap.
const KICK_SIG: i32 = 64;
const KICK_SIG_MASK: u64 = 1u64 << ((KICK_SIG - 1) as u32);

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
/// 7 trapped signals and keeps all other maskable signals blocked.
const GUEST_BLOCKED_SIGMASK: u64 = !TRAPPED_SIGMASK;
const GUEST_MASK_H0: u64 = GUEST_BLOCKED_SIGMASK & 0xffff;
const GUEST_MASK_H1: u64 = (GUEST_BLOCKED_SIGMASK >> 16) & 0xffff;
const GUEST_MASK_H2: u64 = (GUEST_BLOCKED_SIGMASK >> 32) & 0xffff;
const GUEST_MASK_H3: u64 = (GUEST_BLOCKED_SIGMASK >> 48) & 0xffff;

const _: () = {
    // Enforce signal-number ordering so every synchronous trap signal beats KICK_SIG.
    assert!(KICK_SIG == 64);
    assert!(KICK_SIG > SIGSYS);
    assert!(SIGSYS > SIGSEGV);
    assert!(SIGSEGV > SIGFPE);
    assert!(SIGFPE > SIGBUS);
    assert!(SIGBUS > SIGTRAP);
    assert!(SIGTRAP > SIGILL);
    // Stub SIGSEGV handler checks `(si_code - 1) as u32 <= 1` to accept only SEGV_MAPERR|SEGV_ACCERR.
    assert!(SEGV_MAPERR == 1);
    assert!(SEGV_ACCERR == 2);
    assert!(
        GUEST_MASK_H0 | (GUEST_MASK_H1 << 16) | (GUEST_MASK_H2 << 32) | (GUEST_MASK_H3 << 48)
            == GUEST_BLOCKED_SIGMASK
    );
};

// Linux arm64 `ucontext_t` byte offsets (verified against uapi/asm/ucontext.h & sigcontext.h).
const UC_SIGMASK: usize = 40;
const UC_REGS: usize = 184; // uc_mcontext (176) + regs[0] (8)
const UC_RESERVED: usize = 464; // uc_mcontext (176) + __reserved (288)

// Classic BPF & seccomp constants (`uapi/linux/filter.h`, `uapi/linux/seccomp.h`).
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_SET_MODE_FILTER: usize = 1;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: usize = 1 << 3;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_USER_NOTIF: u32 = 0x7FC0_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;

// `struct seccomp_data` offsets on little-endian aarch64.
const SECCOMP_DATA_NR: u32 = 0;
const SECCOMP_DATA_ARCH: u32 = 4;
const SECCOMP_DATA_IP_LO: u32 = 8;
const SECCOMP_DATA_IP_HI: u32 = 12;
const SECCOMP_DATA_ARGS0_LO: u32 = 16;
const SECCOMP_DATA_ARGS0_HI: u32 = 20;
const SECCOMP_DATA_ARGS1_LO: u32 = 24;
const SECCOMP_DATA_ARGS1_HI: u32 = 28;
const SECCOMP_DATA_ARGS3_LO: u32 = 40;
const SECCOMP_DATA_ARGS3_HI: u32 = 44;
const SECCOMP_DATA_ARGS4_LO: u32 = 48;
const SECCOMP_DATA_ARGS4_HI: u32 = 52;

/// `SECCOMP_RET_TRAP | tag` codes delivered in `siginfo.si_errno` for sign-extended
/// and zero-extended `-514` (`-ERESTARTNOHAND`) / `-516` (`-ERESTART_RESTARTBLOCK`).
/// Keeping these on `SECCOMP_RET_TRAP` preserves the fast path AND beats outer
/// container `SECCOMP_RET_ERRNO` filters (`0x0003_0000 < 0x0005_0000`).
const TRAP_DATA_NORMAL: u32 = 0;
const TRAP_DATA_NEG_514: u32 = 1;
const TRAP_DATA_ZERO_514: u32 = 2;
const TRAP_DATA_NEG_516: u32 = 3;
const TRAP_DATA_ZERO_516: u32 = 4;

// Linux arm64 `SECCOMP_IOCTL_NOTIF_*` ioctl request numbers (verified against linux/seccomp.h).
const SECCOMP_IOCTL_NOTIF_RECV: usize = 0xC050_2100;
const SECCOMP_IOCTL_NOTIF_ID_VALID: usize = 0x4008_2102;

// Linux arm64 `epoll` / `eventfd` constants.
const EPOLL_CLOEXEC: usize = 0x8_0000;
const EPOLL_CTL_ADD: usize = 1;
const EPOLL_CTL_DEL: usize = 2;
const EPOLLIN: u32 = 0x001;
const EPOLLERR: u32 = 0x008;
const EPOLLHUP: u32 = 0x010;
const EFD_CLOEXEC: usize = 0x8_0000;
const EFD_NONBLOCK: usize = 0x800;
const NOTIF_TOKEN_NONE: u64 = 0;
const NOTIF_SHUTDOWN_TOKEN: u64 = u64::MAX;

const MAX_BPF_INSNS: usize = 64;
const NOCLONE_BPF_INSNS: usize = 16;

/// Minimal syscall allowlist for vCPU-filtered threads inside `[vcpu_start + 4 .. code_end)`.
/// Zero MM, fd, or exec syscalls are allowed. Besides these, the vCPU filter admits only
/// `clone(CLONE_VCPU_FLAGS, ..)`, `prctl(PR_SET_PDEATHSIG, SIGKILL)` and
/// `seccomp(SECCOMP_SET_MODE_FILTER, 0, ..)` for the spawner and the first instructions of a
/// fresh vCPU thread, which then stacks the no-clone filter that kills all three.
const VCPU_ALLOWED_SYSCALLS: &[u32] = &[
    sys::SYS_RT_SIGRETURN as u32,    // 139
    sys::SYS_FUTEX as u32,           // 98
    sys::SYS_RT_SIGTIMEDWAIT as u32, // 137 (drain raced KICK_SIG)
    sys::SYS_EXIT_GROUP as u32,      // 94
    sys::SYS_GETPPID as u32,         // 173 (fresh vCPU thread checks its spawner is alive)
];

/// Minimal syscall allowlist for the dedicated MM thread (all signals blocked,
/// never executes guest code; any syscall outside `[mm_start + 4 .. vcpu_start)`
/// or outside this list triggers `SECCOMP_RET_KILL_PROCESS`). `pwrite64` is allowed
/// only on `STUB_REPLY_FD`, checked separately by [`build_mm_bpf`].
const MM_ALLOWED_SYSCALLS: &[u32] = &[
    sys::SYS_FUTEX as u32,      // 98
    sys::SYS_MMAP as u32,       // 222
    sys::SYS_MPROTECT as u32,   // 226
    sys::SYS_MUNMAP as u32,     // 215
    sys::SYS_RECVMSG as u32,    // 212
    sys::SYS_CLOSE as u32,      // 57
    sys::SYS_DUP3 as u32,       // 24 (move a received backing fd into the fd cache)
    sys::SYS_EXIT_GROUP as u32, // 94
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
#[derive(Copy, Clone, Default)]
struct SeccompData {
    nr: c_int,
    arch: u32,
    instruction_pointer: u64,
    args: [u64; 6],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct SeccompNotif {
    id: u64,
    pid: u32,
    flags: u32,
    data: SeccompData,
}

/// Linux aarch64 `struct epoll_event` (16 bytes, NOT packed unlike x86-64).
#[repr(C)]
#[derive(Copy, Clone, Default)]
struct EpollEvent {
    events: u32,
    _pad: u32,
    data: u64,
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
/// in the stub process at `stub_base + MM_REQ_OFFSET`, followed in the same memfd
/// by one [`SlotRo`] per vCPU slot.
///
/// Holding MM RPC inputs (`mm_seq`, `mm_cmd`, `mm_spin_hint`, `spin_ticks`, `mm_arg0..5`),
/// spawn requests (`spawn_seq`, `spawn_slot`), the no-clone filter, AND every slot's
/// `USER_NOTIF` handoff state and `spin_hint` on stub-RO memory guarantees an untrusted guest
/// can never forge an MM RPC or spawn, tamper with spin hints or timeouts, or spoof
/// `notif_gen == run_gen`.
/// Accessed exclusively through raw pointers — never `&MmReqPage` / `&mut MmReqPage`.
#[repr(C, align(4096))]
struct MmReqPage {
    // Cache line 0 (0x000..0x080, 128-byte aligned for Apple Silicon / ARMv8): MM RPC inputs
    mm_seq: AtomicU32,
    mm_cmd: u32,
    /// Non-zero: the MM thread spins (up to `spin_ticks`) before sleeping for the next request.
    mm_spin_hint: AtomicU32,
    _pad0: u32,
    spin_ticks: u64,
    mm_arg0: u64,
    mm_arg1: u64,
    mm_arg2: u64,
    mm_arg3: u64,
    mm_arg4: u64,
    mm_arg5: u64,
    /// Relative timeout (`struct timespec`) for MM-thread `FUTEX_WAIT` lifeline probing.
    /// Zero (`0, 0`) disables the timeout (traditional `PR_SET_PDEATHSIG` mode).
    lifeline_tv_sec: i64,
    lifeline_tv_nsec: i64,
    _pad_cl0: [u8; 0x28],

    // Cache line 1 (0x080..0x100): spawner-thread request
    spawn_seq: AtomicU32,
    spawn_slot: u32,
    stub_pid: u32,
    _pad_cl1: [u8; 0x74],

    // 0x100..0x190: no-clone filter every spawned vCPU thread installs on itself
    noclone_fprog: SockFprog,
    noclone_filters: [SockFilter; NOCLONE_BPF_INSNS],
    _pad_tail: [u8; MM_REQ_SIZE - 0x190],
}

/// Per-slot stub-RO `USER_NOTIF` handoff and `spin_hint` (warden + `NotifWatcher` RW).
#[repr(C, align(128))]
struct SlotRo {
    run_gen: AtomicU64,
    notif_gen: AtomicU64,
    notif_x0: u64,
    notif_pc: u64,
    /// Like `MmReqPage::mm_spin_hint`, for this slot's wait after its next exit.
    spin_hint: AtomicU32,
    _pad: [u8; 0x5c],
}

/// Command/handshake header shared by the global [`ShmControl`] and every [`VcpuShm`].
#[repr(C)]
struct ShmHeader {
    state: AtomicU32,
    stub_sleeping: AtomicU32,
    warden_sleeping: AtomicU32,
    cmd: u32,
    stub_base: u64,
    rpc_ret: i64,
    stub_err: i64,
}

/// Global RW shared-memory page (boot handshake, MM and spawn channels, BPF templates).
///
/// Accessed exclusively through raw pointers (`&raw const`/`&raw mut` + volatile
/// reads/writes for non-atomic fields, and `raw_atomic(&raw const (*ptr).field)`
/// for atomic words) — never via `&mut ShmControl` or `&ShmControl`.
#[repr(C, align(4096))]
struct ShmControl {
    // Cache line 0 (0x000..0x080): boot handshake & bootstrap notif_fd handoff
    hdr: ShmHeader,
    boot_notif_fd: AtomicU32,
    _pad_cl0: [u8; 0x54],

    // Cache line 1 (0x080..0x100): MM-thread response channel
    mm_ack_seq: AtomicU32,
    mm_sleeping: AtomicU32,
    mm_warden_sleeping: AtomicU32,
    _pad_mm0: u32,
    _pad_mm_ret: i64,
    mm_err: i64,
    _pad_mm1: [u8; 0x60],

    // Cache line 2 (0x100..0x180): spawner-thread response channel
    spawn_ack_seq: AtomicU32,
    spawn_warden_sleeping: AtomicU32,
    spawn_ret: i64,
    _pad_spawn: [u8; 0x70],

    // Pre-built seccomp BPF programs installed during bootstrap (0x180..0x5a0).
    // Linux copies each filter into kernel memory before any guest instruction executes.
    vcpu_bpf_fprog: SockFprog,
    vcpu_bpf_filters: [SockFilter; MAX_BPF_INSNS],
    mm_bpf_fprog: SockFprog,
    mm_bpf_filters: [SockFilter; MAX_BPF_INSNS],
}

/// Per-slot RW page owned by one vCPU thread (registers, trap metadata, FP transfer).
#[repr(C, align(4096))]
struct VcpuShm {
    hdr: ShmHeader,
    _pad_hdr: [u8; 0x100 - 0x28],

    // 0x100..0x180: signal / fault metadata
    sig_exit_kind: u32,
    sig_signo: i32,
    sig_code: i32,
    sig_arch: u32,
    sig_addr: u64,
    sig_esr: u64,
    sig_errno: i32,
    _pad_sig_u32: u32,
    _pad_sig: [u8; 0x58],

    // Guest general registers + TPIDR_EL0 + orig_x0 (0x180..0x2a0, 288 bytes)
    regs: Regs,
    _pad_after_regs: [u8; 0x60],

    // 528-byte FPSIMD transfer buffer (0x300..0x510; used ONLY on GET_FP/SET_FP)
    fp_buf: [u8; FpState::SIZE],
    _pad_after_fp: [u8; 0x1000 - (0x300 + FpState::SIZE)],
}

/// Request block shared between callers and the raw-cloned process-lifetime
/// stub spawner thread (`__rvisor_arm64_systrap_spawner_loop`).
#[repr(C)]
struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    state: AtomicU32,
    warden_pid: i32,
    code_fd: i32,
    mm_req_fd: i32,
    shm_fd: i32,
    parent_sock_fd: i32,
    child_sock_fd: i32,
    reply_fd: i32,
    max_fd_fallback: u32,
    /// Non-zero: skip `PR_SET_PDEATHSIG(SIGKILL)` and `getppid() == warden_pid` in the
    /// stub leader so the stub can outlive its spawning warden during live handover.
    skip_pdeathsig: u32,
    probe_start_slot: u64,
    entry_off: u64,
    result: isize,
}

const _: () = {
    assert!(core::mem::size_of::<SockFilter>() == 8);
    assert!(core::mem::size_of::<SockFprog>() == 16);
    assert!(core::mem::size_of::<SeccompData>() == 64);
    assert!(core::mem::size_of::<SeccompNotif>() == 80);
    assert!(core::mem::size_of::<EpollEvent>() == 16);
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(core::mem::size_of::<CmsgFdBuf>() == 24);
    assert!(core::mem::size_of::<Regs>() == 288);
    assert!(core::mem::size_of::<MmReqPage>() == MM_REQ_SIZE);
    assert!(core::mem::size_of::<SlotRo>() as u64 == SLOT_RO_STRIDE);
    assert!(core::mem::size_of::<ShmControl>() == SHM_GLOBAL_SIZE);
    assert!(core::mem::size_of::<VcpuShm>() as u64 == SLOT_SHM_STRIDE);

    assert!(offset_of!(MmReqPage, mm_seq) == 0x000);
    assert!(offset_of!(MmReqPage, mm_cmd) == 0x004);
    assert!(offset_of!(MmReqPage, mm_spin_hint) == 0x008);
    assert!(offset_of!(MmReqPage, spin_ticks) == 0x010);
    assert!(offset_of!(MmReqPage, mm_arg0) == 0x018);
    assert!(offset_of!(MmReqPage, mm_arg1) == 0x020);
    assert!(offset_of!(MmReqPage, mm_arg2) == 0x028);
    assert!(offset_of!(MmReqPage, mm_arg3) == 0x030);
    assert!(offset_of!(MmReqPage, mm_arg4) == 0x038);
    assert!(offset_of!(MmReqPage, mm_arg5) == 0x040);
    assert!(offset_of!(MmReqPage, lifeline_tv_sec) == 0x048);
    assert!(offset_of!(MmReqPage, lifeline_tv_nsec) == 0x050);
    assert!(offset_of!(MmReqPage, spawn_seq) == 0x080);
    assert!(offset_of!(MmReqPage, spawn_slot) == 0x084);
    assert!(offset_of!(MmReqPage, stub_pid) == 0x088);
    assert!(offset_of!(MmReqPage, noclone_fprog) == 0x100);
    assert!(offset_of!(MmReqPage, noclone_filters) == 0x110);
    assert!(offset_of!(SlotRo, run_gen) == 0x00);
    assert!(offset_of!(SlotRo, notif_gen) == 0x08);
    assert!(offset_of!(SlotRo, notif_x0) == 0x10);
    assert!(offset_of!(SlotRo, notif_pc) == 0x18);
    assert!(offset_of!(SlotRo, spin_hint) == 0x20);

    assert!(core::mem::size_of::<ShmHeader>() == 0x28);
    assert!(offset_of!(ShmHeader, state) == 0x000);
    assert!(offset_of!(ShmHeader, stub_sleeping) == 0x004);
    assert!(offset_of!(ShmHeader, warden_sleeping) == 0x008);
    assert!(offset_of!(ShmHeader, cmd) == 0x00c);
    assert!(offset_of!(ShmHeader, stub_base) == 0x010);
    assert!(offset_of!(ShmHeader, rpc_ret) == 0x018);
    assert!(offset_of!(ShmHeader, stub_err) == 0x020);
    assert!(offset_of!(ShmControl, hdr) == 0 && offset_of!(VcpuShm, hdr) == 0);
    assert!(offset_of!(ShmControl, boot_notif_fd) == 0x028);
    assert!(offset_of!(ShmControl, mm_ack_seq) == 0x080);
    assert!(offset_of!(ShmControl, mm_sleeping) == 0x084);
    assert!(offset_of!(ShmControl, mm_warden_sleeping) == 0x088);
    assert!(offset_of!(ShmControl, mm_err) == 0x098);
    assert!(offset_of!(ShmControl, spawn_ack_seq) == 0x100);
    assert!(offset_of!(ShmControl, spawn_ret) == 0x108);
    assert!(offset_of!(ShmControl, vcpu_bpf_fprog) == 0x180);
    assert!(offset_of!(VcpuShm, sig_exit_kind) == 0x100);
    assert!(offset_of!(VcpuShm, sig_signo) == 0x104);
    assert!(offset_of!(VcpuShm, sig_code) == 0x108);
    assert!(offset_of!(VcpuShm, sig_arch) == 0x10c);
    assert!(offset_of!(VcpuShm, sig_addr) == 0x110);
    assert!(offset_of!(VcpuShm, sig_esr) == 0x118);
    assert!(offset_of!(VcpuShm, sig_errno) == 0x120);
    assert!(offset_of!(VcpuShm, regs) == 0x180);
    assert!(offset_of!(Regs, pt) == 0);
    assert!(offset_of!(Regs, tpidr_el0) == 272);
    assert!(offset_of!(Regs, orig_x0) == 280);
    assert!(offset_of!(VcpuShm, fp_buf) == 0x300);
    assert!(VCPU_ALLOWED_SYSCALLS.len() + 48 <= MAX_BPF_INSNS);
    assert!(MM_ALLOWED_SYSCALLS.len() + 26 <= MAX_BPF_INSNS);

    assert!(offset_of!(SpawnRequest, state) == 0);
    assert!(offset_of!(SpawnRequest, warden_pid) == 4);
    assert!(offset_of!(SpawnRequest, code_fd) == 8);
    assert!(offset_of!(SpawnRequest, mm_req_fd) == 12);
    assert!(offset_of!(SpawnRequest, shm_fd) == 16);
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
    static __rvisor_arm64_stub_code_start: u8;
    static __rvisor_arm64_stub_entry: u8;
    static __rvisor_arm64_stub_mm_start: u8;
    static __rvisor_arm64_stub_vcpu_start: u8;
    static __rvisor_arm64_stub_code_end: u8;
    fn __rvisor_arm64_systrap_spawner_loop() -> !;
}

// ---------------------------------------------------------------------------
// Position-independent AArch64 stub machine code (copied into sealed memfd)
// ---------------------------------------------------------------------------
//
// Everything between `__rvisor_arm64_stub_code_start` and
// `__rvisor_arm64_stub_code_end` is copied verbatim into the sealed
// `code_memfd` and mapped `MAP_SHARED | PROT_READ | PROT_EXEC` at
// `stub_base + 0x00000` inside `ARM64_LAYOUT.stub_reserved`. Every reference is
// strictly PC-relative (`adr`) or offset from `x19` (`stub_base`), `x20`
// (`shm`), or `x21` (`mm_req`), with zero GOT entries, TLS, or warden symbols.
// All local labels use `.Lst_arm64_` so single-CGU builds (`codegen-units=1`)
// never collide with `ptrace/arm64.rs` or `vdso/arm64.rs`.

global_asm!(
    ".pushsection .text.rvisor_arm64_systrap_stub,\"ax\",@progbits",
    ".balign 16",
    ".globl __rvisor_arm64_stub_code_start",
    ".hidden __rvisor_arm64_stub_code_start",
    "__rvisor_arm64_stub_code_start:",

    // =======================================================================
    // SECTION 1: Bootstrap-only code (`__rvisor_arm64_stub_code_start .. __rvisor_arm64_stub_mm_start`)
    // NEVER included in any runtime seccomp BPF IP allowlist.
    // =======================================================================

    // -----------------------------------------------------------------------
    // __rvisor_arm64_stub_entry(x0 = stub_base)
    // Entered on Thread 0's `STUB_MM_STACK` immediately after pure-asm child
    // bootstrap. Zeroes `tpidr_el0`, disables PAC address keys, blocks all
    // maskable signals on Thread 0 permanently, sets `PR_SET_NO_NEW_PRIVS`
    // (inherited by Thread 1 and all vCPU children), and immediately raw-clones
    // Thread 1 (spawner) so Thread 1's `seccomp(NEW_LISTENER, vcpu_bpf)` runs
    // in parallel with Thread 0's `munmap` outside `[stub_base, stub_base +
    // STUB_REGION_SIZE)` and 70 `rt_sigaction` syscalls. Thread 0 then waits
    // for `boot_notif_fd` from Thread 1, publishes `STATE_STUB_READY` once all
    // invariants hold, sends `notif_fd` to warden via `SCM_RIGHTS` over
    // `STUB_SOCK_FD` and closes it, installs Thread 0's MM-only seccomp BPF
    // filter, and jumps into `__rvisor_arm64_stub_mm_start`.
    // -----------------------------------------------------------------------
    ".globl __rvisor_arm64_stub_entry",
    ".hidden __rvisor_arm64_stub_entry",
    "__rvisor_arm64_stub_entry:",
    "mov x19, x0",                          // x19 = stub_base
    "add x20, x19, #{SHM_OFFSET}",          // x20 = shm (RW)
    "add x21, x19, #{MM_REQ_OFFSET}",       // x21 = mm_req (RO)

    // 1. Zero guest TLS register (`tpidr_el0`).
    "msr tpidr_el0, xzr",
    //    Disable pointer-authentication address keys before Thread 1 is cloned, so guest
    //    signatures do not depend on this process's keys (ignore error: no PAC on host).
    "mov x0, #60",                          // PR_PAC_SET_ENABLED_KEYS
    "mov x1, #15",                          // APIA|APIB|APDA|APDB
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",                         // SYS_PRCTL
    "svc #0",

    // 2. Block all maskable signals on Thread 0 permanently (inherited by Thread 1)
    //    and set `PR_SET_NO_NEW_PRIVS` once (inherited by Thread 1 and all vCPU children,
    //    so neither Thread 1 nor Thread 0 needs another `PR_SET_NO_NEW_PRIVS` before seccomp).
    "sub sp, sp, #64",
    "mov x9, #-1",
    "str x9, [sp, #32]",
    "mov x0, #2",                           // SIG_SETMASK
    "add x1, sp, #32",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #135",                         // SYS_RT_SIGPROCMASK
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",

    "mov x0, #38",                          // PR_SET_NO_NEW_PRIVS
    "mov x1, #1",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",                         // SYS_PRCTL
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",

    // 3. Immediately raw-clone Thread 1 (spawner thread) BEFORE `munmap` / `rt_sigaction`
    //    and BEFORE installing Thread 0's MM seccomp filter, so Thread 1's `seccomp(vcpu_bpf)`
    //    overlaps with Thread 0's `munmap` + 70 `rt_sigaction` syscalls. Thread 1 starts with
    //    `NO_NEW_PRIVS = 1`, `PAC = 0`, `rseq == NULL`, `tpidr_el0 == 0`, all maskable signals
    //    blocked, and its stack/PC/`vcpu_bpf_fprog` strictly inside `[stub_base, stub_base + STUB_REGION_SIZE)`.
    "movz x0, #0x0F00",                     // CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND
    "movk x0, #0x0009, lsl #16",            // |CLONE_THREAD|CLONE_SETTLS
    "add x1, x19, #{SPAWNER_STACK_TOP}",
    "mov x2, #0",
    "mov x3, #0",                           // tls = 0 -> rseq == NULL
    "mov x4, #0",
    "mov x8, #220",                         // SYS_CLONE
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",
    "cbz x0, .Lst_arm64_boot_spawner_thread",

    // 4. Thread 0: unmap [0, stub_base) (all lower warden mappings).
    "mov x0, #0",
    "mov x1, x19",
    "mov x8, #215",                         // SYS_MUNMAP
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",

    // 5. Unmap [stub_base + STUB_REGION_SIZE, LINUX_TASK_SIZE_MAX).
    "mov x9, #{STUB_REGION_SIZE}",
    "add x0, x19, x9",
    "movz x1, #1, lsl #48",                 // LINUX_TASK_SIZE_MAX (1 << 48)
    "subs x1, x1, x0",
    "b.ls .Lst_arm64_entry_upper_done",
    "mov x8, #215",                         // SYS_MUNMAP
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",
    ".Lst_arm64_entry_upper_done:",

    // 6. Reset all signals 1..=64 (except SIGKILL=9, SIGSTOP=19) to SIG_DFL.
    "stp xzr, xzr, [sp, #0]",
    "stp xzr, xzr, [sp, #16]",
    "mov w22, #1",
    ".Lst_arm64_reset_sig_loop:",
    "cmp w22, #64",
    "b.hi .Lst_arm64_reset_sig_done",
    "cmp w22, #9",
    "b.eq .Lst_arm64_reset_sig_next",
    "cmp w22, #19",
    "b.eq .Lst_arm64_reset_sig_next",
    "mov w0, w22",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",                         // SYS_RT_SIGACTION
    "svc #0",
    ".Lst_arm64_reset_sig_next:",
    "add w22, w22, #1",
    "b .Lst_arm64_reset_sig_loop",
    ".Lst_arm64_reset_sig_done:",

    // 6b. Ignore SIGCHLD (17) so Linux auto-reaps exited vCPU slot children (`do_notify_parent`:
    //     `sig == SIGCHLD` and parent `sa_handler == SIG_IGN` sets `autoreap = true` and `sig = 0`,
    //     queuing no signal and interrupting neither Thread 0 nor Thread 1).
    "mov x9, #1",                           // SIG_IGN
    "str x9, [sp, #0]",                     // sa_handler = SIG_IGN; flags/restorer/mask stay 0
    "mov w0, #{SIGCHLD}",                   // SIGCHLD (17)
    "bl .Lst_arm64_install_sigact",

    // 7. Install process-wide rt_sigaction for the 7 trapped signals.
    //    `sa_mask = -1` blocks all maskable signals while handler & restorer execute.
    //    7a. SIGSYS(31) and KICK_SIG(64) with `SA_SIGINFO | SA_ONSTACK | SA_RESTORER | SA_RESTART`
    //        (0x1C00_0004) so Linux preserves exact 64-bit `x0` on `-512`/`-513` (`SIGSYS`)
    //        and restores `orig_x0` / rewinds `pc -= 4` when `KICK_SIG` interrupts `USER_NOTIF`.
    "adr x9, __rvisor_arm64_stub_sighandler",
    "movz x10, #0x0004",
    "movk x10, #0x1C00, lsl #16",           // SA_SIGINFO|SA_ONSTACK|SA_RESTORER|SA_RESTART
    "adr x11, __rvisor_arm64_stub_sigrestorer",
    "mov x12, #-1",
    "stp x9, x10, [sp, #0]",
    "stp x11, x12, [sp, #16]",

    "mov w0, #31",                          // SIGSYS
    "bl .Lst_arm64_install_sigact",
    "mov w0, #{KICK_SIG}",                  // SIGRTMAX (64)
    "bl .Lst_arm64_install_sigact",

    //    7b. SIGSEGV(11), SIGBUS(7), SIGFPE(8), SIGILL(4), SIGTRAP(5) with
    //        `SA_SIGINFO | SA_ONSTACK | SA_RESTORER` (0x0C00_0004).
    "movz x10, #0x0004",
    "movk x10, #0x0C00, lsl #16",
    "str x10, [sp, #8]",

    "mov w0, #11",                          // SIGSEGV
    "bl .Lst_arm64_install_sigact",
    "mov w0, #7",                           // SIGBUS
    "bl .Lst_arm64_install_sigact",
    "mov w0, #8",                           // SIGFPE
    "bl .Lst_arm64_install_sigact",
    "mov w0, #4",                           // SIGILL
    "bl .Lst_arm64_install_sigact",
    "mov w0, #5",                           // SIGTRAP
    "bl .Lst_arm64_install_sigact",

    // 8. Thread 0: wait for Thread 1 to publish `boot_notif_fd` (`!= u32::MAX`).
    "add x22, x20, #{OFF_BOOT_NOTIF_FD}",
    ".Lst_arm64_wait_notif_fd:",
    "ldar w24, [x22]",
    "cmn w24, #1",                          // w24 == u32::MAX (-1)?
    "b.ne .Lst_arm64_have_notif_fd",
    "mov x0, x22",
    "mov x1, #0",                           // FUTEX_WAIT (shared)
    "mov w2, #-1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "b .Lst_arm64_wait_notif_fd",

    ".Lst_arm64_have_notif_fd:",
    "tbnz w24, #31, .Lst_arm64_boot_fatal", // reject negative fd fail-closed

    // All boot invariants now hold (`munmap` done, `rt_sigaction` done, `vcpu_bpf` installed
    // and `boot_notif_fd` published): wake warden so it can kick slot 0 immediately while
    // Thread 0 finishes `sendmsg(notif_fd)` -> `close` -> `seccomp(mm_bpf)`.
    // `.Lst_arm64_publish_and_wake_warden` preserves x19, x20, x21, x22, x24, and sp.
    "mov w0, #{STATE_STUB_READY}",
    "bl .Lst_arm64_publish_and_wake_warden",

    // 9. Send `notif_fd` (`w24`) to warden over `STUB_SOCK_FD (3)` via `SCM_RIGHTS`,
    //    then immediately close `notif_fd` inside the stub process!
    "sub sp, sp, #128",
    ".Lst_arm64_send_notif_fd:",
    // Zero 112 bytes of msghdr + iov + cmsg + payload.
    "mov x9, sp",
    "mov x10, #7",
    ".Lst_arm64_send_zero:",
    "stp xzr, xzr, [x9], #16",
    "subs x10, x10, #1",
    "b.ne .Lst_arm64_send_zero",
    "mov w9, #0x55",
    "strb w9, [sp, #104]",                  // 1-byte payload
    "add x9, sp, #104",
    "str x9, [sp, #64]",                    // iov.iov_base
    "mov x9, #1",
    "str x9, [sp, #72]",                    // iov.iov_len = 1
    "add x10, sp, #64",
    "str x10, [sp, #16]",                   // msg.msg_iov
    "str x9, [sp, #24]",                    // msg.msg_iovlen = 1
    "add x10, sp, #80",
    "str x10, [sp, #32]",                   // msg.msg_control
    "mov x10, #24",
    "str x10, [sp, #40]",                   // msg.msg_controllen = CMSG_SPACE(4)
    "mov x10, #20",
    "str x10, [sp, #80]",                   // cmsg_len = CMSG_LEN(4)
    "mov w10, #1",
    "str w10, [sp, #88]",                   // cmsg_level = SOL_SOCKET
    "str w10, [sp, #92]",                   // cmsg_type = SCM_RIGHTS
    "str w24, [sp, #96]",                   // fd = notif_fd

    "mov x0, #{STUB_SOCK_FD}",
    "mov x1, sp",
    "mov x2, #0x4000",                      // MSG_NOSIGNAL
    "mov x8, #211",                         // SYS_SENDMSG
    "svc #0",
    "cmn x0, #4",                           // -EINTR?
    "b.eq .Lst_arm64_send_notif_fd",
    "cmp x0, #1",
    "b.ne .Lst_arm64_boot_fatal",
    "add sp, sp, #128",

    // Close `notif_fd` in the stub so only `STUB_SOCK_FD (3)` and `STUB_REPLY_FD (4)` remain open.
    "mov w0, w24",
    "mov x8, #57",                          // SYS_CLOSE
    "svc #0",
    "mov w9, #-1",
    "stlr w9, [x22]",                       // clear boot_notif_fd

    // 10. Thread 0 (MM thread): install MM-only seccomp BPF filter (`NO_NEW_PRIVS` was
    //     already set in step 2) and jump into Section 2.
    "mov x0, #22",                          // PR_SET_SECCOMP
    "mov x1, #2",                           // SECCOMP_MODE_FILTER
    "add x2, x20, #{OFF_MM_BPF_FPROG}",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",                         // SYS_PRCTL
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",

    "add sp, sp, #64",
    "b __rvisor_arm64_stub_mm_start",

    // Helper: install KernelSigAction at [sp] for signo in w0.
    ".Lst_arm64_install_sigact:",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",                         // SYS_RT_SIGACTION
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",
    "ret",

    // -----------------------------------------------------------------------
    // Thread 1 (spawner thread) bootstrap: runs in parallel with Thread 0's
    // `munmap` + `rt_sigaction`. Already has `NO_NEW_PRIVS = 1`, `PAC = 0`,
    // `sigmask = -1`, `tpidr_el0 = 0`, and stack/PC/`vcpu_bpf_fprog` strictly
    // inside `[stub_base, stub_base + STUB_REGION_SIZE)`. Installs `vcpu_bpf_fprog`
    // with `SECCOMP_FILTER_FLAG_NEW_LISTENER` (inherited by every vCPU thread it
    // later clones, so one listener covers them all), publishes `boot_notif_fd`
    // (no syscalls after `SYS_SECCOMP` in Section 1!), and branches into Section 3.
    // -----------------------------------------------------------------------
    ".Lst_arm64_boot_spawner_thread:",
    "mov x0, #{SECCOMP_SET_MODE_FILTER}",
    "mov x1, #{SECCOMP_FILTER_FLAG_NEW_LISTENER}",
    "add x2, x20, #{OFF_VCPU_BPF_FPROG}",
    "mov x8, #277",                         // SYS_SECCOMP
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_boot_fatal",

    "add x9, x20, #{OFF_BOOT_NOTIF_FD}",
    "stlr w0, [x9]",
    "b .Lst_arm64_vspawn_start",

    // Pre-seccomp fatal error path (still in Section 1).
    ".Lst_arm64_boot_fatal:",
    "str x0, [x20, #{OFF_STUB_ERR}]",
    "mov w9, #{STATE_STUB_DEAD}",
    "stlr w9, [x20]",
    "dmb ish",
    "mov x0, x20",                          // wake state
    "mov x1, #1",
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "add x0, x20, #{OFF_MM_ACK_SEQ}",       // wake mm_ack_seq
    "mov x1, #1",
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "mov x0, #127",
    "mov x8, #94",                          // SYS_EXIT_GROUP
    "svc #0",
    "udf #0",

    // =======================================================================
    // SECTION 2: MM-thread runtime (`__rvisor_arm64_stub_mm_start .. __rvisor_arm64_stub_vcpu_start`)
    // Executed exclusively by Thread 0 under `mm_bpf_filters`.
    // Registers: x19 = stub_base, x20 = shm (RW), x21 = mm_req (RO), w23 = last_seq.
    // Allowed syscalls ONLY: futex(98), mmap(222), mprotect(226), munmap(215),
    // recvmsg(212), close(57), dup3(24), exit_group(94), pwrite64(68) on fd 4 only.
    // =======================================================================
    ".balign 16",
    ".globl __rvisor_arm64_stub_mm_start",
    ".hidden __rvisor_arm64_stub_mm_start",
    "__rvisor_arm64_stub_mm_start:",
    "mov w23, #0",                          // last_seq = 0 (matches initial mm_req.mm_seq = 0)
    "b .Lst_arm64_mm_publish_ack",          // signal warden that MM seccomp filter is active

    ".Lst_arm64_mm_wait_start:",
    "ldar w9, [x21]",                       // mm_req.mm_seq (+0)
    "cmp w9, w23",
    "b.ne .Lst_arm64_mm_dispatch",

    // Spin phase (spin_ticks and the warden's spin hint, both from stub-RO MmReqPage).
    "ldr x12, [x21, #{OFF_MM_SPIN_TICKS}]",
    "cbz x12, .Lst_arm64_mm_futex_loop",
    "ldr w13, [x21, #{OFF_MM_SPIN_HINT}]",
    "cbz w13, .Lst_arm64_mm_futex_loop",
    "mrs x10, cntvct_el0",
    ".Lst_arm64_mm_spin_outer:",
    "mov w13, #16",
    ".Lst_arm64_mm_spin_inner:",
    "yield",
    "ldar w9, [x21]",
    "cmp w9, w23",
    "b.ne .Lst_arm64_mm_dispatch",
    "subs w13, w13, #1",
    "b.ne .Lst_arm64_mm_spin_inner",
    "mrs x11, cntvct_el0",
    "sub x11, x11, x10",
    "cmp x11, x12",
    "b.lo .Lst_arm64_mm_spin_outer",

    // Futex sleep phase on RO `mm_req.mm_seq` (Dekker-ordered against warden).
    ".Lst_arm64_mm_futex_loop:",
    "ldar w9, [x21]",
    "cmp w9, w23",
    "b.ne .Lst_arm64_mm_dispatch",
    "mov w10, #1",
    "add x11, x20, #{OFF_MM_SLEEPING}",
    "stlr w10, [x11]",
    "dmb ish",
    "ldar w9, [x21]",
    "cmp w9, w23",
    "b.ne .Lst_arm64_mm_clear_sleep_dispatch",
    "mov x0, x21",                          // &mm_req.mm_seq (RO shared futex)
    "mov x1, #0",                           // FUTEX_WAIT (shared)
    "mov w2, w23",                          // expected == last_seq
    "ldp x9, x10, [x21, #{OFF_MM_LIFELINE_TS}]",
    "orr x9, x9, x10",
    "add x10, x21, #{OFF_MM_LIFELINE_TS}",
    "cmp x9, #0",
    "csel x3, x10, xzr, ne",                // NULL when lifeline disabled, else &lifeline_ts
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "add x11, x20, #{OFF_MM_SLEEPING}",
    "stlr wzr, [x11]",
    "cmn x0, #14",                          // -EFAULT (fail closed if kernel rejects RO futex)
    "b.eq .Lst_arm64_mm_fatal",
    "cmn x0, #110",                         // -ETIMEDOUT -> probe lifeline socket
    "b.ne .Lst_arm64_mm_futex_loop",
    // Lifeline probe: recvfrom(STUB_SOCK_FD=3, sp_scratch, 1, MSG_PEEK|MSG_DONTWAIT, NULL, NULL).
    // Never reads from `sp_scratch` (stack is RW to guest).
    "sub sp, sp, #16",
    "mov x0, #{STUB_SOCK_FD}",
    "mov x1, sp",
    "mov x2, #1",
    "mov x3, #{MSG_PEEK_DONTWAIT}",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #207",                         // SYS_RECVFROM
    "svc #0",
    "add sp, sp, #16",
    "cbz x0, .Lst_arm64_mm_fatal",          // EOF: all warden copies of parent_sock closed
    "tbz x0, #63, .Lst_arm64_mm_futex_loop", // >0: queued message, peer alive
    "cmn x0, #11",                          // -EAGAIN: peer alive, no message queued
    "b.eq .Lst_arm64_mm_futex_loop",
    "cmn x0, #4",                           // -EINTR: retry
    "b.eq .Lst_arm64_mm_futex_loop",
    "b .Lst_arm64_mm_fatal",

    ".Lst_arm64_mm_clear_sleep_dispatch:",
    "add x11, x20, #{OFF_MM_SLEEPING}",
    "stlr wzr, [x11]",

    ".Lst_arm64_mm_dispatch:",
    "mov w23, w9",                          // latch new sequence number in register
    "ldr w9, [x21, #{OFF_MM_CMD}]",
    "cmp w9, #{CMD_MMAP}",
    "b.eq .Lst_arm64_mm_cmd_mmap",
    "cmp w9, #{CMD_MPROTECT}",
    "b.eq .Lst_arm64_mm_cmd_mprotect",
    "cmp w9, #{CMD_MUNMAP}",
    "b.eq .Lst_arm64_mm_cmd_munmap",
    "cmp w9, #{CMD_MMAP_FD}",
    "b.eq .Lst_arm64_mm_cmd_mmap_fd",
    "cmp w9, #{CMD_MMAP_INSTALL}",
    "b.eq .Lst_arm64_mm_cmd_mmap",
    "cmp w9, #{CMD_CLOSE}",
    "b.eq .Lst_arm64_mm_cmd_close",
    "mov x0, #-22",                         // -EINVAL
    "b .Lst_arm64_mm_reply_ret",

    // --- CMD_MMAP / CMD_MMAP_INSTALL: recvmsg(fd=3) one SCM_RIGHTS fd ---
    // Guest vCPUs can rewrite this RW stack at any time, so nothing is read back from it:
    // fds 0..2 are closed and cache fds start at FD_CACHE_BASE, so the received fd is fd 0.
    ".Lst_arm64_mm_cmd_mmap:",
    "sub sp, sp, #128",
    ".Lst_arm64_mm_mmap_recv:",
    "mov x9, sp",
    "mov x10, #7",
    ".Lst_arm64_mm_recv_zero:",
    "stp xzr, xzr, [x9], #16",
    "subs x10, x10, #1",
    "b.ne .Lst_arm64_mm_recv_zero",
    "add x9, sp, #104",
    "str x9, [sp, #64]",                    // iov.iov_base
    "mov x9, #1",
    "str x9, [sp, #72]",                    // iov.iov_len = 1
    "add x10, sp, #64",
    "str x10, [sp, #16]",                   // msg.msg_iov
    "str x9, [sp, #24]",                    // msg.msg_iovlen = 1
    "add x10, sp, #80",
    "str x10, [sp, #32]",                   // msg.msg_control
    "mov x10, #24",
    "str x10, [sp, #40]",                   // msg.msg_controllen = CMSG_SPACE(4)

    "mov x0, #{STUB_SOCK_FD}",
    "mov x1, sp",
    "movz x2, #0x4000, lsl #16",            // MSG_CMSG_CLOEXEC (0x4000_0000)
    "mov x8, #212",                         // SYS_RECVMSG
    "svc #0",
    "cmn x0, #4",                           // -EINTR
    "b.eq .Lst_arm64_mm_mmap_recv",
    // Any failure may leave the warden's message queued and the fd queue out of step: die.
    "cmp x0, #0",
    "b.le .Lst_arm64_mm_fatal",
    "add sp, sp, #128",
    "ldr w9, [x21, #{OFF_MM_CMD}]",
    "cmp w9, #{CMD_MMAP}",
    "b.ne .Lst_arm64_mm_install",

    "ldr x0, [x21, #{OFF_MM_ARG0}]",        // addr (from RO MmReqPage)
    "ldr x1, [x21, #{OFF_MM_ARG1}]",        // len
    "ldr x2, [x21, #{OFF_MM_ARG2}]",        // prot
    "ldr x3, [x21, #{OFF_MM_ARG3}]",        // flags
    "mov x4, #0",                           // fd 0 (EBADF if the cmsg was dropped)
    "ldr x5, [x21, #{OFF_MM_ARG4}]",        // offset
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "mov x24, x0",
    "mov x0, #0",
    "mov x8, #57",                          // SYS_CLOSE
    "svc #0",
    "mov x0, x24",
    ".Lst_arm64_mm_mmap_check:",
    "ldr x9, [x21, #{OFF_MM_ARG0}]",
    "cmp x0, x9",                           // MAP_FIXED succeeds only at `addr`
    "b.eq .Lst_arm64_mm_reply_ok",
    "b .Lst_arm64_mm_reply_ret",

    // --- CMD_MMAP_INSTALL tail: dup3(0, mm_arg5), close(0), then map mm_arg5 ---
    ".Lst_arm64_mm_install:",
    "mov x0, #0",
    "ldr x1, [x21, #{OFF_MM_ARG5}]",
    "mov x2, #0",
    "mov x8, #24",                          // SYS_DUP3
    "svc #0",
    "mov x24, x0",
    "mov x0, #0",
    "mov x8, #57",                          // SYS_CLOSE
    "svc #0",
    "mov x0, x24",
    "tbnz x0, #63, .Lst_arm64_mm_reply_ret",

    // --- CMD_MMAP_FD: map cache fd `mm_arg5` (a warden-chosen number in stub-RO memory) ---
    ".Lst_arm64_mm_cmd_mmap_fd:",
    "ldr x0, [x21, #{OFF_MM_ARG0}]",
    "ldr x1, [x21, #{OFF_MM_ARG1}]",
    "ldr x2, [x21, #{OFF_MM_ARG2}]",
    "ldr x3, [x21, #{OFF_MM_ARG3}]",
    "ldr x4, [x21, #{OFF_MM_ARG5}]",
    "ldr x5, [x21, #{OFF_MM_ARG4}]",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "b .Lst_arm64_mm_mmap_check",

    // --- CMD_CLOSE: drop cache fd `mm_arg5` ---
    ".Lst_arm64_mm_cmd_close:",
    "ldr x0, [x21, #{OFF_MM_ARG5}]",
    "mov x8, #57",                          // SYS_CLOSE
    "svc #0",
    "b .Lst_arm64_mm_reply_ret",

    // --- CMD_MPROTECT ---
    ".Lst_arm64_mm_cmd_mprotect:",
    "ldr x0, [x21, #{OFF_MM_ARG0}]",
    "ldr x1, [x21, #{OFF_MM_ARG1}]",
    "ldr x2, [x21, #{OFF_MM_ARG2}]",
    "mov x8, #226",                         // SYS_MPROTECT
    "svc #0",
    "b .Lst_arm64_mm_reply_ret",

    // --- CMD_MUNMAP ---
    ".Lst_arm64_mm_cmd_munmap:",
    "ldr x0, [x21, #{OFF_MM_ARG0}]",
    "ldr x1, [x21, #{OFF_MM_ARG1}]",
    "mov x8, #215",                         // SYS_MUNMAP
    "svc #0",

    // --- Reply: the warden trusts only this byte, which the MM thread `pwrite64`s from
    // the sealed status table into the reply memfd (`STUB_REPLY_FD`, never mapped in the
    // stub). Byte = 1 + errno (0 = success, anything but 0 / -1..-253 = EIO); guest
    // vCPUs can neither write that file nor change the table.
    ".Lst_arm64_mm_reply_ret:",
    "cbz x0, .Lst_arm64_mm_reply_ok",
    "neg x10, x0",
    "sub x11, x10, #1",
    "cmp x11, #253",
    "b.lo .Lst_arm64_mm_reply_send",
    "mov x10, #5",                          // EIO
    "b .Lst_arm64_mm_reply_send",
    ".Lst_arm64_mm_reply_ok:",
    "mov x10, #0",
    ".Lst_arm64_mm_reply_send:",
    "mov x0, #{STUB_REPLY_FD}",
    "adr x1, .Lst_arm64_mm_status_table",
    "add x1, x1, x10",
    "mov x2, #1",
    "mov x3, #0",
    "mov x8, #68",                          // SYS_PWRITE64
    "svc #0",
    "cmp x0, #1",
    "b.ne .Lst_arm64_mm_fatal",

    ".Lst_arm64_mm_publish_ack:",
    "add x9, x20, #{OFF_MM_ACK_SEQ}",
    "stlr w23, [x9]",
    "dmb ish",
    "ldr w10, [x20, #{OFF_MM_WARDEN_SLEEPING}]",
    "cbz w10, .Lst_arm64_mm_wait_start",
    "mov x0, x9",
    "mov x1, #1",                           // FUTEX_WAKE (shared)
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "b .Lst_arm64_mm_wait_start",

    ".Lst_arm64_mm_fatal:",
    "str x0, [x20, #{OFF_MM_ERR}]",
    "str x0, [x20, #{OFF_STUB_ERR}]",
    "mov w9, #{STATE_STUB_DEAD}",
    "stlr w9, [x20]",
    "dmb ish",
    "mov x0, x20",
    "mov x1, #1",
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX wake state
    "svc #0",
    "add x0, x20, #{OFF_MM_ACK_SEQ}",
    "mov x1, #1",
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX wake mm_ack_seq
    "svc #0",
    "mov x0, #126",
    "mov x8, #94",                          // SYS_EXIT_GROUP
    "svc #0",
    "udf #0",

    // MM reply bytes: entry k is k + 1.
    ".Lst_arm64_mm_status_table:",
    ".set .Lst_arm64_mm_status_i, 1",
    ".rept 254",
    ".byte .Lst_arm64_mm_status_i",
    ".set .Lst_arm64_mm_status_i, .Lst_arm64_mm_status_i + 1",
    ".endr",

    // =======================================================================
    // SECTION 3: vCPU-thread runtime (`__rvisor_arm64_stub_vcpu_start .. __rvisor_arm64_stub_code_end`)
    // Executed by the spawner thread and every vCPU thread under `vcpu_bpf_filters`.
    // Allowed syscalls ONLY: rt_sigreturn(139), futex(98), rt_sigtimedwait(137),
    // exit_group(94), getppid(173), plus `clone(CLONE_VCPU_FLAGS)`,
    // `prctl(PR_SET_PDEATHSIG, SIGKILL)` and `seccomp(SET_MODE_FILTER, 0)`, which every
    // vCPU thread revokes for itself with the no-clone filter.
    // ZERO mmap/mprotect/munmap/recvmsg/close syscalls.
    // =======================================================================
    ".balign 16",
    ".globl __rvisor_arm64_stub_vcpu_start",
    ".hidden __rvisor_arm64_stub_vcpu_start",
    "__rvisor_arm64_stub_vcpu_start:",

    // -----------------------------------------------------------------------
    // __rvisor_arm64_stub_sigrestorer: exact SA_RESTORER trampoline inside vCPU window
    // -----------------------------------------------------------------------
    "__rvisor_arm64_stub_sigrestorer:",
    "mov x8, #139",                         // SYS_RT_SIGRETURN
    "svc #0",
    "udf #0",

    // -----------------------------------------------------------------------
    // __rvisor_arm64_stub_sighandler(x0 = signo, x1 = siginfo*, x2 = ucontext*)
    // Always executes on the vCPU thread's own slot `sigaltstack` with all maskable
    // signals blocked by `sa_mask = -1`, so `ucontext_t*` is always valid and
    // `KICK_SIG` can never interrupt stub execution. The slot index comes from `sp`; a
    // guest can steer it onto another slot of the same space with a hand-built
    // `rt_sigreturn` frame, which cross-wires only that space's own vCPUs.
    // -----------------------------------------------------------------------
    ".balign 16",
    "__rvisor_arm64_stub_sighandler:",
    "stp x29, x30, [sp, #-80]!",
    "stp x19, x20, [sp, #16]",
    "stp x21, x22, [sp, #32]",
    "stp x23, x24, [sp, #48]",
    "stp x25, x26, [sp, #64]",

    "adr x19, __rvisor_arm64_stub_code_start", // x19 = stub_base (PC-relative)
    "mov x9, sp",
    "sub x9, x9, x19",
    "mov x10, #{ALTSTACKS_OFFSET}",
    "subs x9, x9, x10",
    "b.lo .Lst_arm64_sig_bad_slot",
    "lsr x9, x9, #{ALTSTACK_SHIFT}",           // x9 = slot
    "cmp x9, #{MAX_VCPU_SLOTS}",
    "b.hs .Lst_arm64_sig_bad_slot",
    "add x20, x19, #{SLOT_SHM_OFFSET}",
    "add x20, x20, x9, lsl #{SLOT_SHM_SHIFT}", // x20 = slot VcpuShm (RW)
    "add x21, x19, #{SLOT_RO_OFFSET}",
    "add x21, x21, x9, lsl #{SLOT_RO_SHIFT}",  // x21 = slot SlotRo (RO)
    "mov x22, x2",                             // x22 = ucontext_t*
    "mov x23, x1",                             // x23 = siginfo_t*
    "mov w24, w0",                             // w24 = signo
    "b .Lst_arm64_sig_guest_trap",

    ".Lst_arm64_sig_bad_slot:",
    "mov x0, #125",
    "mov x8, #94",                          // SYS_EXIT_GROUP
    "svc #0",
    "udf #0",

    // -----------------------------------------------------------------------
    // Spawner thread (Thread 1): x19 = stub_base, x20 = global shm, x21 = mm_req (RO).
    // Register-only loop: control flow depends only on registers and stub-RO
    // `MmReqPage`, so guest writes to RW memory can never steer it. Each request
    // clones one vCPU thread on slot `spawn_slot`'s altstack and acks with its tid.
    // -----------------------------------------------------------------------
    ".Lst_arm64_vspawn_start:",
    // Wake Thread 0 waiting on `shm.boot_notif_fd` from INSIDE Section 3!
    // Thread 0 publishes `STATE_STUB_READY` once `munmap`, `rt_sigaction`, and
    // `boot_notif_fd` are all complete.
    "dmb ish",
    "add x0, x20, #{OFF_BOOT_NOTIF_FD}",
    "mov x1, #1",                           // FUTEX_WAKE (shared)
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "mov w23, #0",                          // last spawn_seq

    ".Lst_arm64_vspawn_wait:",
    "add x9, x21, #{OFF_MM_SPAWN_SEQ}",
    "ldar w10, [x9]",
    "cmp w10, w23",
    "b.ne .Lst_arm64_vspawn_go",
    "mov x0, x9",                           // &mm_req.spawn_seq (RO shared futex)
    "mov x1, #0",                           // FUTEX_WAIT (shared)
    "mov w2, w23",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "b .Lst_arm64_vspawn_wait",

    ".Lst_arm64_vspawn_go:",
    "mov w23, w10",
    "ldr w25, [x21, #{OFF_MM_SPAWN_SLOT}]", // x25 = slot (zero-extended)
    "mov x0, #-22",                         // -EINVAL
    "cmp x25, #{MAX_VCPU_SLOTS}",
    "b.hs .Lst_arm64_vspawn_ack",
    "mov x1, #{ALTSTACKS_OFFSET}",
    "add x1, x19, x1",
    "add x1, x1, x25, lsl #{ALTSTACK_SHIFT}",
    "add x1, x1, #{ALTSTACK_STRIDE}",       // child sp = top of slot altstack
    "movz x0, #0x0711",                     // CLONE_VM|CLONE_FS|CLONE_FILES|SIGCHLD
    "movk x0, #0x0008, lsl #16",            // |CLONE_SETTLS (tls = 0); own thread group
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #220",                         // SYS_CLONE
    "svc #0",
    "cbz x0, .Lst_arm64_spawn_child",

    ".Lst_arm64_vspawn_ack:",
    "str x0, [x20, #{OFF_SPAWN_RET}]",      // child tid or -errno
    "add x9, x20, #{OFF_SPAWN_ACK_SEQ}",
    "stlr w23, [x9]",
    "dmb ish",
    "mov x0, x9",
    "mov x1, #1",                           // FUTEX_WAKE (shared)
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "b .Lst_arm64_vspawn_wait",

    // -----------------------------------------------------------------------
    // Fresh vCPU thread (x0 = 0 from clone): its own thread group with a copy of the
    // stub's handlers, registers inherited from the spawner, all signals blocked, no
    // altstack, sp = slot altstack top.
    // 1. Die with the stub: `PR_SET_PDEATHSIG(SIGKILL)`, then `getppid() == stub_pid`.
    // 2. Revoke clone + prctl + seccomp for this thread with the stub-RO no-clone filter.
    // 3. Build a minimal `rt_sigframe` whose `uc_stack` names the slot altstack, so the
    //    first `CMD_RESUME` enters the guest through `rt_sigreturn` exactly like a
    //    returning signal handler (restoring `sigaltstack` and the guest signal mask).
    // -----------------------------------------------------------------------
    ".Lst_arm64_spawn_child:",
    "mov x0, #1",                           // PR_SET_PDEATHSIG
    "mov x1, #9",                           // SIGKILL
    "mov x8, #167",                         // SYS_PRCTL
    "svc #0",
    "cbnz x0, .Lst_arm64_sig_bad_slot",
    "mov x8, #173",                         // SYS_GETPPID
    "svc #0",
    "ldr w9, [x21, #{OFF_MM_STUB_PID}]",
    "cmp w0, w9",
    "b.ne .Lst_arm64_sig_bad_slot",
    "mov x0, #{SECCOMP_SET_MODE_FILTER}",
    "mov x1, #0",
    "add x2, x21, #{OFF_MM_NOCLONE_FPROG}",
    "mov x8, #277",                         // SYS_SECCOMP
    "svc #0",
    "cbnz x0, .Lst_arm64_sig_bad_slot",

    "add x20, x19, #{SLOT_SHM_OFFSET}",
    "add x20, x20, x25, lsl #{SLOT_SHM_SHIFT}", // x20 = slot VcpuShm (RW)
    "add x21, x19, #{SLOT_RO_OFFSET}",
    "add x21, x21, x25, lsl #{SLOT_RO_SHIFT}",  // x21 = slot SlotRo (RO)

    "mov x11, #{FAKE_SIGFRAME_SIZE}",
    "sub x10, sp, x11",                     // x10 = rt_sigframe
    "mov x11, x10",
    "mov x12, #{FAKE_SIGFRAME_PAIRS}",
    ".Lst_arm64_child_zero_frame:",
    "stp xzr, xzr, [x11], #16",
    "subs x12, x12, #1",
    "b.ne .Lst_arm64_child_zero_frame",
    "add x22, x10, #128",                   // x22 = &frame.uc
    "mov x11, #{ALTSTACKS_OFFSET}",
    "add x11, x19, x11",
    "add x11, x11, x25, lsl #{ALTSTACK_SHIFT}",
    "add x11, x11, #{ALTSTACK_GUARD}",
    "str x11, [x22, #16]",                  // uc_stack.ss_sp
    "mov x11, #{ALTSTACK_SIZE}",
    "str x11, [x22, #32]",                  // uc_stack.ss_size
    "movz w11, #0x8001",
    "movk w11, #0x4650, lsl #16",           // FPSIMD_MAGIC
    "mov w12, #528",
    "add x13, x22, #{UC_RESERVED}",
    "stp w11, w12, [x13]",                  // zeroed fpsimd_context + zero end marker
    // Handler-shaped save area: `ret` from the resume path lands on the restorer.
    "sub sp, x10, #80",
    "adr x11, __rvisor_arm64_stub_sigrestorer",
    "stp xzr, x11, [sp]",

    "mov w0, #{STATE_STUB_READY}",
    "bl .Lst_arm64_publish_and_wake_warden",
    "bl .Lst_arm64_stub_cmd_loop",
    "b .Lst_arm64_sig_resume_guest",

    // --- Normal guest trap (SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG) ---
    ".Lst_arm64_sig_guest_trap:",
    // Save GPRs (`x[0..30], sp, pc, pstate` = 272 bytes = 17 pairs) from ucontext -> shm.regs.
    // ZERO 528-byte FP copy on hot path: live FPSIMD remains untouched in `ucontext->__reserved`!
    "add x10, x22, #{UC_REGS}",
    "add x11, x20, #{OFF_REGS}",
    "mov x12, #17",
    ".Lst_arm64_save_regs_loop:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne .Lst_arm64_save_regs_loop",
    // Save live `tpidr_el0` (1 cycle).
    "mrs x9, tpidr_el0",
    "str x9, [x20, #{OFF_REGS_TPIDR_EL0}]",
    "str xzr, [x20, #{OFF_REGS_ORIG_X0}]",

    // Save siginfo metadata.
    "str w24, [x20, #{OFF_SIG_SIGNO}]",
    "ldr w10, [x23, #4]",                   // si_errno (SECCOMP_RET_DATA tag on SIGSYS)
    "str w10, [x20, #{OFF_SIG_ERRNO}]",
    "ldr w9, [x23, #8]",                    // si_code
    "str w9, [x20, #{OFF_SIG_CODE}]",
    "ldr x10, [x23, #16]",                  // si_addr / si_call_addr
    "str x10, [x20, #{OFF_SIG_ADDR}]",
    "ldr w11, [x23, #28]",                  // si_arch (for SIGSYS)
    "str w11, [x20, #{OFF_SIG_ARCH}]",
    "str xzr, [x20, #{OFF_SIG_ESR}]",

    // Classify signo:
    // 1. SIGSYS (31): require `si_code == SYS_SECCOMP (1) && si_arch == AUDIT_ARCH_AARCH64`.
    "cmp w24, #31",
    "b.ne .Lst_arm64_sig_not_sys",
    "cmp w9, #{SYS_SECCOMP}",
    "b.ne .Lst_arm64_sig_other",
    "movz w12, #0x00B7",
    "movk w12, #0xC000, lsl #16",           // AUDIT_ARCH_AARCH64
    "cmp w11, w12",
    "b.ne .Lst_arm64_sig_other",
    "mov w13, #{EXIT_SYSCALL}",
    "str w13, [x20, #{OFF_SIG_EXIT_KIND}]",
    "b .Lst_arm64_sig_publish_exit",

    // 2. SIGSEGV (11): only address/protection page faults (`SEGV_MAPERR` = 1 or
    //    `SEGV_ACCERR` = 2) extract `ESR_MAGIC` (0x4553_5201) from `ucontext.__reserved`
    //    and report `EXIT_FAULT`. Every other `si_code` — user-sent (`SI_USER <= 0`,
    //    `SI_TKILL`) as well as non-page-fault kernel SIGSEGV (`SI_KERNEL` = 0x80,
    //    `SEGV_PKUERR`, `SEGV_MTEAERR`, `SEGV_MTESERR`) — is ALWAYS `EXIT_SIGNAL`,
    //    ignoring any stale `thread.fault_code` ESR record left behind by Linux arm64
    //    `setup_sigframe` from an earlier trap.
    ".Lst_arm64_sig_not_sys:",
    "cmp w24, #11",
    "b.ne .Lst_arm64_sig_not_segv",
    "sub w10, w9, #1",                      // w9 holds si_code; SEGV_MAPERR(1)->0, SEGV_ACCERR(2)->1
    "cmp w10, #1",                          // unsigned > 1 rejects <= 0 and >= 3
    "b.hi .Lst_arm64_sig_other",
    "add x10, x22, #{UC_RESERVED}",
    "mov x11, #0",
    "movz w12, #0x5201",
    "movk w12, #0x4553, lsl #16",           // ESR_MAGIC
    "mov x15, #0",
    ".Lst_arm64_esr_loop:",
    "add x13, x11, #8",
    "cmp x13, #4096",
    "b.hi .Lst_arm64_esr_done",
    "ldr w13, [x10, x11]",                  // head.magic
    "add x14, x11, #4",
    "ldr w14, [x10, x14]",                  // head.size
    "cmp w13, w12",
    "b.ne .Lst_arm64_esr_next",
    "cmp w14, #16",
    "b.lo .Lst_arm64_esr_done",
    "add x13, x11, #16",
    "cmp x13, #4096",
    "b.hi .Lst_arm64_esr_done",
    "add x13, x11, #8",
    "ldr x15, [x10, x13]",                  // esr_context.esr
    "b .Lst_arm64_esr_done",
    ".Lst_arm64_esr_next:",
    "cbz w13, .Lst_arm64_esr_done",
    "cmp w14, #16",
    "b.lo .Lst_arm64_esr_done",
    "tst w14, #15",
    "b.ne .Lst_arm64_esr_done",
    "add x11, x11, x14",
    "b .Lst_arm64_esr_loop",
    ".Lst_arm64_esr_done:",
    "str x15, [x20, #{OFF_SIG_ESR}]",
    "mov w13, #{EXIT_FAULT}",
    "str w13, [x20, #{OFF_SIG_EXIT_KIND}]",
    "b .Lst_arm64_sig_publish_exit",

    // 3. KICK_SIG (64 = SIGRTMAX): check the slot's RO `notif_gen == run_gen` (odd)
    //    to distinguish `USER_NOTIF` `-514`/`-516` syscall interruption from async kick!
    ".Lst_arm64_sig_not_segv:",
    "cmp w24, #{KICK_SIG}",
    "b.ne .Lst_arm64_sig_other",
    "add x9, x21, #{OFF_SLOT_NOTIF_GEN}",
    "ldar x10, [x9]",
    "add x9, x21, #{OFF_SLOT_RUN_GEN}",
    "ldar x11, [x9]",
    "tbz x11, #0, .Lst_arm64_sig_is_kicked",
    "cmp x10, x11",
    "b.eq .Lst_arm64_sig_is_notif_syscall",
    ".Lst_arm64_sig_is_kicked:",
    "mov w13, #{EXIT_KICKED}",
    "str w13, [x20, #{OFF_SIG_EXIT_KIND}]",
    "b .Lst_arm64_sig_publish_exit",
    ".Lst_arm64_sig_is_notif_syscall:",
    "mov w13, #{EXIT_NOTIF_SYSCALL}",
    "str w13, [x20, #{OFF_SIG_EXIT_KIND}]",
    "b .Lst_arm64_sig_publish_exit",

    // 4. All other signals (`SIGBUS`, `SIGILL`, `SIGTRAP`, `SIGFPE`, non-seccomp `SIGSYS`).
    ".Lst_arm64_sig_other:",
    "mov w13, #{EXIT_SIGNAL}",
    "str w13, [x20, #{OFF_SIG_EXIT_KIND}]",

    ".Lst_arm64_sig_publish_exit:",
    "mov w0, #{STATE_STUB_EXIT}",
    "bl .Lst_arm64_publish_and_wake_warden",
    "bl .Lst_arm64_stub_cmd_loop",

    // --- Restore guest registers into ucontext_t (x22) and rt_sigreturn ---
    ".Lst_arm64_sig_resume_guest:",
    "add x10, x20, #{OFF_REGS}",
    "add x11, x22, #{UC_REGS}",
    "mov x12, #17",
    ".Lst_arm64_restore_regs_loop:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne .Lst_arm64_restore_regs_loop",
    "ldr x9, [x20, #{OFF_REGS_TPIDR_EL0}]",
    "msr tpidr_el0, x9",

    // Atomically unmask ONLY the 7 trapped signals on rt_sigreturn; keep all other
    // maskable signals blocked.
    "movz x9, #{GUEST_MASK_H0}",
    "movk x9, #{GUEST_MASK_H1}, lsl #16",
    "movk x9, #{GUEST_MASK_H2}, lsl #32",
    "movk x9, #{GUEST_MASK_H3}, lsl #48",
    "str x9, [x22, #{UC_SIGMASK}]",

    "mov w9, #{STATE_STUB_RUNNING}",
    "stlr w9, [x20]",

    "ldp x25, x26, [sp, #64]",
    "ldp x23, x24, [sp, #48]",
    "ldp x21, x22, [sp, #32]",
    "ldp x19, x20, [sp, #16]",
    "ldp x29, x30, [sp], #80",
    "ret",

    // -----------------------------------------------------------------------
    // vCPU command loop: .Lst_arm64_stub_cmd_loop
    // (x19 = stub_base, x20 = slot shm, x21 = slot RO, x22 = ucontext_t*)
    // Spins briefly (`spin_ticks` from RO MmReqPage, when RO `SlotRo::spin_hint` says so)
    // then sleeps on `FUTEX_WAIT`.
    // Executes ONLY vCPU commands (RESUME, GET_FP, SET_FP, DRAIN_KICK).
    // -----------------------------------------------------------------------
    ".balign 16",
    ".Lst_arm64_stub_cmd_loop:",
    "stp x29, x30, [sp, #-16]!",

    ".Lst_arm64_cmd_wait_start:",
    "ldar w9, [x20]",
    "cmp w9, #{STATE_WARDEN_CMD}",
    "b.eq .Lst_arm64_cmd_dispatch",

    // Spin phase (spin_ticks from RO MmReqPage, the warden's spin hint from RO SlotRo).
    "add x12, x19, #{MM_REQ_OFFSET}",
    "ldr x12, [x12, #{OFF_MM_SPIN_TICKS}]",
    "cbz x12, .Lst_arm64_cmd_futex_loop",
    "ldr w13, [x21, #{OFF_SLOT_SPIN_HINT}]",
    "cbz w13, .Lst_arm64_cmd_futex_loop",
    "mrs x10, cntvct_el0",
    ".Lst_arm64_cmd_spin_outer:",
    "mov w13, #16",
    ".Lst_arm64_cmd_spin_inner:",
    "yield",
    "ldar w9, [x20]",
    "cmp w9, #{STATE_WARDEN_CMD}",
    "b.eq .Lst_arm64_cmd_dispatch",
    "subs w13, w13, #1",
    "b.ne .Lst_arm64_cmd_spin_inner",
    "mrs x11, cntvct_el0",
    "sub x11, x11, x10",
    "cmp x11, x12",
    "b.lo .Lst_arm64_cmd_spin_outer",

    // Futex sleep phase (Dekker-ordered against warden's SeqCst store + load).
    ".Lst_arm64_cmd_futex_loop:",
    "ldar w9, [x20]",
    "cmp w9, #{STATE_WARDEN_CMD}",
    "b.eq .Lst_arm64_cmd_dispatch",
    "mov w10, #1",
    "add x11, x20, #{OFF_STUB_SLEEPING}",
    "stlr w10, [x11]",
    "dmb ish",
    "ldar w9, [x20]",
    "cmp w9, #{STATE_WARDEN_CMD}",
    "b.eq .Lst_arm64_cmd_clear_sleep_dispatch",
    "mov x0, x20",                          // &shm.state
    "mov x1, #0",                           // FUTEX_WAIT (shared)
    "mov w2, w9",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "add x11, x20, #{OFF_STUB_SLEEPING}",
    "stlr wzr, [x11]",
    "b .Lst_arm64_cmd_futex_loop",

    ".Lst_arm64_cmd_clear_sleep_dispatch:",
    "add x11, x20, #{OFF_STUB_SLEEPING}",
    "stlr wzr, [x11]",

    ".Lst_arm64_cmd_dispatch:",
    "ldr w9, [x20, #{OFF_CMD}]",
    "cmp w9, #{CMD_RESUME}",
    "b.eq .Lst_arm64_cmd_return_resume",
    "cmp w9, #{CMD_GET_FP}",
    "b.eq .Lst_arm64_cmd_get_fp",
    "cmp w9, #{CMD_SET_FP}",
    "b.eq .Lst_arm64_cmd_set_fp",
    "cmp w9, #{CMD_DRAIN_KICK}",
    "b.eq .Lst_arm64_cmd_drain_kick",
    "mov x9, #-22",                         // -EINVAL
    "str x9, [x20, #{OFF_RPC_RET}]",
    "b .Lst_arm64_cmd_reply_ready",

    ".Lst_arm64_cmd_return_resume:",
    "ldp x29, x30, [sp], #16",
    "ret",

    // --- CMD_GET_FP: walk ucontext.__reserved for FPSIMD_MAGIC and transpose -> shm.fp_buf ---
    ".Lst_arm64_cmd_get_fp:",
    "add x10, x22, #{UC_RESERVED}",
    "mov x11, #0",
    "movz w12, #0x8001",
    "movk w12, #0x4650, lsl #16",           // FPSIMD_MAGIC
    ".Lst_arm64_get_fp_find:",
    "add x13, x11, #8",
    "cmp x13, #4096",
    "b.hi .Lst_arm64_get_fp_default",
    "ldr w13, [x10, x11]",                  // head.magic
    "add x14, x11, #4",
    "ldr w14, [x10, x14]",                  // head.size
    "cmp w13, w12",
    "b.ne .Lst_arm64_get_fp_next",
    "cmp w14, #528",
    "b.ne .Lst_arm64_get_fp_default",
    "add x13, x11, #528",
    "cmp x13, #4096",
    "b.hi .Lst_arm64_get_fp_default",
    // Found fpsimd_context at x10 + x11: transpose (head, fpsr, fpcr, vregs[32])
    // -> FpState { vregs[32], fpsr, fpcr, _reserved: [0, 0] }.
    "add x10, x10, x11",
    "add x15, x20, #{OFF_FP_BUF}",
    "ldr x13, [x10, #8]",                   // (fpsr: u32, fpcr: u32)
    "str x13, [x15, #512]",
    "str xzr, [x15, #520]",                 // _reserved = [0, 0]
    "add x10, x10, #16",                    // &fpsimd_context.vregs[0]
    "mov x12, #32",                         // 32 x 16 = 512 bytes
    ".Lst_arm64_get_fp_copy:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x15], #16",
    "subs x12, x12, #1",
    "b.ne .Lst_arm64_get_fp_copy",
    "str xzr, [x20, #{OFF_RPC_RET}]",
    "b .Lst_arm64_cmd_reply_ready",

    ".Lst_arm64_get_fp_next:",
    "cbz w13, .Lst_arm64_get_fp_default",
    "cmp w14, #16",
    "b.lo .Lst_arm64_get_fp_default",
    "tst w14, #15",
    "b.ne .Lst_arm64_get_fp_default",
    "add x11, x11, x14",
    "b .Lst_arm64_get_fp_find",

    ".Lst_arm64_get_fp_default:",
    "add x15, x20, #{OFF_FP_BUF}",
    "mov x12, #33",                         // 33 * 16 = 528 bytes
    ".Lst_arm64_get_fp_zero:",
    "stp xzr, xzr, [x15], #16",
    "subs x12, x12, #1",
    "b.ne .Lst_arm64_get_fp_zero",
    "str xzr, [x20, #{OFF_RPC_RET}]",
    "b .Lst_arm64_cmd_reply_ready",

    // --- CMD_SET_FP: write fresh fpsimd_context + (0,0) end marker at ucontext.__reserved[0] ---
    // Overwriting with clean `{fpsimd_context, end_marker}` also clears any stale SVE/extended
    // vector records so a previous vCPU's upper vector lanes can never leak across switches.
    ".Lst_arm64_cmd_set_fp:",
    "add x11, x22, #{UC_RESERVED}",
    "add x10, x20, #{OFF_FP_BUF}",
    "movz w12, #0x8001",
    "movk w12, #0x4650, lsl #16",           // FPSIMD_MAGIC
    "mov w13, #528",                        // FPSIMD_CONTEXT_SIZE
    "str w12, [x11, #0]",
    "str w13, [x11, #4]",
    "ldr x14, [x10, #512]",                 // (fpsr: u32, fpcr: u32)
    "str x14, [x11, #8]",
    "add x11, x11, #16",                    // &fpsimd_context.vregs[0]
    "mov x12, #32",                         // 32 x 16 = 512 bytes
    ".Lst_arm64_set_fp_copy:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne .Lst_arm64_set_fp_copy",
    "str xzr, [x11, #0]",                   // terminating { magic: 0, size: 0 } end marker
    "str xzr, [x20, #{OFF_RPC_RET}]",
    "b .Lst_arm64_cmd_reply_ready",

    // --- CMD_DRAIN_KICK: drain ALL queued KICK_SIG(64) via rt_sigtimedwait loop ---
    ".Lst_arm64_cmd_drain_kick:",
    "sub sp, sp, #32",
    "movz x9, #0x8000, lsl #48",            // KICK_SIG_MASK = 1u64 << 63 ({SIGRTMAX})
    "str x9, [sp, #0]",
    "stp xzr, xzr, [sp, #8]",               // timespec { tv_sec: 0, tv_nsec: 0 }
    ".Lst_arm64_cmd_drain_kick_loop:",
    "mov x0, sp",
    "mov x1, #0",
    "add x2, sp, #8",
    "mov x3, #8",
    "mov x8, #137",                         // SYS_RT_SIGTIMEDWAIT
    "svc #0",
    "cmp x0, #0",
    "b.gt .Lst_arm64_cmd_drain_kick_loop",  // drained one queued RT kick; drain any more
    "cmn x0, #4",                           // -EINTR
    "b.eq .Lst_arm64_cmd_drain_kick_loop",
    "add sp, sp, #32",
    "str xzr, [x20, #{OFF_RPC_RET}]",

    ".Lst_arm64_cmd_reply_ready:",
    "mov w0, #{STATE_STUB_READY}",
    "bl .Lst_arm64_publish_and_wake_warden",
    "b .Lst_arm64_cmd_wait_start",

    // -----------------------------------------------------------------------
    // Helper: .Lst_arm64_publish_and_wake_warden(w0 = new_state, x20 = shm)
    // -----------------------------------------------------------------------
    ".Lst_arm64_publish_and_wake_warden:",
    "stlr w0, [x20]",
    "dmb ish",
    "ldr w10, [x20, #{OFF_WARDEN_SLEEPING}]",
    "cbz w10, .Lst_arm64_pub_done",
    "mov x0, x20",
    "mov x1, #1",                           // FUTEX_WAKE (shared)
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    ".Lst_arm64_pub_done:",
    "ret",

    // Explicit trailing `udf #0` so no `svc #0` inside Section 3 can ever yield
    // `seccomp_data.instruction_pointer == __rvisor_arm64_stub_code_end`.
    "udf #0",

    ".globl __rvisor_arm64_stub_code_end",
    ".hidden __rvisor_arm64_stub_code_end",
    "__rvisor_arm64_stub_code_end:",
    ".popsection",

    // -----------------------------------------------------------------------
    // Dedicated raw-cloned process-lifetime spawner loop (`rseq == NULL`,
    // `robust_list == NULL`, `tpidr_el0 == 0`, all maskable signals blocked).
    // Entered with x19 = &SpawnRequest.
    // -----------------------------------------------------------------------
    ".pushsection .text,\"ax\",@progbits",
    ".p2align 4",
    ".globl __rvisor_arm64_systrap_spawner_loop",
    ".hidden __rvisor_arm64_systrap_spawner_loop",
    "__rvisor_arm64_systrap_spawner_loop:",
    ".Lst_arm64_spawner_wait:",
    "ldar w9, [x19]",                       // req.state (+0)
    "cmp w9, #1",
    "b.eq .Lst_arm64_spawner_clone",
    "mov x0, x19",
    "mov x1, #128",                         // FUTEX_WAIT_PRIVATE
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "b .Lst_arm64_spawner_wait",

    ".Lst_arm64_spawner_clone:",
    "mov x0, #17",                          // SIGCHLD (NO CLONE_FILES!)
    "mov x1, #0",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #220",                         // SYS_CLONE
    "svc #0",
    "cbz x0, .Lst_arm64_spawner_child",

    // Parent (spawner thread): store pid/-errno, release state=0, wake caller.
    "str x0, [x19, #{REQ_RESULT}]",
    "stlr wzr, [x19]",
    "dmb ish",
    "mov x0, x19",
    "mov x1, #129",                         // FUTEX_WAKE_PRIVATE
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98",                          // SYS_FUTEX
    "svc #0",
    "b .Lst_arm64_spawner_wait",

    // Child process: pure-asm bootstrap (zero Rust code, zero glibc/rseq/TLS,
    // zero stack accesses until pivoting into `stub_reserved`).
    ".Lst_arm64_spawner_child:",
    // 1. Unless transferable lifeline mode is enabled (`skip_pdeathsig != 0`),
    //    set PR_SET_PDEATHSIG(SIGKILL) + verify ppid == warden_pid.
    "ldr w9, [x19, #{REQ_SKIP_PDEATHSIG}]",
    "cbnz w9, .Lst_arm64_child_skip_pdeathsig",
    "mov x0, #1",                           // PR_SET_PDEATHSIG
    "mov x1, #9",                           // SIGKILL
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",                         // SYS_PRCTL
    "svc #0",
    "cbnz x0, .Lst_arm64_child_die_101",

    "mov x8, #173",                         // SYS_GETPPID
    "svc #0",
    "ldrsw x9, [x19, #{REQ_WARDEN_PID}]",
    "cmp x0, x9",
    "b.ne .Lst_arm64_child_die_102",
    ".Lst_arm64_child_skip_pdeathsig:",

    // 2. Probe a free 256 KiB slot inside ARM64_LAYOUT.stub_reserved (256 MiB stride).
    "mov x22, #0",                          // probe counter
    "ldr x23, [x19, #{REQ_PROBE_START_SLOT}]",
    ".Lst_arm64_child_probe_loop:",
    "cmp x22, #{STUB_BASE_PROBES}",
    "b.hs .Lst_arm64_child_die_103",
    "add x9, x23, x22",
    "and x9, x9, #{STUB_BASE_SLOT_MASK}",
    "lsl x9, x9, #{STUB_BASE_STEP_SHIFT}",
    "movz x20, #0x7F00, lsl #32",           // STUB_RESERVED_START
    "add x20, x20, x9",                     // candidate stub_base

    "mov x0, x20",
    "mov x1, #{STUB_REGION_SIZE}",
    "mov x2, #0",                           // PROT_NONE reservation
    "movz x3, #0x0022",                     // MAP_PRIVATE | MAP_ANONYMOUS
    "movk x3, #0x0010, lsl #16",            // | MAP_FIXED_NOREPLACE
    "mov x4, #-1",
    "mov x5, #0",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "cmp x0, x20",
    "b.eq .Lst_arm64_child_probe_ok",
    "add x22, x22, #1",
    "b .Lst_arm64_child_probe_loop",

    ".Lst_arm64_child_probe_ok:",
    // 3. Map sealed PIC code RX at stub_base + STUB_CODE_OFFSET (`MAP_SHARED | MAP_FIXED`).
    //    `code_fd` is `O_RDONLY` and carries `F_SEAL_WRITE`, so Linux clears `VM_MAYWRITE`
    //    without hitting pre-6.13 `shmem_mmap` `F_SEAL_WRITE` `-EPERM`.
    "mov x0, x20",
    "mov x1, #{STUB_CODE_SIZE}",
    "mov x2, #{PROT_RX}",
    "mov x3, #{MAP_SHARED_FIXED}",
    "ldrsw x4, [x19, #{REQ_CODE_FD}]",
    "mov x5, #0",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "cmp x0, x20",
    "b.ne .Lst_arm64_child_die_104",

    // 4. Map `MmReqPage` + per-slot `SlotRo` READ-ONLY at stub_base + MM_REQ_OFFSET
    //    (`O_RDONLY` fd -> no VM_MAYWRITE).
    "add x9, x20, #{MM_REQ_OFFSET}",
    "mov x0, x9",
    "movz x1, #{RO_SIZE_LO}",
    "movk x1, #{RO_SIZE_HI}, lsl #16",
    "mov x2, #{PROT_R}",
    "mov x3, #{MAP_SHARED_FIXED}",
    "ldrsw x4, [x19, #{REQ_MM_REQ_FD}]",
    "mov x5, #0",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "add x9, x20, #{MM_REQ_OFFSET}",
    "cmp x0, x9",
    "b.ne .Lst_arm64_child_die_108",

    // 5. Map RW global `ShmControl` + per-slot `VcpuShm` pages at stub_base + SHM_OFFSET.
    "add x21, x20, #{SHM_OFFSET}",
    "mov x0, x21",
    "movz x1, #{SHM_SIZE_LO}",
    "movk x1, #{SHM_SIZE_HI}, lsl #16",
    "mov x2, #{PROT_RW}",
    "mov x3, #{MAP_SHARED_FIXED}",
    "ldrsw x4, [x19, #{REQ_SHM_FD}]",
    "mov x5, #0",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "cmp x0, x21",
    "b.ne .Lst_arm64_child_die_105",

    // 6. Slot 0's usable altstack is RW from boot, so the warden kicks its spawn the
    //    moment the spawner is ready, with no MM RPC; slots 1.. stay `PROT_NONE` until
    //    the warden spawns them.
    "mov x9, #{ALTSTACKS_OFFSET}",
    "add x0, x20, x9",
    "add x0, x0, #{ALTSTACK_GUARD}",
    "mov x1, #{ALTSTACK_SIZE}",
    "mov x2, #{PROT_RW}",
    "mov x8, #226",                         // SYS_MPROTECT
    "svc #0",
    "cbnz x0, .Lst_arm64_child_die_111",

    // 7. Map 32 KiB MM/bootstrap stack RW at stub_base + STUB_MM_STACK_OFFSET (4 KiB guard below).
    "add x9, x20, #{MM_STACK_OFF}",
    "mov x0, x9",
    "mov x1, #{MM_STACK_SIZE}",
    "mov x2, #{PROT_RW}",
    "mov x3, #{MAP_ANON_FIXED}",
    "mov x4, #-1",
    "mov x5, #0",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "add x9, x20, #{MM_STACK_OFF}",
    "cmp x0, x9",
    "b.ne .Lst_arm64_child_die_107",

    // 8. Map 32 KiB spawner-thread stack RW at stub_base + STUB_SPAWNER_STACK_OFFSET (4 KiB guard below).
    "add x9, x20, #{SPAWNER_STACK_OFF}",
    "mov x0, x9",
    "mov x1, #{SPAWNER_STACK_SIZE}",
    "mov x2, #{PROT_RW}",
    "mov x3, #{MAP_ANON_FIXED}",
    "mov x4, #-1",
    "mov x5, #0",
    "mov x8, #222",                         // SYS_MMAP
    "svc #0",
    "add x9, x20, #{SPAWNER_STACK_OFF}",
    "cmp x0, x9",
    "b.ne .Lst_arm64_child_die_110",

    // 9. Record chosen `stub_base` and patch `stub_hi` / `stub_lo` + `fprog.filter`
    //    in BOTH vCPU and MM seccomp BPF templates (relative offsets pre-populated by warden).
    "str x20, [x21, #{OFF_STUB_BASE}]",
    "lsr x9, x20, #32",                     // w9 = stub_hi
    "mov w10, w20",                         // w10 = stub_lo

    "str w9, [x21, #{OFF_VCPU_BPF_F3_K}]",
    "ldr w11, [x21, #{OFF_VCPU_BPF_F5_K}]",
    "add w11, w11, w10",
    "str w11, [x21, #{OFF_VCPU_BPF_F5_K}]",
    "ldr w11, [x21, #{OFF_VCPU_BPF_F6_K}]",
    "add w11, w11, w10",
    "str w11, [x21, #{OFF_VCPU_BPF_F6_K}]",
    "add x12, x21, #{OFF_VCPU_BPF_FILTERS}",
    "str x12, [x21, #{OFF_VCPU_BPF_FPROG_FILTER}]",

    "str w9, [x21, #{OFF_MM_BPF_F3_K}]",
    "ldr w11, [x21, #{OFF_MM_BPF_F5_K}]",
    "add w11, w11, w10",
    "str w11, [x21, #{OFF_MM_BPF_F5_K}]",
    "ldr w11, [x21, #{OFF_MM_BPF_F6_K}]",
    "add w11, w11, w10",
    "str w11, [x21, #{OFF_MM_BPF_F6_K}]",
    "add x12, x21, #{OFF_MM_BPF_FILTERS}",
    "str x12, [x21, #{OFF_MM_BPF_FPROG_FILTER}]",

    // 10. Place child socket at STUB_SOCK_FD (3) and reply memfd at STUB_REPLY_FD (4) via
    //     `dup3`, close fds 0, 1, 2, and close everything >= 5 via `close_range` (with fallback).
    //     All mmaps are complete, so only `child_sock` (w22) and `reply_fd` (w23) are needed.
    "ldr w22, [x19, #{REQ_CHILD_SOCK_FD}]",
    "ldr w23, [x19, #{REQ_REPLY_FD}]",
    "cmp w23, #{STUB_SOCK_FD}",
    "b.ne .Lst_arm64_child_reply_not_sock",
    "mov w1, #5",
    "mov w9, #6",
    "cmp w22, #5",
    "csel w1, w9, w1, eq",                  // tmp = (child_sock == 5) ? 6 : 5
    "mov w0, w23",
    "mov w23, w1",
    "mov x2, #0",                           // flags = 0
    "mov x8, #24",                          // SYS_DUP3
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_child_die_112",
    ".Lst_arm64_child_reply_not_sock:",

    "cmp w22, #{STUB_SOCK_FD}",
    "b.eq .Lst_arm64_child_sock_ready",
    "mov w0, w22",
    "mov x1, #{STUB_SOCK_FD}",
    "mov x2, #0",                           // flags = 0
    "mov x8, #24",                          // SYS_DUP3
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_child_die_109",
    ".Lst_arm64_child_sock_ready:",

    "cmp w23, #{STUB_REPLY_FD}",
    "b.eq .Lst_arm64_child_reply_ready",
    "mov w0, w23",
    "mov x1, #{STUB_REPLY_FD}",
    "mov x2, #0",                           // flags = 0
    "mov x8, #24",                          // SYS_DUP3
    "svc #0",
    "tbnz x0, #63, .Lst_arm64_child_die_112",
    ".Lst_arm64_child_reply_ready:",

    "mov x0, #0",                           // close(0)
    "mov x8, #57",                          // SYS_CLOSE
    "svc #0",
    "mov x0, #1",                           // close(1)
    "mov x8, #57",
    "svc #0",
    "mov x0, #2",                           // close(2)
    "mov x8, #57",
    "svc #0",

    "mov w0, #{STUB_REPLY_FD_NEXT}",        // 5
    "mov w1, #-1",                          // 0xffffffff
    "mov x2, #0",
    "mov x8, #436",                         // SYS_CLOSE_RANGE
    "svc #0",
    "cbz x0, .Lst_arm64_child_fds_done",

    // Fallback when close_range is unavailable: close 5..max_fd_fallback
    // plus any explicitly passed fd >= max_fd_fallback.
    "mov w22, #{STUB_REPLY_FD_NEXT}",
    "ldr w23, [x19, #{REQ_MAX_FD_FALLBACK}]",
    ".Lst_arm64_child_close_loop:",
    "cmp w22, w23",
    "b.hs .Lst_arm64_child_close_explicit",
    "mov w0, w22",
    "mov x8, #57",                          // SYS_CLOSE
    "svc #0",
    "add w22, w22, #1",
    "b .Lst_arm64_child_close_loop",

    ".Lst_arm64_child_close_explicit:",
    "ldr w0, [x19, #{REQ_CODE_FD}]",
    "cmp w0, w23",
    "b.lo .Lst_arm64_ce_1",
    "mov x8, #57",
    "svc #0",
    ".Lst_arm64_ce_1:",
    "ldr w0, [x19, #{REQ_MM_REQ_FD}]",
    "cmp w0, w23",
    "b.lo .Lst_arm64_ce_2",
    "mov x8, #57",
    "svc #0",
    ".Lst_arm64_ce_2:",
    "ldr w0, [x19, #{REQ_SHM_FD}]",
    "cmp w0, w23",
    "b.lo .Lst_arm64_ce_3",
    "mov x8, #57",
    "svc #0",
    ".Lst_arm64_ce_3:",
    "ldr w0, [x19, #{REQ_PARENT_SOCK_FD}]",
    "cmp w0, w23",
    "b.lo .Lst_arm64_ce_4",
    "mov x8, #57",
    "svc #0",
    ".Lst_arm64_ce_4:",
    "ldr w0, [x19, #{REQ_CHILD_SOCK_FD}]",
    "cmp w0, w23",
    "b.lo .Lst_arm64_ce_5",
    "mov x8, #57",
    "svc #0",
    ".Lst_arm64_ce_5:",
    "ldr w0, [x19, #{REQ_REPLY_FD}]",
    "cmp w0, w23",
    "b.lo .Lst_arm64_child_fds_done",
    "mov x8, #57",
    "svc #0",

    ".Lst_arm64_child_fds_done:",
    // 11. Pivot stack into stub_reserved and branch to PIC __rvisor_arm64_stub_entry(x0 = stub_base).
    "ldr x9, [x19, #{REQ_ENTRY_OFF}]",
    "add x9, x9, x20",
    "add x10, x20, #{MM_STACK_TOP}",
    "mov sp, x10",
    "mov x29, #0",
    "mov x30, #0",
    "mov x0, x20",
    "br x9",

    ".Lst_arm64_child_die_101: mov x0, #101; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_102: mov x0, #102; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_103: mov x0, #103; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_104: mov x0, #104; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_105: mov x0, #105; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_107: mov x0, #107; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_108: mov x0, #108; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_109: mov x0, #109; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_110: mov x0, #110; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_111: mov x0, #111; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die_112: mov x0, #112; b .Lst_arm64_child_die",
    ".Lst_arm64_child_die:",
    "mov x8, #94",                          // SYS_EXIT_GROUP
    "svc #0",
    "udf #0",
    ".popsection",

    MM_REQ_OFFSET = const MM_REQ_OFFSET,
    RO_SIZE_LO = const (RO_SIZE & 0xffff),
    RO_SIZE_HI = const (RO_SIZE >> 16),
    SHM_OFFSET = const SHM_OFFSET,
    SHM_SIZE_LO = const (SHM_SIZE & 0xffff),
    SHM_SIZE_HI = const (SHM_SIZE >> 16),
    SLOT_RO_OFFSET = const SLOT_RO_OFFSET,
    SLOT_RO_SHIFT = const SLOT_RO_SHIFT,
    SLOT_SHM_OFFSET = const SLOT_SHM_OFFSET,
    SLOT_SHM_SHIFT = const SLOT_SHM_SHIFT,
    MAX_VCPU_SLOTS = const MAX_VCPU_SLOTS,
    ALTSTACKS_OFFSET = const ALTSTACKS_OFFSET,
    ALTSTACK_SHIFT = const ALTSTACK_SHIFT,
    ALTSTACK_STRIDE = const ALTSTACK_STRIDE,
    ALTSTACK_GUARD = const ALTSTACK_GUARD,
    ALTSTACK_SIZE = const ALTSTACK_SIZE,
    FAKE_SIGFRAME_SIZE = const FAKE_SIGFRAME_SIZE,
    FAKE_SIGFRAME_PAIRS = const (FAKE_SIGFRAME_SIZE / 16),
    STUB_BASE_PROBES = const STUB_BASE_PROBES,
    STUB_BASE_SLOT_MASK = const STUB_BASE_SLOT_MASK,
    STUB_BASE_STEP_SHIFT = const STUB_BASE_STEP_SHIFT,
    STUB_REGION_SIZE = const STUB_REGION_SIZE,
    STUB_CODE_SIZE = const STUB_CODE_SIZE,
    MM_STACK_OFF = const STUB_MM_STACK_OFFSET,
    MM_STACK_SIZE = const STUB_MM_STACK_SIZE,
    MM_STACK_TOP = const STUB_MM_STACK_TOP,
    SPAWNER_STACK_OFF = const STUB_SPAWNER_STACK_OFFSET,
    SPAWNER_STACK_SIZE = const STUB_SPAWNER_STACK_SIZE,
    SPAWNER_STACK_TOP = const STUB_SPAWNER_STACK_TOP,
    STUB_SOCK_FD = const STUB_SOCK_FD,
    STUB_REPLY_FD = const STUB_REPLY_FD,
    STUB_REPLY_FD_NEXT = const (STUB_REPLY_FD + 1),
    MSG_PEEK_DONTWAIT = const MSG_PEEK_DONTWAIT,
    SECCOMP_SET_MODE_FILTER = const SECCOMP_SET_MODE_FILTER,
    SECCOMP_FILTER_FLAG_NEW_LISTENER = const SECCOMP_FILTER_FLAG_NEW_LISTENER,
    SYS_SECCOMP = const SYS_SECCOMP,
    SIGCHLD = const SIGCHLD,
    KICK_SIG = const KICK_SIG,
    GUEST_MASK_H0 = const GUEST_MASK_H0,
    GUEST_MASK_H1 = const GUEST_MASK_H1,
    GUEST_MASK_H2 = const GUEST_MASK_H2,
    GUEST_MASK_H3 = const GUEST_MASK_H3,
    MAP_SHARED_FIXED = const MAP_SHARED_FIXED,
    MAP_ANON_FIXED = const MAP_ANON_FIXED,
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
    EXIT_NOTIF_SYSCALL = const EXIT_NOTIF_SYSCALL,

    UC_SIGMASK = const UC_SIGMASK,
    UC_REGS = const UC_REGS,
    UC_RESERVED = const UC_RESERVED,

    OFF_MM_CMD = const offset_of!(MmReqPage, mm_cmd),
    OFF_MM_SPIN_TICKS = const offset_of!(MmReqPage, spin_ticks),
    OFF_MM_SPIN_HINT = const offset_of!(MmReqPage, mm_spin_hint),
    OFF_MM_ARG0 = const offset_of!(MmReqPage, mm_arg0),
    OFF_MM_ARG1 = const offset_of!(MmReqPage, mm_arg1),
    OFF_MM_ARG2 = const offset_of!(MmReqPage, mm_arg2),
    OFF_MM_ARG3 = const offset_of!(MmReqPage, mm_arg3),
    OFF_MM_ARG4 = const offset_of!(MmReqPage, mm_arg4),
    OFF_MM_ARG5 = const offset_of!(MmReqPage, mm_arg5),
    OFF_MM_LIFELINE_TS = const offset_of!(MmReqPage, lifeline_tv_sec),
    OFF_MM_SPAWN_SEQ = const offset_of!(MmReqPage, spawn_seq),
    OFF_MM_SPAWN_SLOT = const offset_of!(MmReqPage, spawn_slot),
    OFF_MM_STUB_PID = const offset_of!(MmReqPage, stub_pid),
    OFF_MM_NOCLONE_FPROG = const offset_of!(MmReqPage, noclone_fprog),
    OFF_SLOT_RUN_GEN = const offset_of!(SlotRo, run_gen),
    OFF_SLOT_NOTIF_GEN = const offset_of!(SlotRo, notif_gen),
    OFF_SLOT_SPIN_HINT = const offset_of!(SlotRo, spin_hint),

    OFF_STUB_SLEEPING = const offset_of!(ShmHeader, stub_sleeping),
    OFF_WARDEN_SLEEPING = const offset_of!(ShmHeader, warden_sleeping),
    OFF_CMD = const offset_of!(ShmHeader, cmd),
    OFF_STUB_BASE = const offset_of!(ShmHeader, stub_base),
    OFF_RPC_RET = const offset_of!(ShmHeader, rpc_ret),
    OFF_STUB_ERR = const offset_of!(ShmHeader, stub_err),
    OFF_BOOT_NOTIF_FD = const offset_of!(ShmControl, boot_notif_fd),
    OFF_MM_ACK_SEQ = const offset_of!(ShmControl, mm_ack_seq),
    OFF_MM_SLEEPING = const offset_of!(ShmControl, mm_sleeping),
    OFF_MM_WARDEN_SLEEPING = const offset_of!(ShmControl, mm_warden_sleeping),
    OFF_MM_ERR = const offset_of!(ShmControl, mm_err),
    OFF_SPAWN_ACK_SEQ = const offset_of!(ShmControl, spawn_ack_seq),
    OFF_SPAWN_RET = const offset_of!(ShmControl, spawn_ret),
    OFF_SIG_EXIT_KIND = const offset_of!(VcpuShm, sig_exit_kind),
    OFF_SIG_SIGNO = const offset_of!(VcpuShm, sig_signo),
    OFF_SIG_CODE = const offset_of!(VcpuShm, sig_code),
    OFF_SIG_ARCH = const offset_of!(VcpuShm, sig_arch),
    OFF_SIG_ADDR = const offset_of!(VcpuShm, sig_addr),
    OFF_SIG_ESR = const offset_of!(VcpuShm, sig_esr),
    OFF_SIG_ERRNO = const offset_of!(VcpuShm, sig_errno),
    OFF_REGS = const offset_of!(VcpuShm, regs),
    OFF_REGS_TPIDR_EL0 = const (offset_of!(VcpuShm, regs) + offset_of!(Regs, tpidr_el0)),
    OFF_REGS_ORIG_X0 = const (offset_of!(VcpuShm, regs) + offset_of!(Regs, orig_x0)),
    OFF_FP_BUF = const offset_of!(VcpuShm, fp_buf),

    OFF_VCPU_BPF_FPROG = const offset_of!(ShmControl, vcpu_bpf_fprog),
    OFF_VCPU_BPF_FPROG_FILTER = const (offset_of!(ShmControl, vcpu_bpf_fprog) + offset_of!(SockFprog, filter)),
    OFF_VCPU_BPF_FILTERS = const offset_of!(ShmControl, vcpu_bpf_filters),
    OFF_VCPU_BPF_F3_K = const (offset_of!(ShmControl, vcpu_bpf_filters) + 3 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_VCPU_BPF_F5_K = const (offset_of!(ShmControl, vcpu_bpf_filters) + 5 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_VCPU_BPF_F6_K = const (offset_of!(ShmControl, vcpu_bpf_filters) + 6 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),

    OFF_MM_BPF_FPROG = const offset_of!(ShmControl, mm_bpf_fprog),
    OFF_MM_BPF_FPROG_FILTER = const (offset_of!(ShmControl, mm_bpf_fprog) + offset_of!(SockFprog, filter)),
    OFF_MM_BPF_FILTERS = const offset_of!(ShmControl, mm_bpf_filters),
    OFF_MM_BPF_F3_K = const (offset_of!(ShmControl, mm_bpf_filters) + 3 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F5_K = const (offset_of!(ShmControl, mm_bpf_filters) + 5 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),
    OFF_MM_BPF_F6_K = const (offset_of!(ShmControl, mm_bpf_filters) + 6 * core::mem::size_of::<SockFilter>() + offset_of!(SockFilter, k)),

    REQ_WARDEN_PID = const offset_of!(SpawnRequest, warden_pid),
    REQ_CODE_FD = const offset_of!(SpawnRequest, code_fd),
    REQ_MM_REQ_FD = const offset_of!(SpawnRequest, mm_req_fd),
    REQ_SHM_FD = const offset_of!(SpawnRequest, shm_fd),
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
// Helpers: error decoding, raw atomic projection, timer, ESR, sealed code memfd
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

/// Reinterpret a raw `*const AtomicU64` field pointer as `&AtomicU64` without forming `&Parent`.
///
/// # Safety
/// `p` must point to a valid, properly aligned `AtomicU64` that remains mapped for `'a`.
#[inline]
unsafe fn raw_atomic_u64<'a>(p: *const AtomicU64) -> &'a AtomicU64 {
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
fn read_cntfrq() -> u64 {
    let freq: u64;
    // SAFETY: `cntfrq_el0` is readable from EL0 on Linux arm64.
    unsafe {
        asm!("mrs {f}, cntfrq_el0", f = out(reg) freq, options(nomem, nostack, preserves_flags));
    }
    freq
}

#[inline]
fn read_cntvct() -> u64 {
    let val: u64;
    // SAFETY: `cntvct_el0` is readable from EL0 on Linux arm64.
    unsafe {
        asm!("mrs {v}, cntvct_el0", v = out(reg) val, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
fn ns_to_timespec(ns: u64) -> (i64, i64) {
    if ns == 0 {
        return (0, 0);
    }
    let sec = (ns / 1_000_000_000).min(i64::MAX as u64) as i64;
    let nsec = (ns % 1_000_000_000) as i64;
    (sec, nsec)
}

#[inline]
fn spin_ns_to_ticks(spin_ns: u64) -> u64 {
    if spin_ns == 0 {
        return 0;
    }
    let freq = read_cntfrq();
    if freq == 0 {
        return 0;
    }
    let ticks = ((spin_ns as u128) * (freq as u128)) / 1_000_000_000u128;
    u64::try_from(ticks)
        .unwrap_or(1u64 << 62)
        .clamp(1, 1u64 << 62)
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

/// Decode arm64 `ESR_EL1` (`ESR_MAGIC` signal context) into precise [`Access`].
///
/// Matches Linux `arch/arm64/mm/fault.c::is_write_abort`: Data Abort (`EC = 0x24`)
/// reports [`Access::WRITE`] only when `WnR` (bit 6) is set and `CM` (bit 8, cache
/// maintenance) is clear. On ARMv8, EL0 cache-maintenance instructions (`DC CVAU`,
/// `DC CVAC`, `DC CIVAC`, `DC CVAP`) set both `WnR = 1` and `CM = 1` even though
/// they only require read permission, whereas `DC ZVA` sets `WnR = 1, CM = 0` and
/// remains [`Access::WRITE`].
#[inline]
fn decode_arm64_esr(esr: u64) -> Access {
    const ESR_ELX_WNR: u64 = 1 << 6;
    const ESR_ELX_CM: u64 = 1 << 8;
    let ec = (esr >> 26) & 0x3f;
    match ec {
        // Instruction Abort from a lower Exception level (EL0).
        0x20 => Access::EXEC,
        // Data Abort from a lower Exception level (EL0).
        0x24 => {
            if (esr & ESR_ELX_WNR) != 0 && (esr & ESR_ELX_CM) == 0 {
                Access::WRITE
            } else {
                Access::READ
            }
        }
        _ => Access::UNKNOWN,
    }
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
/// Populated strictly via `sys::write_all` (NEVER mapped `MAP_SHARED | PROT_WRITE`,
/// so `i_mmap_writable == 0` permanently even under concurrent `fork`/`clone` — PR #201)
/// and sealed with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` and
/// re-opened `O_RDONLY | O_CLOEXEC` via [`open_readonly_memfd`] BEFORE any stub maps
/// it `MAP_SHARED | PROT_READ | PROT_EXEC`, clearing `VM_MAYWRITE` on all Linux kernels
/// (including < 6.13 where `MAP_SHARED` on an `O_RDWR` `F_SEAL_WRITE` memfd returns `-EPERM`).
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

    let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
    let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
    let len = end.checked_sub(start).ok_or(PlatformError::Backend(0))?;
    // Require strict room for trailing 4-byte `udf #0` (`0x0000_0000`) within STUB_CODE_SIZE.
    assert!(
        len > 0 && len.is_multiple_of(4) && len + 4 <= STUB_CODE_SIZE as usize,
        "arm64 stub code blob ({len} bytes) must be 4B-aligned and fit with trailing udf #0 inside STUB_CODE_SIZE ({STUB_CODE_SIZE})"
    );

    // Fill unused tail with `0x0000_0000` (`udf #0` on AArch64 -> guaranteed SIGILL).
    let mut image = vec![0u8; STUB_CODE_SIZE as usize];
    // SAFETY: `start..end` is immutable `.text` embedded in this binary (`len + 4 <= STUB_CODE_SIZE`).
    unsafe {
        core::ptr::copy_nonoverlapping(start as *const u8, image.as_mut_ptr(), len);
    }

    let fd = create_memfd(
        b"rvisor-arm64-systrap-code\0",
        sys::MFD_CLOEXEC | MFD_ALLOW_SEALING,
        STUB_CODE_SIZE as usize,
    )?;
    sys::write_all(fd.as_raw_fd(), &image).map_err(errno_to_platform_error)?;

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
    // check on Linux kernels before 6.12/6.13 (issues #581, #597), while keeping both the seals
    // and `!VM_MAYWRITE` (`mprotect(..., PROT_WRITE) == EACCES`) intact.
    let ro_fd = open_readonly_memfd(fd.as_raw_fd())?;
    drop(fd);

    let _ = CODE_FD.set(ro_fd);
    Ok(CODE_FD.get().expect("arm64 stub code memfd initialized"))
}

fn stub_section_offsets() -> (u64, u64, u64, u64) {
    let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
    let entry = (&raw const __rvisor_arm64_stub_entry) as usize;
    let mm_start = (&raw const __rvisor_arm64_stub_mm_start) as usize;
    let vcpu_start = (&raw const __rvisor_arm64_stub_vcpu_start) as usize;
    let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
    assert!(entry >= start && mm_start > entry);
    assert!(vcpu_start > mm_start + 4);
    assert!(end > vcpu_start + 4);
    assert!(end - start + 4 <= STUB_CODE_SIZE as usize);
    (
        (entry - start) as u64,
        (mm_start - start) as u64,
        (vcpu_start - start) as u64,
        (end - start) as u64,
    )
}

/// Build the vCPU-thread classic BPF seccomp program for `[base + vcpu_start_off .. base + vcpu_end_off)`.
///
/// - Requires `arch == AUDIT_ARCH_AARCH64` (else `SECCOMP_RET_KILL_PROCESS`).
/// - Checks exact window `ip_hi == stub_hi && (stub_lo + vcpu_start_off + 4) <= ip_lo < (stub_lo + vcpu_end_off)`
///   (killing TBI0 tagged-PC bypasses such as `0x0100_0000_0040_0000`).
/// - Inside window: allows ONLY `VCPU_ALLOWED_SYSCALLS` plus exact-argument `clone`,
///   `prctl(PR_SET_PDEATHSIG, SIGKILL)` and `seccomp(SECCOMP_SET_MODE_FILTER, 0)`, else
///   `SECCOMP_RET_KILL_PROCESS`.
/// - Outside window (guest `svc #0`, bootstrap code, MM code):
///   - Normal guest `svc #0` (`args[0]_lo != -514 && args[0]_lo != -516`) ->
///     `SECCOMP_RET_TRAP | TRAP_DATA_NORMAL` (fast path).
///   - Sign-extended or zero-extended `-514` (`-ERESTARTNOHAND`) / `-516`
///     (`-ERESTART_RESTARTBLOCK`), i.e. `args[0]_hi in {0, 0xFFFF_FFFF}` ->
///     `SECCOMP_RET_TRAP | TRAP_DATA_{NEG,ZERO}_{514,516}` (decoded from `si_errno`),
///     keeping these common cases on the ~1.4 µs fast path AND beating outer container
///     `SECCOMP_RET_ERRNO` filters.
///   - Non-trivial upper 32 bits (`args[0]_hi != 0 && args[0]_hi != 0xFFFF_FFFF`,
///     such as `0x0000_7EFD_FFFF_FDFC`) -> `SECCOMP_RET_USER_NOTIF (0x7FC0_0000)`.
///
/// # Stacked seccomp filter precedence note
/// Linux `seccomp_run_filters()` selects the minimum action value across all stacked
/// filters (`SECCOMP_RET_TRAP (0x0003_0000) < SECCOMP_RET_ERRNO (0x0005_0000) <
/// SECCOMP_RET_USER_NOTIF (0x7FC0_0000)`). Keeping sign- and zero-extended `-514`/`-516`
/// on `SECCOMP_RET_TRAP | tag` guarantees they always win over outer container
/// `SECCOMP_RET_ERRNO` profiles (Docker default / Kubernetes `RuntimeDefault`); an
/// outer `SECCOMP_RET_ERRNO` filter can preempt the `USER_NOTIF` slow path ONLY on
/// container-blocked syscall numbers with both `args[0]_lo in {-514, -516}` and a
/// non-trivial `args[0]_hi`.
///
/// When `base == 0`, `f[3].k = 0` and `f[5].k` / `f[6].k` store relative offsets
/// patched in child bootstrap (`f[3].k = stub_hi`, `f[5].k += stub_lo`, `f[6].k += stub_lo`).
fn build_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    vcpu_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let n = VCPU_ALLOWED_SYSCALLS.len();
    let clone_nr_idx = 8 + n;
    let prctl_nr_idx = clone_nr_idx + 1;
    let seccomp_nr_idx = prctl_nr_idx + 1;
    let clone_chk_idx = seccomp_nr_idx + 1;
    let prctl_chk_idx = clone_chk_idx + 4;
    let seccomp_chk_idx = prctl_chk_idx + 8;
    let kill_idx = seccomp_chk_idx + 8;
    let guest_idx = kill_idx + 1;
    let trap_normal_idx = guest_idx + 3;
    let hi_514_idx = guest_idx + 4;
    let hi_516_idx = guest_idx + 7;
    let notif_idx = guest_idx + 10;
    let trap_neg_514_idx = guest_idx + 11;
    let trap_zero_514_idx = guest_idx + 12;
    let trap_neg_516_idx = guest_idx + 13;
    let trap_zero_516_idx = guest_idx + 14;
    let allow_idx = guest_idx + 15;
    let total = allow_idx + 1;
    assert!(total <= MAX_BPF_INSNS);

    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let ip_lo_start = lo.wrapping_add(vcpu_start_off + 4);
    let ip_lo_end = lo.wrapping_add(vcpu_end_off);

    let mut f = [SockFilter::default(); MAX_BPF_INSNS];
    // 0: A = seccomp_data.arch
    f[0] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARCH,
    };
    // 1: require AUDIT_ARCH_AARCH64 else KILL_PROCESS
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 2) as u8,
        k: AUDIT_ARCH_AARCH64,
    };
    // 2: A = seccomp_data.instruction_pointer (high 32 bits)
    f[2] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_HI,
    };
    // 3: if ip_hi != stub_hi -> guest path (patched by child bootstrap)
    f[3] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (guest_idx - 4) as u8,
        k: hi,
    };
    // 4: A = seccomp_data.instruction_pointer (low 32 bits)
    f[4] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_LO,
    };
    // 5: if ip_lo < stub_lo + vcpu_start_off + 4 -> guest path (patched by child bootstrap)
    f[5] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (guest_idx - 6) as u8,
        k: ip_lo_start,
    };
    // 6: if ip_lo >= stub_lo + vcpu_end_off -> guest path (patched by child bootstrap)
    f[6] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (guest_idx - 7) as u8,
        jf: 0,
        k: ip_lo_end,
    };
    // 7: Inside vCPU runtime window: A = seccomp_data.nr
    f[7] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_NR,
    };
    // 8..8+n: allowlisted vCPU runtime syscalls ONLY
    for (i, &nr) in VCPU_ALLOWED_SYSCALLS.iter().enumerate() {
        let idx = 8 + i;
        f[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (allow_idx - idx - 1) as u8,
            jf: 0,
            k: nr,
        };
    }
    // Spawner-only syscalls (revoked on every vCPU thread by the no-clone filter):
    f[clone_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (clone_chk_idx - clone_nr_idx - 1) as u8,
        jf: 0,
        k: sys::SYS_CLONE as u32,
    };
    f[prctl_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (prctl_chk_idx - prctl_nr_idx - 1) as u8,
        jf: 0,
        k: sys::SYS_PRCTL as u32,
    };
    f[seccomp_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (seccomp_chk_idx - seccomp_nr_idx - 1) as u8,
        jf: (kill_idx - seccomp_nr_idx - 1) as u8,
        k: sys::SYS_SECCOMP as u32,
    };
    // clone: args[0] == CLONE_VCPU_FLAGS exactly.
    let checks: [(usize, u32, u32); 10] = [
        (
            clone_chk_idx,
            SECCOMP_DATA_ARGS0_LO,
            CLONE_VCPU_FLAGS as u32,
        ),
        (clone_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        // prctl: args[0] == PR_SET_PDEATHSIG and args[1] == SIGKILL.
        (
            prctl_chk_idx,
            SECCOMP_DATA_ARGS0_LO,
            sys::PR_SET_PDEATHSIG as u32,
        ),
        (prctl_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        (prctl_chk_idx + 4, SECCOMP_DATA_ARGS1_LO, SIGKILL as u32),
        (prctl_chk_idx + 6, SECCOMP_DATA_ARGS1_HI, 0),
        // seccomp: args[0] == SECCOMP_SET_MODE_FILTER and args[1] (flags) == 0.
        (
            seccomp_chk_idx,
            SECCOMP_DATA_ARGS0_LO,
            SECCOMP_SET_MODE_FILTER as u32,
        ),
        (seccomp_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        (seccomp_chk_idx + 4, SECCOMP_DATA_ARGS1_LO, 0),
        (seccomp_chk_idx + 6, SECCOMP_DATA_ARGS1_HI, 0),
    ];
    for (idx, off, val) in checks {
        f[idx] = SockFilter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: off,
        };
        let last =
            idx == clone_chk_idx + 2 || idx == prctl_chk_idx + 6 || idx == seccomp_chk_idx + 6;
        f[idx + 1] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: if last { (allow_idx - idx - 2) as u8 } else { 0 },
            jf: (kill_idx - idx - 2) as u8,
            k: val,
        };
    }
    // kill_idx: forbidden arch or forbidden syscall inside vCPU window
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    // guest_idx: A = seccomp_data.args[0] low 32 bits
    f[guest_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_LO,
    };
    // guest_idx + 1: if args[0]_lo == -514 (0xFFFF_FDFE) -> inspect args[0]_hi
    f[guest_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (hi_514_idx - (guest_idx + 2)) as u8,
        jf: 0,
        k: (-514i32) as u32,
    };
    // guest_idx + 2: if args[0]_lo == -516 (0xFFFF_FDFC) -> inspect args[0]_hi, else TRAP(0)
    f[guest_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (hi_516_idx - (guest_idx + 3)) as u8,
        jf: 0,
        k: (-516i32) as u32,
    };
    // Hot path returns immediately here: normal guest `svc #0`.
    f[trap_normal_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_NORMAL,
    };
    // hi_514_idx: args[0]_lo == 0xFFFF_FDFE; load args[0]_hi
    f[hi_514_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_HI,
    };
    f[hi_514_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_neg_514_idx - (hi_514_idx + 2)) as u8,
        jf: 0,
        k: 0xFFFF_FFFF,
    };
    f[hi_514_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_zero_514_idx - (hi_514_idx + 3)) as u8,
        jf: (notif_idx - (hi_514_idx + 3)) as u8,
        k: 0,
    };
    // hi_516_idx: args[0]_lo == 0xFFFF_FDFC; load args[0]_hi
    f[hi_516_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_HI,
    };
    f[hi_516_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_neg_516_idx - (hi_516_idx + 2)) as u8,
        jf: 0,
        k: 0xFFFF_FFFF,
    };
    f[hi_516_idx + 2] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (trap_zero_516_idx - (hi_516_idx + 3)) as u8,
        jf: (notif_idx - (hi_516_idx + 3)) as u8,
        k: 0,
    };
    f[notif_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_USER_NOTIF,
    };
    f[trap_neg_514_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_NEG_514,
    };
    f[trap_zero_514_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_ZERO_514,
    };
    f[trap_neg_516_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_NEG_516,
    };
    f[trap_zero_516_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_TRAP | TRAP_DATA_ZERO_516,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, total as u16)
}

/// Build the dedicated MM-thread classic BPF seccomp program for
/// `[base + mm_start_off .. base + mm_end_off)`.
///
/// The MM thread never executes guest code: ANY wrong architecture, ANY syscall
/// outside `[base + mm_start_off + 4 .. base + mm_end_off)`, or ANY syscall
/// outside `MM_ALLOWED_SYSCALLS` (plus `pwrite64(STUB_REPLY_FD, ..)`) returns
/// `SECCOMP_RET_KILL_PROCESS`.
fn build_mm_bpf(
    base: u64,
    mm_start_off: u32,
    mm_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let m = MM_ALLOWED_SYSCALLS.len();
    let pwrite_nr_idx = 8 + m;
    let recvfrom_nr_idx = pwrite_nr_idx + 1;
    let pwrite_chk_idx = recvfrom_nr_idx + 1;
    let recvfrom_chk_idx = pwrite_chk_idx + 2;
    let kill_idx = recvfrom_chk_idx + 12;
    let allow_idx = kill_idx + 1;
    let total = allow_idx + 1;
    assert!(total <= MAX_BPF_INSNS);

    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let ip_lo_start = lo.wrapping_add(mm_start_off + 4);
    let ip_lo_end = lo.wrapping_add(mm_end_off);

    let mut f = [SockFilter::default(); MAX_BPF_INSNS];
    // 0: A = seccomp_data.arch
    f[0] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARCH,
    };
    // 1: require AUDIT_ARCH_AARCH64 else KILL_PROCESS
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 2) as u8,
        k: AUDIT_ARCH_AARCH64,
    };
    // 2: A = seccomp_data.instruction_pointer (high 32 bits)
    f[2] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_HI,
    };
    // 3: if ip_hi != stub_hi -> KILL_PROCESS (patched by child bootstrap)
    f[3] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (kill_idx - 4) as u8,
        k: hi,
    };
    // 4: A = seccomp_data.instruction_pointer (low 32 bits)
    f[4] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_IP_LO,
    };
    // 5: if ip_lo < stub_lo + mm_start_off + 4 -> KILL_PROCESS (patched by child bootstrap)
    f[5] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (kill_idx - 6) as u8,
        k: ip_lo_start,
    };
    // 6: if ip_lo >= stub_lo + mm_end_off -> KILL_PROCESS (patched by child bootstrap)
    f[6] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (kill_idx - 7) as u8,
        jf: 0,
        k: ip_lo_end,
    };
    // 7: A = seccomp_data.nr
    f[7] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_NR,
    };
    for (i, &nr) in MM_ALLOWED_SYSCALLS.iter().enumerate() {
        let idx = 8 + i;
        f[idx] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: (allow_idx - idx - 1) as u8,
            jf: 0,
            k: nr,
        };
    }
    // Argument-restricted syscalls: `pwrite64(STUB_REPLY_FD, ..)` and lifeline
    // `recvfrom(STUB_SOCK_FD, buf, len, MSG_PEEK|MSG_DONTWAIT, NULL, NULL)`.
    f[pwrite_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (pwrite_chk_idx - pwrite_nr_idx - 1) as u8,
        jf: 0,
        k: sys::SYS_PWRITE64 as u32,
    };
    f[recvfrom_nr_idx] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (recvfrom_chk_idx - recvfrom_nr_idx - 1) as u8,
        jf: (kill_idx - recvfrom_nr_idx - 1) as u8,
        k: sys::SYS_RECVFROM as u32,
    };
    // pwrite64 only on the reply memfd (an fd is an `int`: the kernel ignores the high half).
    f[pwrite_chk_idx] = SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_DATA_ARGS0_LO,
    };
    f[pwrite_chk_idx + 1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (allow_idx - (pwrite_chk_idx + 2)) as u8,
        jf: (kill_idx - (pwrite_chk_idx + 2)) as u8,
        k: STUB_REPLY_FD as u32,
    };
    // recvfrom only with exact 64-bit arg0 == STUB_SOCK_FD (3), arg3 == MSG_PEEK|MSG_DONTWAIT
    // (0x42), and arg4 == 0 (src_addr == NULL).
    let recvfrom_checks: [(usize, u32, u32); 6] = [
        (recvfrom_chk_idx, SECCOMP_DATA_ARGS0_LO, STUB_SOCK_FD as u32),
        (recvfrom_chk_idx + 2, SECCOMP_DATA_ARGS0_HI, 0),
        (
            recvfrom_chk_idx + 4,
            SECCOMP_DATA_ARGS3_LO,
            MSG_PEEK_DONTWAIT,
        ),
        (recvfrom_chk_idx + 6, SECCOMP_DATA_ARGS3_HI, 0),
        (recvfrom_chk_idx + 8, SECCOMP_DATA_ARGS4_LO, 0),
        (recvfrom_chk_idx + 10, SECCOMP_DATA_ARGS4_HI, 0),
    ];
    for (idx, off, val) in recvfrom_checks {
        f[idx] = SockFilter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: off,
        };
        let last = idx == recvfrom_chk_idx + 10;
        f[idx + 1] = SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: if last { (allow_idx - idx - 2) as u8 } else { 0 },
            jf: (kill_idx - idx - 2) as u8,
            k: val,
        };
    }
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, total as u16)
}

/// Build the no-clone filter every spawned vCPU thread stacks on itself: `clone`, `prctl`
/// and `seccomp` inside `[base + vcpu_start_off + 4 .. base + vcpu_end_off)` kill the
/// process; everything else returns `SECCOMP_RET_ALLOW` so the vCPU filter alone decides.
fn build_noclone_bpf(
    base: u64,
    vcpu_start_off: u32,
    vcpu_end_off: u32,
) -> ([SockFilter; NOCLONE_BPF_INSNS], u16) {
    let kill_idx = 9;
    let allow_idx = 10;
    let lo = base as u32;
    let mut f = [SockFilter::default(); NOCLONE_BPF_INSNS];
    let ld = |k| SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k,
    };
    f[0] = ld(SECCOMP_DATA_IP_HI);
    f[1] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (allow_idx - 2) as u8,
        k: (base >> 32) as u32,
    };
    f[2] = ld(SECCOMP_DATA_IP_LO);
    f[3] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: 0,
        jf: (allow_idx - 4) as u8,
        k: lo.wrapping_add(vcpu_start_off + 4),
    };
    f[4] = SockFilter {
        code: BPF_JMP_JGE_K,
        jt: (allow_idx - 5) as u8,
        jf: 0,
        k: lo.wrapping_add(vcpu_end_off),
    };
    f[5] = ld(SECCOMP_DATA_NR);
    f[6] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (kill_idx - 7) as u8,
        jf: 0,
        k: sys::SYS_CLONE as u32,
    };
    f[7] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: (kill_idx - 8) as u8,
        jf: 0,
        k: sys::SYS_PRCTL as u32,
    };
    f[8] = SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: 0,
        jf: (allow_idx - 9) as u8,
        k: sys::SYS_SECCOMP as u32,
    };
    f[kill_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    };
    f[allow_idx] = SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    };
    (f, (allow_idx + 1) as u16)
}

/// Pre-populate both the vCPU and MM seccomp BPF templates into `shm` before spawning a stub.
fn init_seccomp_bpf_templates(shm: *mut ShmControl) {
    let (_, mm_start, vcpu_start, code_end) = stub_section_offsets();
    let (vcpu_filters, vcpu_len) = build_vcpu_bpf(0, vcpu_start as u32, code_end as u32);
    let (mm_filters, mm_len) = build_mm_bpf(0, mm_start as u32, vcpu_start as u32);

    let vcpu_fprog = SockFprog {
        len: vcpu_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    let mm_fprog = SockFprog {
        len: mm_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };

    // SAFETY: `shm` is our writable `ShmControl` mapping, accessed before stub clone.
    unsafe {
        core::ptr::write_volatile(&raw mut (*shm).vcpu_bpf_filters, vcpu_filters);
        core::ptr::write_volatile(&raw mut (*shm).vcpu_bpf_fprog, vcpu_fprog);
        core::ptr::write_volatile(&raw mut (*shm).mm_bpf_filters, mm_filters);
        core::ptr::write_volatile(&raw mut (*shm).mm_bpf_fprog, mm_fprog);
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
        read_cntvct() & STUB_BASE_SLOT_MASK
    }
}

fn fallback_max_close_fd() -> u32 {
    let mut rl = RLimit {
        rlim_cur: FALLBACK_MAX_FD_CAP,
        rlim_max: FALLBACK_MAX_FD_CAP,
    };
    // SAFETY: `prlimit64(0, RLIMIT_NOFILE, NULL, &mut rl)` queries current soft fd limit.
    let rc = unsafe {
        sys::syscall4(
            sys::SYS_PRLIMIT64,
            0,
            RLIMIT_NOFILE,
            0,
            (&raw mut rl) as usize,
        )
    };
    if rc == 0 {
        rl.rlim_cur
            .clamp((STUB_REPLY_FD + 3) as u64, FALLBACK_MAX_FD_CAP) as u32
    } else {
        FALLBACK_MAX_FD_CAP as u32
    }
}

// ---------------------------------------------------------------------------
// Futex, pidfd, socketpair, SCM_RIGHTS, & epoll/eventfd helpers (warden side)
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
    sys::decode_ret(unsafe { sys::syscall2(sys::SYS_PIDFD_OPEN, pid as isize as usize, 0) })
        .ok()
        .map(|fd| OwnedFd::new(fd as i32))
}

#[inline]
fn pidfd_send_signal(pidfd: i32, sig: i32) -> Result<(), i32> {
    // SAFETY: `pidfd_send_signal(pidfd, sig, NULL, 0)` validates the kernel process handle
    // so signals can never be delivered to a recycled PID.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_PIDFD_SEND_SIGNAL,
            pidfd as isize as usize,
            sig as isize as usize,
            0,
            0,
        )
    })
    .map(|_| ())
}

/// Non-blocking: has the process behind `pidfd` exited (`POLLIN`)?
fn pidfd_exited(pidfd: &OwnedFd) -> bool {
    poll_in(pidfd.as_raw_fd(), 0)
}

/// Wait up to `timeout_ns` for `fd` to become readable, retrying on `EINTR`.
fn poll_in(fd: i32, timeout_ns: u64) -> bool {
    const SYS_PPOLL: usize = 73;
    const POLLIN: i16 = 1;
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    let deadline = (timeout_ns > 0).then(|| monotonic_nanos().saturating_add(timeout_ns));
    loop {
        let rem = deadline.map_or(0, |d| d.saturating_sub(monotonic_nanos()));
        let mut pfd = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        let ts = Timespec {
            tv_sec: (rem / 1_000_000_000) as _,
            tv_nsec: (rem % 1_000_000_000) as _,
        };
        // SAFETY: `pfd` and `ts` are valid for the duration of the call.
        match sys::decode_ret(unsafe {
            sys::syscall4(
                SYS_PPOLL,
                (&raw mut pfd) as usize,
                1,
                (&raw const ts) as usize,
                0,
            )
        }) {
            Ok(n) => return n > 0 && (pfd.revents & POLLIN) != 0,
            Err(e) if e == Errno::EINTR.raw() => {
                if deadline.is_none_or(|d| monotonic_nanos() >= d) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
}

/// Wait until every process in `pidfds` has exited, or until `deadline`.
fn wait_all_exited<'a>(pidfds: impl Iterator<Item = &'a OwnedFd>, deadline: u64) {
    for pidfd in pidfds {
        let rem = deadline.saturating_sub(monotonic_nanos());
        if !pidfd_exited(pidfd) && (rem == 0 || !poll_in(pidfd.as_raw_fd(), rem)) {
            return;
        }
    }
}

fn create_socketpair() -> Result<(OwnedFd, OwnedFd), PlatformError> {
    let mut sv = [-1 as c_int; 2];
    // SAFETY: `sv` is a valid writable 2-element `c_int` array.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_SOCKETPAIR,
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
                sys::SYS_SENDMSG,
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

/// Non-blocking receive of the bootstrap `notif_fd` sent by Thread 0 over `STUB_SOCK_FD`.
/// Called only AFTER `mm_ack_seq == 0` guarantees Thread 0 already completed `sendmsg`.
fn recv_fd_over_socket_nonblock(sock_fd: i32) -> Result<OwnedFd, PlatformError> {
    let mut byte = [0u8; 1];
    let mut iov = IoVec {
        iov_base: byte.as_mut_ptr().cast::<c_void>(),
        iov_len: 1,
    };
    let mut cmsg = CmsgFdBuf {
        cmsg_len: 0,
        cmsg_level: 0,
        cmsg_type: 0,
        fd: -1,
        _pad: 0,
    };
    let mut msg = MsgHdr {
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
        // SAFETY: `sock_fd` is a live `AF_UNIX` `SOCK_SEQPACKET` fd and `msg` points to valid stack buffers.
        match sys::decode_ret(unsafe {
            sys::syscall3(
                sys::SYS_RECVMSG,
                sock_fd as isize as usize,
                (&raw mut msg) as usize,
                MSG_CMSG_CLOEXEC | MSG_DONTWAIT,
            )
        }) {
            Ok(1) => {
                if msg.msg_controllen < 20
                    || cmsg.cmsg_len < 20
                    || cmsg.cmsg_level != SOL_SOCKET
                    || cmsg.cmsg_type != SCM_RIGHTS
                    || cmsg.fd < 0
                {
                    if cmsg.fd >= 0 {
                        let _ = sys::close(cmsg.fd);
                    }
                    return Err(PlatformError::Backend(Errno::EIO.raw()));
                }
                return Ok(OwnedFd::new(cmsg.fd));
            }
            Ok(_) => return Err(PlatformError::Backend(Errno::EIO.raw())),
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
}

fn epoll_create1_cloexec() -> Result<OwnedFd, PlatformError> {
    // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` takes only flags.
    sys::decode_ret(unsafe { sys::syscall1(sys::SYS_EPOLL_CREATE1, EPOLL_CLOEXEC) })
        .map(|fd| OwnedFd::new(fd as i32))
        .map_err(errno_to_platform_error)
}

fn eventfd2_cloexec_nonblock() -> Result<OwnedFd, PlatformError> {
    // SAFETY: `eventfd2(0, EFD_CLOEXEC | EFD_NONBLOCK)` takes only integer args.
    sys::decode_ret(unsafe { sys::syscall2(sys::SYS_EVENTFD2, 0, EFD_CLOEXEC | EFD_NONBLOCK) })
        .map(|fd| OwnedFd::new(fd as i32))
        .map_err(errno_to_platform_error)
}

fn epoll_ctl_add(epfd: i32, fd: i32, events: u32, data: u64) -> Result<(), PlatformError> {
    let mut ev = EpollEvent {
        events,
        _pad: 0,
        data,
    };
    // SAFETY: `ev` is a valid `struct epoll_event` for `EPOLL_CTL_ADD`.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_EPOLL_CTL,
            epfd as isize as usize,
            EPOLL_CTL_ADD,
            fd as isize as usize,
            (&raw mut ev) as usize,
        )
    })
    .map(|_| ())
    .map_err(errno_to_platform_error)
}

fn epoll_ctl_del(epfd: i32, fd: i32) {
    // SAFETY: `EPOLL_CTL_DEL` ignores the event pointer on Linux >= 2.6.9.
    let _ = unsafe {
        sys::syscall4(
            sys::SYS_EPOLL_CTL,
            epfd as isize as usize,
            EPOLL_CTL_DEL,
            fd as isize as usize,
            0,
        )
    };
}

// ---------------------------------------------------------------------------
// Dedicated process-lifetime raw-cloned spawner thread (`rseq == NULL`, guard page)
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
    // Allocate `PROT_NONE` guard page + RW spawner stack.
    // SAFETY: Private anonymous mapping owned for the lifetime of the warden process.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_MAP_SIZE,
            PROT_NONE as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }
    .map_err(errno_to_platform_error)?;
    // SAFETY: `[stack_base + SPAWNER_GUARD_SIZE, stack_base + SPAWNER_MAP_SIZE)` lies
    // inside the fresh private mapping allocated immediately above.
    if let Err(err) = unsafe {
        sys::mprotect(
            stack_base + SPAWNER_GUARD_SIZE,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
        )
    } {
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_MAP_SIZE) };
        return Err(errno_to_platform_error(err));
    }
    let stack_top = (stack_base + SPAWNER_MAP_SIZE) & !0xf;

    let spawner: &'static StubSpawner = Box::leak(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: UnsafeCell::new(SpawnRequest {
            state: AtomicU32::new(0),
            warden_pid: 0,
            code_fd: -1,
            mm_req_fd: -1,
            shm_fd: -1,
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
    let entry_ptr = __rvisor_arm64_systrap_spawner_loop as *const () as usize;
    let tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `x3 (tls) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq == NULL`, `robust_list == NULL`, `tpidr_el0 == 0`, and all signals masked.
    // - In the child thread (`x0 == 0`), `sp` is `stack_top` and execution moves `x19 = req_ptr`
    //   and branches straight to pure-asm `__rvisor_arm64_systrap_spawner_loop`.
    // - In the parent (`x0 != 0`), control skips directly to `2:` without touching `x19`.
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            "mov x29, #0",
            "mov x30, #0",
            "mov x19, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") CLONE_THREAD_FLAGS as isize => tid,
            in("x1") stack_top,
            in("x2") 0usize,
            in("x3") 0usize, // tls = 0 -> rseq == NULL
            in("x4") 0usize,
            in("x9") entry_ptr,
            in("x10") req_ptr,
            options(nostack),
        );
    }

    if masked {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);
    }

    if let Err(err) = sys::decode_ret(tid) {
        // SAFETY: `stack_base` was mapped above and no spawner thread started.
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_MAP_SIZE) };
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
        shm_fd: i32,
        parent_sock_fd: i32,
        child_sock_fd: i32,
        reply_fd: i32,
        skip_pdeathsig: bool,
    ) -> Result<i32, PlatformError> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req_ptr = self.req.get();
        let (entry_off, _, _, _) = stub_section_offsets();

        // SAFETY: Caller holds `self.lock` and spawner thread is parked waiting for `state == 1`.
        // Raw pointer projection never forms `&SpawnRequest`.
        let state_word = unsafe {
            core::ptr::write_volatile(&raw mut (*req_ptr).warden_pid, sys::getpid());
            core::ptr::write_volatile(&raw mut (*req_ptr).code_fd, code_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).mm_req_fd, mm_req_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).shm_fd, shm_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).parent_sock_fd, parent_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).child_sock_fd, child_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).reply_fd, reply_fd);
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

        // SAFETY: Spawner published `state = 0` with Release barrier after writing `result`.
        let raw_pid = unsafe { core::ptr::read_volatile(&raw const (*req_ptr).result) };
        sys::decode_ret(raw_pid)
            .map(|pid| pid as i32)
            .map_err(errno_to_platform_error)
    }
}

// ---------------------------------------------------------------------------
// Single background `NotifWatcher` thread per `SeccompTrapPlatform`
// ---------------------------------------------------------------------------
//
// Handles the rare arm64 `-514`/`-516` (`args[0]_lo == 0xFFFF_FDFE || 0xFFFF_FDFC`)
// `SECCOMP_RET_USER_NOTIF` slow path so arbitrary 64-bit `x0` values (such as
// `0x0000_7EFD_FFFF_FDFC` or `0x1234_5678_FFFF_FDFC`) are recovered losslessly
// before Linux arm64 `do_signal()` can clobber them to `-EINTR`.

type NotifEntryMap = HashMap<u64, (Arc<OwnedFd>, Weak<StubProcess>)>;

struct NotifWatcherShared {
    epfd: OwnedFd,
    shutdown_efd: OwnedFd,
    shutdown: AtomicBool,
    /// Monotonic, non-reusable `epoll_event.data` token allocator (`1..u64::MAX`).
    /// Keying `entries` by `u64` token rather than raw OS fd prevents fd-reuse ABA
    /// races when `destroy_address_space()` + `new_address_space()` reuse an OS fd
    /// while a stale epoll event for the old space is still queued in `events[..n]`.
    next_token: AtomicU64,
    /// Map from unique registration `token` -> `(Arc<OwnedFd>, Weak<StubProcess>)`.
    /// Holding `Arc<OwnedFd>` during `ioctl` prevents fd closure/reuse races;
    /// `epoll_ctl(EPOLL_CTL_DEL)` always runs before the last `Arc<OwnedFd>` drops.
    entries: Mutex<NotifEntryMap>,
}

impl NotifWatcherShared {
    fn register(
        &self,
        fd_arc: Arc<OwnedFd>,
        stub: Weak<StubProcess>,
    ) -> Result<u64, PlatformError> {
        let raw_fd = fd_arc.as_raw_fd();
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        assert!(token != NOTIF_TOKEN_NONE && token != NOTIF_SHUTDOWN_TOKEN);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.insert(token, (Arc::clone(&fd_arc), stub));
        if let Err(err) = epoll_ctl_add(self.epfd.as_raw_fd(), raw_fd, EPOLLIN, token) {
            entries.remove(&token);
            return Err(err);
        }
        Ok(token)
    }

    fn unregister(&self, token: u64) {
        if token == NOTIF_TOKEN_NONE || token == NOTIF_SHUTDOWN_TOKEN {
            return;
        }
        let removed = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let item = entries.remove(&token);
            if let Some((ref fd_arc, _)) = item {
                // Always remove from epoll BEFORE `fd_arc` can drop and close the OS fd!
                epoll_ctl_del(self.epfd.as_raw_fd(), fd_arc.as_raw_fd());
            }
            item
        };
        drop(removed);
    }
}

struct NotifWatcher {
    shared: Arc<NotifWatcherShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl NotifWatcher {
    fn start() -> Result<Self, PlatformError> {
        let epfd = epoll_create1_cloexec()?;
        let shutdown_efd = eventfd2_cloexec_nonblock()?;
        epoll_ctl_add(
            epfd.as_raw_fd(),
            shutdown_efd.as_raw_fd(),
            EPOLLIN,
            NOTIF_SHUTDOWN_TOKEN,
        )?;

        let shared = Arc::new(NotifWatcherShared {
            epfd,
            shutdown_efd,
            shutdown: AtomicBool::new(false),
            next_token: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rvisor-arm64-notif".to_owned())
            .spawn(move || notif_watcher_loop(&thread_shared))
            .map_err(|_| PlatformError::OutOfMemory)?;

        Ok(Self {
            shared,
            thread: Mutex::new(Some(handle)),
        })
    }

    fn shared(&self) -> Arc<NotifWatcherShared> {
        Arc::clone(&self.shared)
    }

    fn shutdown_and_join(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        let val: u64 = 1;
        let _ = sys::write_all(self.shared.shutdown_efd.as_raw_fd(), &val.to_ne_bytes());
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        // Clean up any leftover registered fds after thread exit.
        let leftover: Vec<(Arc<OwnedFd>, Weak<StubProcess>)> = {
            let mut entries = self
                .shared
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .drain()
                .map(|(_, (fd_arc, w))| {
                    epoll_ctl_del(self.shared.epfd.as_raw_fd(), fd_arc.as_raw_fd());
                    (fd_arc, w)
                })
                .collect()
        };
        drop(leftover);
    }
}

impl Drop for NotifWatcher {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

fn notif_watcher_loop(shared: &NotifWatcherShared) {
    let mut events = [EpollEvent::default(); 32];
    let epfd = shared.epfd.as_raw_fd();

    while !shared.shutdown.load(Ordering::Acquire) {
        // SAFETY: `events` is a valid writable array of 32 `EpollEvent` structs.
        let n = match sys::decode_ret(unsafe {
            sys::syscall6(
                sys::SYS_EPOLL_PWAIT,
                epfd as isize as usize,
                events.as_mut_ptr() as usize,
                events.len(),
                (-1isize) as usize,
                0,
                0,
            )
        }) {
            Ok(n) => n,
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(_) => break,
        };

        for ev in &events[..n] {
            let token = ev.data;
            if token == NOTIF_SHUTDOWN_TOKEN {
                return;
            }
            if (ev.events & (EPOLLHUP | EPOLLERR)) != 0 {
                // Safe against fd-reuse ABA: if `token` was already unregistered,
                // `unregister(token)` is a no-op and never touches a newer space's token.
                shared.unregister(token);
                continue;
            }
            if (ev.events & EPOLLIN) == 0 {
                continue;
            }

            let entry_opt = {
                let entries = shared
                    .entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries
                    .get(&token)
                    .map(|(fd_arc, weak)| (Arc::clone(fd_arc), weak.clone()))
            };
            let Some((fd_arc, weak_stub)) = entry_opt else {
                // Stale event from an already-unregistered space; ignore cleanly.
                continue;
            };
            let Some(stub) = weak_stub.upgrade() else {
                shared.unregister(token);
                continue;
            };

            // Linux requires `SeccompNotif` to be zero-initialized before `SECCOMP_IOCTL_NOTIF_RECV`.
            let mut req = SeccompNotif::default();
            // SAFETY: `fd_arc` keeps `notif_fd` open for the entire `ioctl`, and `req` is valid/zeroed.
            let recv_res = unsafe {
                sys::ioctl(
                    fd_arc.as_raw_fd(),
                    SECCOMP_IOCTL_NOTIF_RECV,
                    (&raw mut req) as usize,
                )
            };
            if recv_res.is_ok() {
                handle_user_notif(&stub, fd_arc.as_raw_fd(), &req);
            }
        }
    }
}

/// Synchronized `USER_NOTIF` handler (serialized with `run()` exit by `slot.notif_mu`).
///
/// `req.pid` names the notifying vCPU thread. Holding that slot's `notif_mu` across
/// `NOTIF_ID_VALID`, `notif_x0`/`notif_pc`/`notif_gen` publication, and the
/// thread-directed `KICK_SIG` ensures `NotifWatcher` can NEVER send a stray
/// `KICK_SIG (64)` after `Platform::run` has exited and drained kicks, and can NEVER
/// overwrite `notif_x0`/`notif_pc` belonging to a later `run_gen`.
fn handle_user_notif(stub: &StubProcess, notif_fd: i32, req: &SeccompNotif) {
    let Some(slot) = stub.slot_by_tid(req.pid as i32) else {
        return;
    };
    let _guard = slot
        .notif_mu
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let g = stub.slot_run_gen(slot.index).load(Ordering::Acquire);
    // Only act while a `run()` is actively in guest code (`run_gen` is odd).
    if (g & 1) == 0 {
        return;
    }
    // Idempotent guard: at most one notification per `run_gen`.
    if stub.slot_notif_gen(slot.index).load(Ordering::Acquire) == g {
        return;
    }

    // Confirm the vCPU thread is STILL blocked inside `seccomp_do_user_notification`
    // (if an async `kick()` or `SIGKILL` already interrupted it, `ID_VALID` fails `ENOENT`).
    let mut id = req.id;
    // SAFETY: `notif_fd` is kept live by `fd_arc` and `id` is a valid `u64`.
    if unsafe {
        sys::ioctl(
            notif_fd,
            SECCOMP_IOCTL_NOTIF_ID_VALID,
            (&raw mut id) as usize,
        )
    }
    .is_err()
    {
        return;
    }

    let ro = stub.slot_ro(slot.index);
    // SAFETY: `ro` is mapped RW in warden (RO in stub) and serialized by `notif_mu`
    // while `run_gen == g` (odd); warden reads `notif_x0`/`notif_pc` only after acquiring
    // `notif_mu` on exit.
    unsafe {
        core::ptr::write_volatile(&raw mut (*ro).notif_x0, req.data.args[0]);
        core::ptr::write_volatile(&raw mut (*ro).notif_pc, req.data.instruction_pointer);
    }
    stub.slot_notif_gen(slot.index).store(g, Ordering::Release);
    let _ = slot.signal(KICK_SIG);
}

// ---------------------------------------------------------------------------
// Per-space stub process (sealed code, reap_lock + pidfd, raw shm/mm_req,
// RO MmReqPage, dedicated MM thread, register-only spawner thread, and one
// vCPU thread per bound slot under split vCPU/MM seccomp filters)
// ---------------------------------------------------------------------------

struct StubMmapArgs {
    addr: u64,
    len: u64,
    prot: u64,
    flags: u64,
    fd: i32,
    offset: u64,
}

struct StubExitMeta {
    exit_kind: u32,
    signo: i32,
    code: i32,
    arch: u32,
    addr: u64,
    esr: u64,
    errno: i32,
}

const REGS_U64_LEN: usize = core::mem::size_of::<Regs>() / core::mem::size_of::<u64>();
const _: () = assert!(core::mem::size_of::<Regs>() == 288);
const _: () = assert!(core::mem::align_of::<Regs>() == 8);
const _: () = assert!(core::mem::size_of::<Regs>().is_multiple_of(core::mem::size_of::<u64>()));

/// One vCPU thread (its own thread group sharing the stub's mm) inside a stub, bound to
/// at most one vCPU at a time.
struct Slot {
    index: u32,
    tid: i32,
    /// Process handle of the vCPU thread: kicks never reach a recycled tid, and `POLLIN`
    /// reports its death.
    pidfd: OwnedFd,
    /// `monotonic_nanos()` of the first `kick()` of the current `run()`, 0 if none.
    kicked_at: AtomicU64,
    /// Held across `run()` and every vCPU-thread RPC on this slot.
    run: Mutex<SlotRun>,
    /// Serializes `run_gen` transitions against `NotifWatcher` so late notifications
    /// can never send a stray `KICK_SIG (64)` after `run()` exits.
    notif_mu: Mutex<()>,
    /// Warden waits on this slot's thread; touched only under `run` (or before the slot
    /// is shared).
    backoff: SpinBackoff,
}

/// Adaptive-spin state of one warden waiter, in warden memory (`SeccompTrapConfig::adaptive`).
///
/// After `n` consecutive timed-out spins the next `2^min(n, SPIN_MAX_LEVEL) - 1` waits
/// sleep without spinning. The warden also decides the stub side's spin for the wait
/// that mirrors this one (stub-RO `spin_hint` / `mm_spin_hint`): the stub spins only while
/// the warden does and the warden's last turnaround (wait end to next request) fit in the
/// spin window.
#[derive(Default)]
struct SpinBackoff {
    skip: AtomicU32,
    level: AtomicU32,
    done_ticks: AtomicU64,
}

impl SpinBackoff {
    /// Record the end of a wait (the start of the warden's turnaround).
    fn done(&self) {
        self.done_ticks.store(read_cntvct(), Ordering::Relaxed);
    }

    /// Whether the stub should spin for the request that follows this one.
    fn peer_spins(&self, spin_ticks: u64) -> bool {
        self.skip.load(Ordering::Relaxed) == 0
            && read_cntvct().wrapping_sub(self.done_ticks.load(Ordering::Relaxed)) < spin_ticks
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

impl Slot {
    fn signal(&self, sig: i32) -> Result<(), i32> {
        pidfd_send_signal(self.pidfd.as_raw_fd(), sig)
    }

    fn exited(&self) -> bool {
        pidfd_exited(&self.pidfd)
    }
}

struct SlotRun {
    /// Which vCPU's live FP state currently resides on this slot's signal frame.
    fp_owner: Option<VcpuId>,
    /// Last even `run_gen` published in this slot's `SlotRo` (0, 2, 4, ...).
    run_gen: u64,
}

#[derive(Default)]
struct SlotTable {
    slots: Vec<Arc<Slot>>,
    by_vcpu: HashMap<VcpuId, u32>,
    free: Vec<u32>,
}

/// RW `MAP_SHARED` warden-side mapping of a memfd, unmapped on drop.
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

/// First stub fd number of the backing-fd cache (fds `FD_CACHE_BASE..+FD_CACHE_SLOTS`).
const FD_CACHE_BASE: u64 = 16;
const FD_CACHE_SLOTS: usize = 64;

/// A backing fd already installed in the stub. `fd` tracks the registry's fd guard, so an
/// entry matches only while that exact backing is still registered.
struct CachedFd {
    region: RegionId,
    fd: Weak<OwnedFd>,
}

struct MmInner {
    /// Monotonic sequence number of the last MM RPC submitted to Thread 0.
    mm_seq: u32,
    /// Monotonic sequence number of the last spawn submitted to the spawner thread.
    spawn_seq: u32,
    /// Slot 0's spawn (sequence [`SLOT0_SPAWN_SEQ`]) was kicked by `StubProcess::kick_slot0`
    /// (during inline `StubProcess::spawn` or when `new_address_space` takes a pooled stub)
    /// and its thread is not adopted yet; the first `bind_slot`, export, or teardown adopts
    /// it. While set, no slot exists and no guest code has run in this stub. On orderly
    /// teardown, warden adopts (or waits bounded for) slot 0 and lets the stub auto-reap it
    /// before killing the stub; if the stub dies unexpectedly first, slot 0 dies with it via
    /// `PR_SET_PDEATHSIG(SIGKILL)` or its immediate `getppid() == stub_pid` check.
    slot0_pending: bool,
    fd_cache: Vec<Option<CachedFd>>,
    next_victim: usize,
}

/// Spawn sequence number of slot 0, the first spawn of every stub.
const SLOT0_SPAWN_SEQ: u32 = 1;

/// Live handover state machine for [`StubProcess::handover_state`].
const HANDOVER_IDLE: u8 = 0;
const HANDOVER_EXPORTING: u8 = 1;
const HANDOVER_FENCED: u8 = 2;
const HANDOVER_ABORTING: u8 = 3;
const HANDOVER_COMMITTED: u8 = 4;
const HANDOVER_STAGED: u8 = 5;
const HANDOVER_DESTROYING: u8 = 6;

/// Lock order:
/// `vcpu.binding` -> `stub.mm_lock` -> `stub.slots`, and
/// `slot.run` -> `vcpu.kick_mu` -> `slot.notif_mu`; `vcpu.inner` and `stub.reap_lock` are leaves.
/// `mm_lock` is never held across `run()`, so `map`/`protect`/`unmap` proceed while vCPUs
/// execute; Linux `mmap`/`mprotect`/`munmap` in the stub return only after the TLB
/// shootdown that hides the previous mapping from every vCPU thread.
struct StubProcess {
    pid: i32,
    /// Chosen base address of this stub inside `ARM64_LAYOUT.stub_reserved`.
    stub_base: u64,
    /// `true` if this warden spawned the stub (and therefore owns `wait4` reaping);
    /// `false` if this stub was adopted via live handover (reaping is owned by subreaper/init,
    /// liveness is checked strictly via `pidfd` `POLLIN`).
    is_child: bool,
    /// Atomic live-handover state machine (`HANDOVER_*`), transitioned via `compare_exchange`:
    /// - `Idle`: normal execution and teardown ownership.
    /// - `Exporting` / `Fenced` / `Aborting`: fenced against `map`/`protect`/`unmap`/`run`/
    ///   `bind_slot`/`get_fp_state`/`pull_fp_from_other_space_slow`/`destroy_address_space` (`EBUSY`).
    /// - `Committed` / `Staged`: ownership transferred (Blue) or not yet activated (Green);
    ///   teardown/drop only unmaps and closes fds without killing or reaping the stub.
    handover_state: AtomicU8,
    /// Lifeline probe interval in nanoseconds (`0` = `PR_SET_PDEATHSIG` mode, non-handoverable).
    lifeline_ns: u64,
    /// Kernel process handle (Linux 5.3+) preventing PID-reuse signal delivery even
    /// at the kernel level; always combined with `reap_lock`.
    pidfd: Option<OwnedFd>,
    /// Gates every signal and `wait4` on `pid` so `poll_stub_exited()` and
    /// `terminate_and_reap()` can never race on or signal a reaped PID. vCPU threads are
    /// signalled through their own `Slot::pidfd`.
    reap_lock: Mutex<bool>,
    /// `true` from `kick_slot0` until slot 0 is pushed into `slots`: `terminate_and_reap()`
    /// reads it to find a pending slot 0 without `mm_lock`, which its caller may hold.
    slot0_unadopted: AtomicBool,
    notif_watcher: Arc<NotifWatcherShared>,
    /// Monotonic token registered with `NotifWatcherShared` (`NOTIF_TOKEN_NONE = 0` when unregistered).
    notif_token: AtomicU64,
    /// Owned handle to the `SECCOMP_FILTER_FLAG_NEW_LISTENER` fd so live handover export
    /// can duplicate it and rollback can re-register it after `unregister_notif()`.
    notif_fd: Option<Arc<OwnedFd>>,
    spin_ticks: u64,
    spin_adaptive: bool,
    /// MM RPC waits; touched only under `mm_lock` (or before the stub is shared).
    mm_backoff: SpinBackoff,
    parent_sock: OwnedFd,
    _ro_fd: OwnedFd,
    ro_ptr: *mut u8,
    _shm_fd: OwnedFd,
    shm_ptr: *mut u8,
    /// Warden's mapping of the MM reply memfd; the stub holds it as `STUB_REPLY_FD` and
    /// never maps it.
    mm_reply: SharedMapping,
    _reply_fd: OwnedFd,
    mm_lock: Mutex<MmInner>,
    slots: Mutex<SlotTable>,
}

// SAFETY: `ro_ptr` and `shm_ptr` stay mapped for the lifetime of `StubProcess`;
// all non-atomic IPC accesses are serialized by `mm_lock`/`slot.run`/`slot.notif_mu`
// and performed via raw volatile pointers without forming references to IPC structs.
unsafe impl Send for StubProcess {}
unsafe impl Sync for StubProcess {}

impl StubProcess {
    fn spawn(
        config: SeccompTrapConfig,
        notif_watcher: Arc<NotifWatcherShared>,
        kick_slot0: bool,
    ) -> Result<Self, PlatformError> {
        let code_fd = stub_code_memfd()?;
        let spawner = global_spawner()?;
        let reply_fd = create_memfd(
            b"rvisor-arm64-systrap-reply\0",
            sys::MFD_CLOEXEC,
            MM_REPLY_SIZE,
        )?;
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        let ro_fd = create_memfd(b"rvisor-arm64-systrap-mmreq\0", sys::MFD_CLOEXEC, RO_SIZE)?;
        let shm_fd = create_memfd(b"rvisor-arm64-systrap-shm\0", sys::MFD_CLOEXEC, SHM_SIZE)?;

        // SAFETY: Map `ro_fd` RW in warden (stub maps it `PROT_READ` via `O_RDONLY` fd).
        let ro_raw = unsafe {
            sys::mmap(
                0,
                RO_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                ro_fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;

        // SAFETY: Map `shm_fd` RW in warden.
        let shm_raw = match unsafe {
            sys::mmap(
                0,
                SHM_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                shm_fd.as_raw_fd(),
                0,
            )
        } {
            Ok(ptr) => ptr,
            Err(e) => {
                // SAFETY: Clean up `ro_raw` on partial failure.
                unsafe {
                    let _ = sys::munmap(ro_raw, RO_SIZE);
                }
                return Err(errno_to_platform_error(e));
            }
        };
        let unmap_both = || {
            // SAFETY: Both mappings were created above and are not yet owned by a `StubProcess`.
            unsafe {
                let _ = sys::munmap(shm_raw, SHM_SIZE);
                let _ = sys::munmap(ro_raw, RO_SIZE);
            }
        };

        let (parent_sock, child_sock) = match create_socketpair() {
            Ok(pair) => pair,
            Err(e) => {
                unmap_both();
                return Err(e);
            }
        };

        // Open a read-only file description for `ro_fd` so the stub's mapping has
        // `VM_MAYWRITE` cleared at the kernel level (fails closed if unavailable).
        let ro_ro = match open_readonly_memfd(ro_fd.as_raw_fd()) {
            Ok(fd) => fd,
            Err(e) => {
                unmap_both();
                return Err(e);
            }
        };

        let spin_ticks = spin_ns_to_ticks(config.spin_ns);
        let (lifeline_tv_sec, lifeline_tv_nsec) = ns_to_timespec(config.handover_lifeline_ns);
        let mm_req_ptr = ro_raw as *mut MmReqPage;
        let shm_ptr = shm_raw as *mut ShmControl;

        // Initialize the RO MM request page, global RW control page, and both seccomp
        // BPF templates. Fresh memfd pages are zero, so only non-zero fields are written.
        // SAFETY: Both pages are uniquely accessed by warden before `clone`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).spin_ticks, spin_ticks);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_sec, lifeline_tv_sec);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_nsec, lifeline_tv_nsec);
            raw_atomic(&raw const (*mm_req_ptr).mm_spin_hint)
                .store(u32::from(!config.adaptive), Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).hdr.state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).boot_notif_fd)
                .store(BOOT_NOTIF_FD_PENDING, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).mm_ack_seq).store(MM_ACK_BOOTING, Ordering::Relaxed);
        }
        init_seccomp_bpf_templates(shm_ptr);

        let pid = match spawner.spawn_stub(
            code_fd.as_raw_fd(),
            ro_ro.as_raw_fd(),
            shm_fd.as_raw_fd(),
            parent_sock.as_raw_fd(),
            child_sock.as_raw_fd(),
            reply_fd.as_raw_fd(),
            config.handover_lifeline_ns > 0,
        ) {
            Ok(pid) => pid,
            Err(e) => {
                unmap_both();
                return Err(e);
            }
        };
        // SAFETY: `mm_req_ptr` is our RW mapping of the stub-RO page; vCPU threads read
        // `stub_pid` only after the first spawn request.
        unsafe { core::ptr::write_volatile(&raw mut (*mm_req_ptr).stub_pid, pid as u32) };
        // Parent no longer needs the child's socket end or the temporary RO fd.
        drop(child_sock);
        drop(ro_ro);

        // Open `pidfd` immediately while `pid` is owned by us and unreaped.
        let pidfd = try_pidfd_open(pid);

        let mut stub = Self {
            pid,
            stub_base: 0,
            is_child: true,
            handover_state: AtomicU8::new(HANDOVER_IDLE),
            lifeline_ns: config.handover_lifeline_ns,
            pidfd,
            reap_lock: Mutex::new(false),
            slot0_unadopted: AtomicBool::new(false),
            notif_watcher,
            notif_token: AtomicU64::new(NOTIF_TOKEN_NONE),
            notif_fd: None,
            spin_ticks,
            spin_adaptive: config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            _ro_fd: ro_fd,
            ro_ptr: ro_raw as *mut u8,
            _shm_fd: shm_fd,
            shm_ptr: shm_raw as *mut u8,
            mm_reply,
            _reply_fd: reply_fd,
            mm_lock: Mutex::new(MmInner {
                mm_seq: 0,
                spawn_seq: 0,
                slot0_pending: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
            }),
            slots: Mutex::new(SlotTable::default()),
        };

        // Wait until parallel stub bootstrap has completed: Thread 0 unmapped warden VMAs
        // and installed signal handlers, Thread 1 installed `vcpu_bpf_fprog` with
        // `NEW_LISTENER` and published `boot_notif_fd`, and Thread 0 published
        // `STATE_STUB_READY` after recording `stub_base`.
        let hdr = stub.global_hdr();
        if let Err(e) =
            stub.wait_for_state_inner(hdr, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS), None)
        {
            stub.terminate_and_reap();
            return Err(e);
        }

        // SAFETY: Stub published `STATE_STUB_READY` with Release semantics after writing `stub_base`.
        let stub_base = unsafe { core::ptr::read_volatile(&raw const (*hdr).stub_base) };
        if !ARM64_LAYOUT
            .stub_reserved
            .contains_range(stub_base, STUB_REGION_SIZE)
        {
            stub.terminate_and_reap();
            return Err(PlatformError::InvalidAddress);
        }
        stub.stub_base = stub_base;
        stub.write_noclone_filter();

        // Kick slot 0's spawn now when spawning inline (its altstack is already RW from
        // the bootstrap), so the spawner clones it while Thread 0 finishes booting and the
        // caller maps; the first `bind_slot` adopts it. Pooled stubs defer this kick until
        // `new_address_space` takes them so idle pooled stubs carry no extra vCPU process.
        if kick_slot0 {
            stub.kick_slot0();
        }

        // Thread 0 (MM) sends `notif_fd` over `STUB_SOCK_FD`, closes `notif_fd`, installs
        // `mm_bpf_fprog`, and publishes `mm_ack_seq == 0`. `STUB_REPLY_FD (4)` is already
        // installed from child bootstrap, so no post-boot `CMD_FD_INSTALL` RPC is needed.
        if let Err(e) = stub.wait_for_mm_ack(0) {
            stub.terminate_and_reap();
            return Err(e);
        }

        // Receive the spawner's `SECCOMP_FILTER_FLAG_NEW_LISTENER` fd queued by Thread 0.
        let notif_fd = match recv_fd_over_socket_nonblock(stub.parent_sock.as_raw_fd()) {
            Ok(fd) => Arc::new(fd),
            Err(e) => {
                stub.terminate_and_reap();
                return Err(e);
            }
        };
        stub.notif_fd = Some(notif_fd);

        Ok(stub)
    }

    /// Kick slot 0's vCPU clone without waiting so the spawner thread clones it in
    /// parallel with subsequent setup and mapping; the first `bind_slot` or export adopts it.
    fn kick_slot0(&self) {
        let mut mm = self
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = self.kick_spawn_locked(&mut mm, 0);
        debug_assert_eq!(seq, SLOT0_SPAWN_SEQ);
        mm.slot0_pending = true;
        self.slot0_unadopted.store(true, Ordering::Release);
    }

    /// Register this stub's `notif_fd` with `NotifWatcherShared` and store its token.
    fn register_notif(self: &Arc<Self>) -> Result<(), PlatformError> {
        let notif_fd = self
            .notif_fd
            .as_ref()
            .ok_or(PlatformError::InvalidArgument)?;
        let token = self
            .notif_watcher
            .register(Arc::clone(notif_fd), Arc::downgrade(self))?;
        self.notif_token.store(token, Ordering::Release);
        Ok(())
    }

    /// Publish the no-clone filter (absolute IP window and `fprog.filter`) in stub-RO memory.
    fn write_noclone_filter(&self) {
        let (_, _, vcpu_off, end_off) = stub_section_offsets();
        let (filters, len) = build_noclone_bpf(self.stub_base, vcpu_off as u32, end_off as u32);
        let fprog = SockFprog {
            len,
            _pad: [0; 3],
            filter: self.stub_base + MM_REQ_OFFSET + offset_of!(MmReqPage, noclone_filters) as u64,
        };
        let req = self.mm_req();
        // SAFETY: Warden-only writable page; no vCPU thread exists yet to read it.
        unsafe {
            core::ptr::write_volatile(&raw mut (*req).noclone_filters, filters);
            core::ptr::write_volatile(&raw mut (*req).noclone_fprog, fprog);
        }
    }

    #[inline]
    fn mm_req(&self) -> *mut MmReqPage {
        self.ro_ptr.cast()
    }

    #[inline]
    fn shm(&self) -> *mut ShmControl {
        self.shm_ptr.cast()
    }

    #[inline]
    fn global_hdr(&self) -> *mut ShmHeader {
        self.shm_ptr.cast()
    }

    #[inline]
    fn slot_ro(&self, index: u32) -> *mut SlotRo {
        self.ro_ptr
            .wrapping_add(MM_REQ_SIZE + index as usize * SLOT_RO_STRIDE as usize)
            .cast()
    }

    #[inline]
    fn slot_shm(&self, index: u32) -> *mut VcpuShm {
        self.shm_ptr
            .wrapping_add(SHM_GLOBAL_SIZE + index as usize * SLOT_SHM_STRIDE as usize)
            .cast()
    }

    #[inline]
    fn slot_hdr(&self, index: u32) -> *mut ShmHeader {
        self.slot_shm(index).cast()
    }

    #[inline]
    fn mm_req_seq(&self) -> &AtomicU32 {
        // SAFETY: `ro_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.mm_req()).mm_seq) }
    }

    #[inline]
    fn spawn_seq(&self) -> &AtomicU32 {
        // SAFETY: `ro_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.mm_req()).spawn_seq) }
    }

    #[inline]
    fn slot_run_gen(&self, index: u32) -> &AtomicU64 {
        // SAFETY: `index < MAX_VCPU_SLOTS` lies inside the RO mapping owned by `self`.
        unsafe { raw_atomic_u64(&raw const (*self.slot_ro(index)).run_gen) }
    }

    #[inline]
    fn slot_spin_hint(&self, index: u32) -> &AtomicU32 {
        // SAFETY: `index < MAX_VCPU_SLOTS` lies inside the RO mapping owned by `self`.
        unsafe { raw_atomic(&raw const (*self.slot_ro(index)).spin_hint) }
    }

    #[inline]
    fn slot_notif_gen(&self, index: u32) -> &AtomicU64 {
        // SAFETY: `index < MAX_VCPU_SLOTS` lies inside the RO mapping owned by `self`.
        unsafe { raw_atomic_u64(&raw const (*self.slot_ro(index)).notif_gen) }
    }

    #[inline]
    fn global_state(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.global_hdr()).state) }
    }

    #[inline]
    fn shm_mm_ack_seq(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.shm()).mm_ack_seq) }
    }

    #[inline]
    fn shm_mm_sleeping(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.shm()).mm_sleeping) }
    }

    /// Publish `STATE_WARDEN_CMD` (SeqCst) on slot `index` and wake its thread via
    /// `FUTEX_WAKE` only if sleeping. Caller holds the slot's `run`.
    #[inline]
    fn signal_cmd_to_stub(&self, index: u32, slot: Option<&Slot>) {
        self.slot_spin_hint(index)
            .store(self.peer_spins(slot.map(|s| &s.backoff)), Ordering::Relaxed);
        let hdr = self.slot_hdr(index);
        // SAFETY: `hdr` is a header page inside `shm_ptr`, mapped for the lifetime of `self`.
        let (state, stub_sleeping) = unsafe {
            (
                raw_atomic(&raw const (*hdr).state),
                raw_atomic(&raw const (*hdr).stub_sleeping),
            )
        };
        state.store(STATE_WARDEN_CMD, Ordering::SeqCst);
        if stub_sleeping.load(Ordering::SeqCst) != 0 {
            futex_wake_shared(state, 1);
        }
    }

    /// Publish `next_seq` in RO `MmReqPage::mm_seq` (SeqCst) and wake MM thread only if sleeping.
    #[inline]
    fn signal_mm_to_stub(&self, next_seq: u32) {
        // SAFETY: `ro_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.mm_req()).mm_spin_hint) }
            .store(self.peer_spins(Some(&self.mm_backoff)), Ordering::Relaxed);
        let seq = self.mm_req_seq();
        seq.store(next_seq, Ordering::SeqCst);
        if self.shm_mm_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(seq, 1);
        }
    }

    /// Stub-RO spin hint for the stub wait that mirrors the warden waiter `backoff`.
    fn peer_spins(&self, backoff: Option<&SpinBackoff>) -> u32 {
        u32::from(!self.spin_adaptive || backoff.is_some_and(|b| b.peer_spins(self.spin_ticks)))
    }

    /// Spin for up to `spin_ticks` until `done()`, unless `backoff` skips this wait.
    /// Only warden memory decides whether and how long the warden spins.
    fn spin_until(&self, backoff: Option<&SpinBackoff>, mut done: impl FnMut() -> bool) {
        if self.spin_ticks == 0 || backoff.is_some_and(|b| !b.try_spin()) {
            return;
        }
        let t0 = read_cntvct();
        loop {
            for _ in 0..16 {
                core::hint::spin_loop();
                if done() {
                    if let Some(b) = backoff {
                        b.hit();
                    }
                    return;
                }
            }
            if read_cntvct().wrapping_sub(t0) >= self.spin_ticks {
                break;
            }
        }
        if let (true, Some(b)) = (self.spin_adaptive, backoff) {
            b.miss();
        }
    }

    /// Wait for the thread behind `hdr` to transition `state` to `expected` (spin-before-futex).
    /// `max_wait_ns = None` waits until the guest traps/kicks or the stub dies.
    fn wait_for_state_inner(
        &self,
        hdr: *mut ShmHeader,
        expected: u32,
        max_wait_ns: Option<u64>,
        slot: Option<&Slot>,
    ) -> Result<(), PlatformError> {
        // SAFETY: `hdr` is a header page inside `shm_ptr`, mapped for the lifetime of `self`.
        let (state, warden_sleeping) = unsafe {
            (
                raw_atomic(&raw const (*hdr).state),
                raw_atomic(&raw const (*hdr).warden_sleeping),
            )
        };

        let cur = state.load(Ordering::Acquire);
        if cur == expected {
            return Ok(());
        }
        if cur == STATE_STUB_DEAD {
            let err = self.stub_dead_error(hdr);
            self.terminate_and_reap();
            return Err(err);
        }

        self.spin_until(slot.map(|s| &s.backoff), || {
            let s = state.load(Ordering::Acquire);
            s == expected || s == STATE_STUB_DEAD
        });

        // Futex sleep phase (Dekker-ordered against stub's stlr + dmb ish + ldr).
        let wait_start_ns = max_wait_ns.map(|_| monotonic_nanos());
        loop {
            let s = state.load(Ordering::Acquire);
            if s == expected {
                return Ok(());
            }
            if s == STATE_STUB_DEAD {
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let s2 = state.load(Ordering::SeqCst);
            if s2 == expected {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if s2 == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            let err = futex_wait_timeout(state, s2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            let s3 = state.load(Ordering::Acquire);
            if s3 == expected {
                return Ok(());
            }
            if s3 == STATE_STUB_DEAD {
                let dead_err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(dead_err);
            }

            // Poll stub exit on BOTH `ETIMEDOUT` and `EINTR`, and unconditionally
            // wake the thread if our command is still unconsumed (`stub_sleeping = 0` defense).
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if let Some(slot) = slot {
                    // A dead vCPU process, or one that ignores a kick (a guest can block
                    // `KICK_SIG` with a hand-built `rt_sigreturn` frame), kills the space.
                    let kicked = slot.kicked_at.load(Ordering::Acquire);
                    if slot.exited()
                        || (max_wait_ns.is_none()
                            && kicked != 0
                            && monotonic_nanos().saturating_sub(kicked) >= KICK_DEADLINE_NS)
                    {
                        self.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                    }
                }
                if s3 == STATE_WARDEN_CMD {
                    futex_wake_shared(state, 1);
                }
            }

            // Unconditional deadline check regardless of `err` (`ETIMEDOUT`, `EINTR`,
            // `EAGAIN` from hostile SHM state toggling, or `0` from `FUTEX_WAKE` spam).
            if let (Some(limit_ns), Some(start_ns)) = (max_wait_ns, wait_start_ns)
                && monotonic_nanos().saturating_sub(start_ns) >= limit_ns
            {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Bounded internal RPC wait for Thread 0 (MM) to publish `shm.mm_ack_seq == expected_seq`.
    fn wait_for_mm_ack(&self, expected_seq: u32) -> Result<(), PlatformError> {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let sleeping = unsafe { raw_atomic(&raw const (*self.shm()).mm_warden_sleeping) };
        self.wait_for_ack(
            self.shm_mm_ack_seq(),
            sleeping,
            self.mm_req_seq(),
            expected_seq,
        )
    }

    /// Bounded internal RPC wait for a stub boot thread to publish `ack == expected_seq`,
    /// re-waking `request` on every poll even if a hostile guest cleared its sleeping flag.
    fn wait_for_ack(
        &self,
        ack: &AtomicU32,
        warden_sleeping: &AtomicU32,
        request: &AtomicU32,
        expected_seq: u32,
    ) -> Result<(), PlatformError> {
        let state = self.global_state();
        let hdr = self.global_hdr();

        if ack.load(Ordering::Acquire) == expected_seq {
            return Ok(());
        }
        if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
            let err = self.stub_dead_error(hdr);
            self.terminate_and_reap();
            return Err(err);
        }

        self.spin_until(None, || {
            ack.load(Ordering::Acquire) == expected_seq
                || state.load(Ordering::Acquire) == STATE_STUB_DEAD
        });

        let wait_start_ns = monotonic_nanos();
        loop {
            let cur = ack.load(Ordering::Acquire);
            if cur == expected_seq {
                return Ok(());
            }
            if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let cur2 = ack.load(Ordering::SeqCst);
            if cur2 == expected_seq {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if state.load(Ordering::SeqCst) == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            let err = futex_wait_timeout(ack, cur2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            if ack.load(Ordering::Acquire) == expected_seq {
                return Ok(());
            }
            if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                let dead_err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(dead_err);
            }

            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                futex_wake_shared(request, 1);
            }

            if monotonic_nanos().saturating_sub(wait_start_ns) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    fn stub_dead_error(&self, hdr: *mut ShmHeader) -> PlatformError {
        // SAFETY: Stub wrote `stub_err` before publishing `STATE_STUB_DEAD`.
        let code = unsafe { core::ptr::read_volatile(&raw const (*hdr).stub_err) };
        decode_stub_dead_error(code)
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

    fn write_resume_cmd(&self, slot: u32, guest_regs: &Regs) {
        let shm = self.slot_shm(slot);
        // SAFETY: Caller holds `slot.run` and the vCPU thread is parked waiting for a command.
        // `Regs` is `#[repr(C)]`, 288 bytes (36 × u64) with 8-byte alignment and zero padding;
        // word-wise volatile stores avoid copying `Regs` through a stack temporary and never
        // form a Rust reference to shared IPC memory.
        unsafe {
            let src = core::ptr::from_ref(guest_regs).cast::<u64>();
            let dst = (&raw mut (*shm).regs).cast::<u64>();
            for i in 0..REGS_U64_LEN {
                core::ptr::write_volatile(dst.add(i), *src.add(i));
            }
            core::ptr::write_volatile(&raw mut (*shm).hdr.cmd, CMD_RESUME);
        }
    }

    fn read_exit_meta(&self, slot: u32) -> StubExitMeta {
        let shm = self.slot_shm(slot);
        // SAFETY: The vCPU thread published `STATE_STUB_EXIT` with Release semantics after
        // writing `regs` and `sig_*`; raw volatile reads avoid forming references over IPC memory.
        unsafe {
            StubExitMeta {
                exit_kind: core::ptr::read_volatile(&raw const (*shm).sig_exit_kind),
                signo: core::ptr::read_volatile(&raw const (*shm).sig_signo),
                code: core::ptr::read_volatile(&raw const (*shm).sig_code),
                arch: core::ptr::read_volatile(&raw const (*shm).sig_arch),
                addr: core::ptr::read_volatile(&raw const (*shm).sig_addr),
                esr: core::ptr::read_volatile(&raw const (*shm).sig_esr),
                errno: core::ptr::read_volatile(&raw const (*shm).sig_errno),
            }
        }
    }

    fn read_exit_regs_into(&self, slot: u32, out: &mut Regs) {
        let shm = self.slot_shm(slot);
        // SAFETY: The vCPU thread published `STATE_STUB_EXIT` with Release semantics after
        // writing `regs`; `Regs` is `#[repr(C)]`, 36 × u64 with 8-byte alignment and zero
        // padding, so word-wise volatile loads copy straight into `out` without references
        // over IPC memory or intermediate stack buffers.
        unsafe {
            let src = (&raw const (*shm).regs).cast::<u64>();
            let dst = core::ptr::from_mut(out).cast::<u64>();
            for i in 0..REGS_U64_LEN {
                *dst.add(i) = core::ptr::read_volatile(src.add(i));
            }
        }
    }

    /// Submit one MM RPC (`mm_cmd` + args already written) and wait for its reply.
    fn rpc_mm_submit_locked(&self, mm: &mut MmInner) -> Result<(), PlatformError> {
        let next_seq = mm.mm_seq.wrapping_add(1);
        mm.mm_seq = next_seq;
        self.mm_reply().store(0, Ordering::SeqCst);
        self.signal_mm_to_stub(next_seq);
        let reply = self.wait_for_mm_reply();
        if self.spin_adaptive {
            self.mm_backoff.done();
        }
        match reply? {
            0 => Ok(()),
            errno => Err(errno_to_platform_error(i32::from(errno))),
        }
    }

    /// Byte 0 of the reply memfd, which only the MM thread can write (`pwrite64`).
    fn mm_reply(&self) -> &AtomicU32 {
        // SAFETY: `mm_reply` is a live, page-aligned shared mapping owned by `self`.
        unsafe { &*(self.mm_reply.addr as *const AtomicU32) }
    }

    /// Wait for the MM thread's reply byte (1 + errno), the only completion the warden
    /// trusts: guest vCPUs run concurrently and can forge everything in RW shm. The RW
    /// `mm_ack_seq` only wakes the warden. One RPC is in flight at a time under `mm_lock`,
    /// and a timeout kills the stub, so a late reply never lands on the next RPC.
    fn wait_for_mm_reply(&self) -> Result<u8, PlatformError> {
        let reply = self.mm_reply();
        let done = || match reply.load(Ordering::Acquire) & 0xff {
            0 => None,
            b => Some((b - 1) as u8),
        };
        self.spin_until(Some(&self.mm_backoff), || done().is_some());
        if let Some(status) = done() {
            return Ok(status);
        }
        let ack = self.shm_mm_ack_seq();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let sleeping = unsafe { raw_atomic(&raw const (*self.shm()).mm_warden_sleeping) };
        let start = monotonic_nanos();
        let mut woke = false;
        loop {
            sleeping.store(1, Ordering::SeqCst);
            let hint = ack.load(Ordering::SeqCst);
            if let Some(status) = done() {
                sleeping.store(0, Ordering::Release);
                return Ok(status);
            }
            if !woke {
                // A hostile guest may have cleared `mm_sleeping`.
                futex_wake_shared(self.mm_req_seq(), 1);
                woke = true;
            }
            let _ = futex_wait_timeout(ack, hint, FUTEX_POLL_NS);
            sleeping.store(0, Ordering::Release);
            if let Some(status) = done() {
                return Ok(status);
            }
            if self.global_state().load(Ordering::Acquire) == STATE_STUB_DEAD {
                let err = self.stub_dead_error(self.global_hdr());
                self.terminate_and_reap();
                return Err(err);
            }
            if self.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            if monotonic_nanos().saturating_sub(start) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Reset `mm_ack_seq` and write `cmd` + args into stub-RO `MmReqPage`.
    fn rpc_mm_prepare_locked(&self, mm: &MmInner, cmd: u32, args: [u64; 6]) {
        self.shm_mm_ack_seq().store(mm.mm_seq, Ordering::Relaxed);
        let req = self.mm_req();
        // SAFETY: Caller holds `mm_lock`; Thread 0 is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*req).mm_cmd, cmd);
            core::ptr::write_volatile(&raw mut (*req).mm_arg0, args[0]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg1, args[1]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg2, args[2]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg3, args[3]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg4, args[4]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg5, args[5]);
        }
    }

    /// Map `req`. A backing with a registry fd guard is sent to the stub once and kept at
    /// a warden-chosen cache fd; later maps of it skip `sendmsg`/`recvmsg`/`close`.
    fn rpc_mmap_locked(
        &self,
        mm: &mut MmInner,
        req: StubMmapArgs,
        cache_key: Option<(RegionId, &Arc<OwnedFd>)>,
    ) -> Result<(), PlatformError> {
        let args = |fd: u64| [req.addr, req.len, req.prot, req.flags, req.offset, fd];
        let Some((region, guard)) = cache_key else {
            self.rpc_mm_prepare_locked(mm, CMD_MMAP, args(0));
            send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
            return self.rpc_mm_submit_locked(mm);
        };
        let hit = mm.fd_cache.iter().position(|e| {
            e.as_ref().is_some_and(|c| {
                c.region == region && c.fd.upgrade().is_some_and(|a| Arc::ptr_eq(&a, guard))
            })
        });
        if let Some(i) = hit {
            self.rpc_mm_prepare_locked(mm, CMD_MMAP_FD, args(FD_CACHE_BASE + i as u64));
            return self.rpc_mm_submit_locked(mm);
        }
        let i = self.evict_fd_cache_locked(mm)?;
        self.rpc_mm_prepare_locked(mm, CMD_MMAP_INSTALL, args(FD_CACHE_BASE + i as u64));
        send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
        match self.rpc_mm_submit_locked(mm) {
            Ok(()) => {
                mm.fd_cache[i] = Some(CachedFd {
                    region,
                    fd: Arc::downgrade(guard),
                });
                Ok(())
            }
            // `dup3` failed (the cache fd is above the stub's `RLIMIT_NOFILE`): map uncached.
            Err(PlatformError::Backend(e)) if e == Errno::EBADF.raw() => {
                self.rpc_mm_prepare_locked(mm, CMD_MMAP, args(0));
                send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
                self.rpc_mm_submit_locked(mm)
            }
            // `mmap` failed after `dup3`: close the fd so no untracked one pins the backing.
            Err(e) => {
                if !self.poll_stub_exited() {
                    let fd = FD_CACHE_BASE + i as u64;
                    self.rpc_mm_prepare_locked(mm, CMD_CLOSE, [0, 0, 0, 0, 0, fd]);
                    let _ = self.rpc_mm_submit_locked(mm);
                }
                Err(e)
            }
        }
    }

    /// Close dead cache entries and return a free slot, evicting round-robin when every
    /// entry is live (`dup3` replaces the evicted fd atomically).
    fn evict_fd_cache_locked(&self, mm: &mut MmInner) -> Result<usize, PlatformError> {
        self.close_dead_fds_locked(mm)?;
        let i = match mm.fd_cache.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let i = mm.next_victim;
                mm.next_victim = (i + 1) % FD_CACHE_SLOTS;
                i
            }
        };
        mm.fd_cache[i] = None;
        Ok(i)
    }

    /// Close cache fds whose registry backing has been released, so the stub stops pinning it.
    fn close_dead_fds_locked(&self, mm: &mut MmInner) -> Result<(), PlatformError> {
        for i in 0..FD_CACHE_SLOTS {
            if mm.fd_cache[i]
                .as_ref()
                .is_some_and(|c| c.fd.strong_count() == 0)
            {
                mm.fd_cache[i] = None;
                self.rpc_mm_prepare_locked(
                    mm,
                    CMD_CLOSE,
                    [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                );
                self.rpc_mm_submit_locked(mm)?;
            }
        }
        Ok(())
    }

    fn rpc_mm_range_locked(
        &self,
        mm: &mut MmInner,
        cmd: u32,
        mut addr: u64,
        mut rem: u64,
        prot: u64,
    ) -> Result<(), PlatformError> {
        // Always send at least one RPC: `activate_live_space` probes with `mprotect(0, 0, 0)`.
        loop {
            let chunk = rem.min(MAX_MM_RANGE_RPC_LEN);
            self.rpc_mm_prepare_locked(mm, cmd, [addr, chunk, prot, 0, 0, 0]);
            self.rpc_mm_submit_locked(mm)?;
            rem -= chunk;
            if rem == 0 {
                return Ok(());
            }
            addr += chunk;
        }
    }

    fn rpc_mprotect_locked(
        &self,
        mm: &mut MmInner,
        addr: u64,
        len: u64,
        prot: u64,
    ) -> Result<(), PlatformError> {
        self.rpc_mm_range_locked(mm, CMD_MPROTECT, addr, len, prot)
    }

    fn rpc_munmap_locked(
        &self,
        mm: &mut MmInner,
        addr: u64,
        len: u64,
    ) -> Result<(), PlatformError> {
        self.rpc_mm_range_locked(mm, CMD_MUNMAP, addr, len, 0)?;
        // Backings are released after their last unmap. The unmap already took effect, so a
        // failed close (stub already killed) is not its error.
        let _ = self.close_dead_fds_locked(mm);
        Ok(())
    }

    /// Issue one vCPU-thread command on `slot` and wait (bounded) for `STATE_STUB_READY`.
    fn rpc_slot_cmd(&self, slot: u32, cmd: u32) -> Result<i64, PlatformError> {
        let hdr = self.slot_hdr(slot);
        // SAFETY: Caller holds `slot.run` and the vCPU thread is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*hdr).cmd, cmd);
            core::ptr::write_volatile(&raw mut (*hdr).rpc_ret, 0);
        }
        let s = self.slot_at(slot);
        self.signal_cmd_to_stub(slot, s.as_deref());
        let r = self.wait_for_state_inner(
            hdr,
            STATE_STUB_READY,
            Some(INTERNAL_RPC_TIMEOUT_NS),
            s.as_deref(),
        );
        if self.spin_adaptive
            && let Some(s) = &s
        {
            s.backoff.done();
        }
        r?;
        // SAFETY: The vCPU thread published `STATE_STUB_READY` after writing `rpc_ret`.
        Ok(unsafe { core::ptr::read_volatile(&raw const (*hdr).rpc_ret) })
    }

    fn rpc_get_fp_locked(&self, slot: u32, _run: &mut SlotRun) -> Result<FpState, PlatformError> {
        decode_rpc_i64(self.rpc_slot_cmd(slot, CMD_GET_FP)?)?;
        // SAFETY: The vCPU thread published `STATE_STUB_READY` after writing `fp_buf`.
        let fp_bytes =
            unsafe { core::ptr::read_volatile(&raw const (*self.slot_shm(slot)).fp_buf) };
        Ok(FpState::from_le_bytes(&fp_bytes))
    }

    fn rpc_set_fp_locked(
        &self,
        slot: u32,
        _run: &mut SlotRun,
        fp: &FpState,
    ) -> Result<(), PlatformError> {
        let mut sanitized = *fp;
        sanitized._reserved = [0; 2];
        // SAFETY: Caller holds `slot.run` and the vCPU thread is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(
                &raw mut (*self.slot_shm(slot)).fp_buf,
                sanitized.to_le_bytes(),
            );
        }
        decode_rpc_i64(self.rpc_slot_cmd(slot, CMD_SET_FP)?)?;
        Ok(())
    }

    fn rpc_drain_kick_locked(&self, slot: u32, _run: &mut SlotRun) -> Result<(), PlatformError> {
        self.rpc_slot_cmd(slot, CMD_DRAIN_KICK).map(|_| ())
    }

    /// Return `vcpu`'s slot in this stub, binding a free slot or spawning a new vCPU thread.
    fn bind_slot(&self, vcpu: VcpuId) -> Result<Arc<Slot>, PlatformError> {
        let mut mm = self
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if mm.slot0_pending {
            // First bind in this stub: slot 0 was kicked by `StubProcess::kick_slot0` and no
            // slot has been adopted since, so no guest code has ever run here and only sealed
            // stub code has written `spawn_ret`.
            mm.slot0_pending = false;
            let slot = self.adopt_kicked_locked(SLOT0_SPAWN_SEQ, 0, false)?;
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert!(table.slots.len() == 1 && table.by_vcpu.is_empty());
            table.by_vcpu.insert(vcpu, 0);
            return Ok(slot);
        }
        let index = {
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&i) = table.by_vcpu.get(&vcpu) {
                return Ok(Arc::clone(&table.slots[i as usize]));
            }
            if let Some(i) = table.free.pop() {
                table.by_vcpu.insert(vcpu, i);
                return Ok(Arc::clone(&table.slots[i as usize]));
            }
            if table.slots.len() as u64 >= MAX_VCPU_SLOTS {
                return Err(PlatformError::OutOfMemory);
            }
            table.slots.len() as u32
        };
        let slot = self.spawn_slot_locked(&mut mm, index, true)?;
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .insert(vcpu, index);
        Ok(slot)
    }

    /// Make slot `index`'s altstack RW, ask the spawner thread to clone its vCPU thread,
    /// and wait until that thread parks in its command loop.
    ///
    /// The kernel confirms via `/proc/<tid>/status` that the `tid` in `spawn_ret` is a live
    /// child vCPU of this stub: once guest code may have run in this stub
    /// (`guest_may_have_run`), `spawn_ret` in RW memory is untrusted; before that (slot 0,
    /// kicked by `StubProcess::kick_slot0` and adopted on the first bind or export) only
    /// sealed stub code has written it, but a slot 0 that died since was reaped at once and
    /// its tid may have been reused, which is then reported as `ESRCH`.
    fn spawn_slot_locked(
        &self,
        mm: &mut MmInner,
        index: u32,
        guest_may_have_run: bool,
    ) -> Result<Arc<Slot>, PlatformError> {
        let stack_lo =
            self.stub_base + ALTSTACKS_OFFSET + (index as u64) * ALTSTACK_STRIDE + ALTSTACK_GUARD;
        self.rpc_mprotect_locked(mm, stack_lo, ALTSTACK_SIZE, PROT_RW as u64)?;
        let next = self.kick_spawn_locked(mm, index);
        self.adopt_kicked_locked(next, index, guest_may_have_run)
    }

    /// Reset slot `index`'s handshake fields and ask the spawner thread to clone its vCPU
    /// thread, without waiting. Returns the spawn sequence number its ack will carry. The
    /// caller holds `mm_lock` (or owns the stub exclusively) and adopts the thread with
    /// [`Self::adopt_kicked_locked`] before the next kick.
    fn kick_spawn_locked(&self, mm: &mut MmInner, index: u32) -> u32 {
        let hdr = self.slot_hdr(index);
        let shm = self.shm();
        let prev = mm.spawn_seq;
        let next = prev.wrapping_add(1);
        // SAFETY: Slot `index` has no thread yet; the global spawn channel is serialized by
        // `mm_lock`. Resetting `spawn_ack_seq` defeats a value pre-written by a hostile guest.
        unsafe {
            raw_atomic(&raw const (*hdr).state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*hdr).stub_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*hdr).warden_sleeping).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*hdr).stub_err, 0);
            self.slot_run_gen(index).store(0, Ordering::Relaxed);
            self.slot_notif_gen(index).store(0, Ordering::Relaxed);
            self.slot_spin_hint(index)
                .store(u32::from(!self.spin_adaptive), Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*shm).spawn_ret, -(Errno::EIO.raw() as i64));
            core::ptr::write_volatile(&raw mut (*self.mm_req()).spawn_slot, index);
            raw_atomic(&raw const (*shm).spawn_ack_seq).store(prev, Ordering::Relaxed);
        }
        mm.spawn_seq = next;
        let request = self.spawn_seq();
        request.store(next, Ordering::SeqCst);
        futex_wake_shared(request, 1);
        next
    }

    /// Adopt the vCPU thread of the spawn kicked as `next` for slot `index`.
    ///
    /// From the kick on a vCPU thread may exist for this slot: any failure kills the stub,
    /// so no unadopted thread is left on the slot's altstack and `VcpuShm`.
    fn adopt_kicked_locked(
        &self,
        next: u32,
        index: u32,
        guest_may_have_run: bool,
    ) -> Result<Arc<Slot>, PlatformError> {
        let shm = self.shm();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let (ack, sleeping) = unsafe {
            (
                raw_atomic(&raw const (*shm).spawn_ack_seq),
                raw_atomic(&raw const (*shm).spawn_warden_sleeping),
            )
        };
        let request = self.spawn_seq();
        let slot = self.adopt_spawned(ack, sleeping, request, next, index, guest_may_have_run);
        if slot.is_err() {
            let died = self.poll_stub_exited();
            self.terminate_and_reap();
            if died {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
        }
        slot
    }

    fn adopt_spawned(
        &self,
        ack: &AtomicU32,
        sleeping: &AtomicU32,
        request: &AtomicU32,
        next: u32,
        index: u32,
        guest_may_have_run: bool,
    ) -> Result<Arc<Slot>, PlatformError> {
        let eio = PlatformError::Backend(Errno::EIO.raw());
        self.wait_for_ack(ack, sleeping, request, next)?;
        // SAFETY: `shm_ptr` stays mapped for the lifetime of `StubProcess`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*self.shm()).spawn_ret) };
        // `spawn_ret` is RW and a running guest vCPU can forge it: it only names a candidate.
        let tid = i32::try_from(decode_rpc_i64(ret)?)
            .ok()
            .filter(|&t| t > 0)
            .ok_or(eio)?;
        let pidfd = if guest_may_have_run {
            self.verify_vcpu_process(tid).ok_or(eio)?
        } else {
            // Only sealed stub code has written `spawn_ret`, so a `tid` that is not (or no
            // longer) a vCPU process of this stub means slot 0 or the stub has died. A slot
            // 0 that died was reaped at once and its tid may name another process by now.
            self.verify_vcpu_process(tid)
                .ok_or(PlatformError::Backend(Errno::ESRCH.raw()))?
        };
        let slot = Arc::new(Slot {
            index,
            tid,
            pidfd,
            kicked_at: AtomicU64::new(0),
            run: Mutex::new(SlotRun {
                fp_owner: None,
                run_gen: 0,
            }),
            notif_mu: Mutex::new(()),
            backoff: SpinBackoff::default(),
        });
        // In the table before the wait, so that a teardown from here on kills this vCPU
        // process and waits for it before the stub. The caller adds it to `by_vcpu` or `free`.
        {
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert_eq!(table.slots.len(), index as usize);
            table.slots.push(Arc::clone(&slot));
        }
        if index == 0 {
            self.slot0_unadopted.store(false, Ordering::Release);
        }
        self.wait_for_state_inner(
            self.slot_hdr(index),
            STATE_STUB_READY,
            Some(INTERNAL_RPC_TIMEOUT_NS),
            None,
        )?;
        Ok(slot)
    }

    /// Ask the kernel whether `tid` is a vCPU process of this stub that is not a slot yet:
    /// its own thread group, a child of the stub (only the spawner clones), and still alive
    /// after `/proc` was read, so the pidfd and the `/proc` entry name the same process; and
    /// the stub still unreaped after that, so its pid named the stub when `/proc` was read.
    fn verify_vcpu_process(&self, tid: i32) -> Option<OwnedFd> {
        let pidfd = try_pidfd_open(tid)?;
        let status = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
        let field = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .map(str::trim)
                .and_then(|v| v.parse::<i32>().ok())
        };
        let ours = field("Tgid:") == Some(tid)
            && field("PPid:") == Some(self.pid)
            && self.slot_by_tid(tid).is_none()
            && !pidfd_exited(&pidfd)
            && !self.poll_stub_exited();
        ours.then_some(pidfd)
    }

    /// Release `vcpu`'s slot (its thread stays parked for the next binder).
    fn unbind_slot(&self, vcpu: VcpuId) -> Option<Arc<Slot>> {
        let mut table = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = table.by_vcpu.remove(&vcpu)?;
        table.free.push(index);
        Some(Arc::clone(&table.slots[index as usize]))
    }

    fn slot_at(&self, index: u32) -> Option<Arc<Slot>> {
        let table = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.slots.get(index as usize).cloned()
    }

    fn slot_by_tid(&self, tid: i32) -> Option<Arc<Slot>> {
        let table = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.slots.iter().find(|s| s.tid == tid).cloned()
    }

    fn all_slots(&self) -> Vec<Arc<Slot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .slots
            .clone()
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

    /// Non-blocking adoption of a pipelined slot 0 whose spawner ack has already landed.
    /// Returns `true` once slot 0 is in `self.slots` (or its `clone` failed); returns `false`
    /// if the clone is still in flight or slot 0 has already died, so that the caller falls
    /// back to synchronous [`Self::terminate_and_reap`].
    fn try_adopt_completed_slot0_nonblock(&self, mm: &mut MmInner) -> bool {
        let shm = self.shm();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let ack = unsafe { raw_atomic(&raw const (*shm).spawn_ack_seq) }.load(Ordering::Acquire);
        if ack != SLOT0_SPAWN_SEQ {
            return false;
        }
        // SAFETY: Sealed stub code wrote `spawn_ret` before Release-storing `spawn_ack_seq`,
        // and no guest code has ever run while `mm.slot0_pending` is true.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*shm).spawn_ret) };
        if ret < 0 {
            mm.slot0_pending = false;
            self.slot0_unadopted.store(false, Ordering::Release);
            return true;
        }
        // A slot 0 that already died (and whose tid may have been reused) fails this check;
        // the synchronous path then finds nothing to wait for.
        let Some((tid, pidfd)) = i32::try_from(ret)
            .ok()
            .and_then(|tid| Some((tid, self.verify_vcpu_process(tid)?)))
        else {
            return false;
        };
        let slot = Arc::new(Slot {
            index: 0,
            tid,
            pidfd,
            kicked_at: AtomicU64::new(0),
            run: Mutex::new(SlotRun {
                fp_owner: None,
                run_gen: 0,
            }),
            notif_mu: Mutex::new(()),
            backoff: SpinBackoff::default(),
        });
        {
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if table.slots.is_empty() {
                table.slots.push(slot);
            }
        }
        mm.slot0_pending = false;
        self.slot0_unadopted.store(false, Ordering::Release);
        true
    }

    /// Wait up to `deadline` for a kicked, unadopted slot 0 (`SLOT0_SPAWN_SEQ`) to publish
    /// its tid without touching `mm_lock` (which the caller may already hold).
    fn collect_pending_slot0_pidfd(&self, deadline: u64) -> Option<OwnedFd> {
        let shm = self.shm();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let ack = unsafe { raw_atomic(&raw const (*shm).spawn_ack_seq) };
        let request = self.spawn_seq();
        loop {
            if ack.load(Ordering::Acquire) == SLOT0_SPAWN_SEQ {
                break;
            }
            if self.global_state().load(Ordering::Acquire) == STATE_STUB_DEAD
                || self.poll_stub_exited()
            {
                return None;
            }
            let rem = deadline.saturating_sub(monotonic_nanos());
            if rem == 0 {
                return None;
            }
            let cur = ack.load(Ordering::Acquire);
            if cur == SLOT0_SPAWN_SEQ {
                break;
            }
            let err = futex_wait_timeout(ack, cur, rem.min(FUTEX_POLL_NS as u64) as i64);
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                futex_wake_shared(request, 1);
            }
        }
        // SAFETY: Sealed stub code wrote `spawn_ret` before Release-storing `spawn_ack_seq`;
        // no guest code has ever run while `slot0_unadopted` was set.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*shm).spawn_ret) };
        self.verify_vcpu_process(i32::try_from(ret).ok().filter(|&t| t > 0)?)
    }

    /// `SIGKILL` every vCPU process, unmap everything below the stub window
    /// (`[0, stub_base)`) on Thread 0, wait until the vCPU processes have exited (the
    /// `munmap` round trip covers most of that; see [`Self::terminate_and_reap`] for why and
    /// for the bound), then send `SIGKILL` to the stub without waiting for `wait4`.
    ///
    /// `munmap` returns only after every CPU running the stub's mm has flushed its TLB, so
    /// no stub thread can touch any guest page afterwards. Returns `false` if a step fails,
    /// if a pipelined slot 0 is still being cloned, or if this stub is `Committed`/`Staged`
    /// (caller falls back to synchronous [`Self::terminate_and_reap`]).
    fn revoke_guest_memory_and_kill(&self) -> bool {
        if self.skips_teardown() {
            return false;
        }
        let deadline = monotonic_nanos().saturating_add(INTERNAL_RPC_TIMEOUT_NS);
        let slots = {
            let mut mm = self
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mm.slot0_pending && !self.try_adopt_completed_slot0_nonblock(&mut mm) {
                return false;
            }
            let slots = self.all_slots();
            for slot in &slots {
                let _ = slot.signal(SIGKILL);
            }
            self.rpc_mm_prepare_locked(&mm, CMD_MUNMAP, [0, self.stub_base, 0, 0, 0, 0]);
            if self.rpc_mm_submit_locked(&mut mm).is_err() {
                return false;
            }
            slots
        };
        wait_all_exited(slots.iter().map(|s| &s.pidfd), deadline);
        if let Some(ref pidfd) = self.pidfd {
            pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL).is_ok()
        } else if self.is_child {
            sys::kill(self.pid, SIGKILL).is_ok()
        } else {
            false
        }
    }

    /// Kill (`SIGKILL`) every vCPU process and wait until each has exited, then kill the
    /// stub and synchronously reap (`wait4`) the stub child under `reap_lock` (or wait via
    /// bounded `pidfd` `POLLIN` for an adopted non-child stub). Idempotent, and a no-op when
    /// `Committed` or `Staged`.
    ///
    /// The order matters: the stub reaps a vCPU process that exits while the stub lives, and
    /// one still exiting when the stub dies goes to process 1. The wait is bounded by
    /// `INTERNAL_RPC_TIMEOUT_NS` for all of them: past it an orphan beats a hang.
    fn terminate_and_reap(&self) {
        if self.skips_teardown() {
            return;
        }
        for slot in self.all_slots() {
            let _ = slot.signal(SIGKILL);
        }
        if !self.poll_stub_exited() {
            let deadline = monotonic_nanos().saturating_add(INTERNAL_RPC_TIMEOUT_NS);
            let slot0 = self
                .slot0_unadopted
                .load(Ordering::Acquire)
                .then(|| self.collect_pending_slot0_pidfd(deadline))
                .flatten();
            if let Some(ref pidfd) = slot0 {
                let _ = pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL);
            }
            // The table is read after the flag: a slot 0 adopted in between is in it (and
            // `collect_pending_slot0_pidfd` refuses a tid that is), as is any slot whose
            // bootstrap a concurrent `bind_slot` has started.
            let slots = self.all_slots();
            for slot in &slots {
                let _ = slot.signal(SIGKILL);
            }
            wait_all_exited(
                slots.iter().map(|s| &s.pidfd).chain(slot0.as_ref()),
                deadline,
            );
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
    }

    /// Idempotently unregister this stub's `USER_NOTIF` token from `NotifWatcherShared`.
    /// Called BEFORE `terminate_and_reap()` during orderly teardown so closing the stub
    /// process doesn't generate spurious `EPOLLHUP` wakeups.
    fn unregister_notif(&self) {
        let token = self.notif_token.swap(NOTIF_TOKEN_NONE, Ordering::AcqRel);
        if token != NOTIF_TOKEN_NONE {
            self.notif_watcher.unregister(token);
        }
    }
}

/// Lock `slot.run`, killing the stub if a `run()` holds it past `INTERNAL_RPC_TIMEOUT_NS`
/// (a guest that blocked `KICK_SIG` must not wedge teardown); its `run()` then fails.
fn lock_or_kill<'a>(
    m: &'a Mutex<SlotRun>,
    stub: &StubProcess,
) -> std::sync::MutexGuard<'a, SlotRun> {
    let start = monotonic_nanos();
    loop {
        match m.try_lock() {
            Ok(g) => return g,
            Err(std::sync::TryLockError::Poisoned(p)) => return p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if monotonic_nanos().saturating_sub(start) >= INTERNAL_RPC_TIMEOUT_NS {
            stub.terminate_and_reap();
            return m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

impl Drop for StubProcess {
    fn drop(&mut self) {
        self.unregister_notif();
        if !self.skips_teardown() {
            self.terminate_and_reap();
        }
        // SAFETY: `shm_ptr` and `ro_ptr` came from successful `mmap`s owned by `StubProcess`.
        unsafe {
            let _ = sys::munmap(self.shm_ptr as usize, SHM_SIZE);
            let _ = sys::munmap(self.ro_ptr as usize, RO_SIZE);
        }
    }
}

/// Destroyed stubs left for a later sweep beyond which `destroy_address_space` reaps itself.
const MAX_DYING_STUBS: usize = 8;

/// Stubs already killed by `destroy_address_space` (guest memory unmapped, `SIGKILL` sent)
/// and not yet reaped. Swept without blocking on every space creation and destruction.
#[derive(Default)]
struct DyingStubs(Mutex<Vec<StubProcess>>);

impl DyingStubs {
    /// Add `killed` (if any), reap every stub that has exited, and return the ones the
    /// caller must drop (reaping them) outside the lock: those exited, plus the oldest
    /// if more than [`MAX_DYING_STUBS`] remain.
    fn sweep(&self, killed: Option<StubProcess>) -> Vec<StubProcess> {
        let mut dying = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dying.extend(killed);
        let mut done: Vec<StubProcess> = dying.extract_if(.., |s| s.poll_stub_exited()).collect();
        if dying.len() > MAX_DYING_STUBS {
            done.push(dying.remove(0));
        }
        done
    }

    fn take_all(&self) -> Vec<StubProcess> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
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
    notif_watcher: Arc<NotifWatcherShared>,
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
    refill_thread: Option<JoinHandle<()>>,
}

impl StubPool {
    fn new(
        target: usize,
        config: SeccompTrapConfig,
        notif_watcher: Arc<NotifWatcherShared>,
    ) -> Option<Self> {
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
            notif_watcher,
        });
        let bg = Arc::clone(&shared);
        let handle = thread::Builder::new()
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
    StubProcess::spawn(shared.config, Arc::clone(&shared.notif_watcher), false)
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
    /// Raw pointer to the `Slot` currently executing this vCPU. Populated ONLY after
    /// acquiring `slot.run` from a live `&Slot` owned by `Platform::run`, and ALWAYS
    /// cleared under `kick_mu` before `run_in_slot` returns (`ActiveGuard`).
    active: Option<*const Slot>,
}

// SAFETY: `active` is only dereferenced while holding `VcpuState::kick_mu`, and
// `ActiveGuard` guarantees it is cleared under `kick_mu` before the backing `Arc<Slot>`
// owned by `Platform::run` can be dropped.
unsafe impl Send for VcpuKickState {}

struct VcpuInner {
    fp: FpState,
    fp_dirty_to_stub: bool,
    /// `(space, slot)` whose signal frame holds this vCPU's live FP state.
    live: Option<(SpaceId, u32)>,
}

#[derive(Default)]
struct VcpuBinding {
    /// Slot used by the most recent `run()`, keyed by space.
    last: Option<(SpaceId, Arc<Slot>)>,
    /// Every space holding a slot bound to this vCPU.
    spaces: Vec<SpaceId>,
}

struct VcpuState {
    /// True while a thread is currently inside `Platform::run` for this vCPU.
    running: AtomicBool,
    /// Atomic mirror of `kick_mu.pending` (always updated under `kick_mu` with Release)
    /// so `Platform::run` entry skips locking `kick_mu` when no kick is pre-latched.
    kick_pending: AtomicBool,
    kick_mu: Mutex<VcpuKickState>,
    /// Atomic mirror of `inner.fp_dirty_to_stub` (always updated under `inner` with Release)
    /// so hot `run()` skips locking `inner` and copying 528-byte `FpState`.
    fp_dirty: AtomicBool,
    /// Atomic mirror of `inner.live.map_or(0, |(s, _)| s.0)` (`SpaceId` starts at 1, never 0;
    /// always updated under `inner` with Release) so same-space `run()` skips locking `inner`.
    live_space: AtomicU64,
    /// Leaf lock: never acquires any other lock while held.
    inner: Mutex<VcpuInner>,
    binding: Mutex<VcpuBinding>,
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
        let mut ks = self
            .vcpu
            .kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
            inner: Mutex::new(VcpuInner {
                fp: FpState::default(),
                fp_dirty_to_stub: false,
                live: None,
            }),
            binding: Mutex::new(VcpuBinding::default()),
        }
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
pub const LIVE_STUB_EXPORT_MAGIC: [u8; 4] = *b"RVLS";
/// Current wire format version for [`LiveStubExportV1`].
pub const LIVE_STUB_EXPORT_VERSION: u16 = 1;
/// Architecture tag for Linux arm64 (`aarch64`) in [`LiveStubExportV1`].
pub const LIVE_STUB_ARCH_ARM64: u8 = 1;
/// Lifeline mode 1: MM-thread timed futex + `recvfrom(MSG_PEEK | MSG_DONTWAIT)` on `parent_sock`.
pub const LIVE_STUB_LIFELINE_SOCKET_PEEK: u8 = 1;
/// Exact number of file descriptors transferred per live arm64 stub space.
pub const LIVE_STUB_FD_COUNT: usize = 6;

const LIVE_STUB_EXPORT_HEADER_LEN: usize = 96;

/// One parked vCPU thread slot inside a live arm64 stub process.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveStubSlotV1 {
    pub index: u32,
    pub tid: i32,
}

/// Platform-owned wire metadata describing one live arm64 `SeccompTrapPlatform`
/// address space exported for Blue -> Green warden handover.
///
/// Accompanied by exactly [`LIVE_STUB_FD_COUNT`] (`6`) file descriptors sent over
/// `SCM_RIGHTS`, indexed by `*_idx` (`pidfd`, `parent_sock`, `ro_fd`, `shm_fd`,
/// `reply_fd`, `notif_fd`). Slot `pidfd`s are reopened and verified by Green.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveStubExportV1 {
    pub version: u16,
    pub arch: u8,
    pub stub_abi_digest: [u8; 32],
    pub old_space_id: u64,
    pub stub_pid: i32,
    pub stub_base: u64,
    pub mm_seq: u32,
    pub spawn_seq: u32,
    pub lifeline_mode: u8,
    pub pidfd_idx: u32,
    pub parent_sock_idx: u32,
    pub ro_fd_idx: u32,
    pub shm_fd_idx: u32,
    pub reply_fd_idx: u32,
    pub notif_fd_idx: u32,
    pub slots: Vec<LiveStubSlotV1>,
}

impl LiveStubExportV1 {
    /// Deterministically serialize this descriptor into a little-endian byte buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(LIVE_STUB_EXPORT_HEADER_LEN + self.slots.len() * 8);
        out.extend_from_slice(&LIVE_STUB_EXPORT_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.push(self.arch);
        out.push(self.lifeline_mode);
        out.extend_from_slice(&self.stub_abi_digest);
        out.extend_from_slice(&self.old_space_id.to_le_bytes());
        out.extend_from_slice(&self.stub_pid.to_le_bytes());
        out.extend_from_slice(&self.mm_seq.to_le_bytes());
        out.extend_from_slice(&self.stub_base.to_le_bytes());
        out.extend_from_slice(&self.spawn_seq.to_le_bytes());
        out.extend_from_slice(&self.pidfd_idx.to_le_bytes());
        out.extend_from_slice(&self.parent_sock_idx.to_le_bytes());
        out.extend_from_slice(&self.ro_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.shm_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.reply_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.notif_fd_idx.to_le_bytes());
        out.extend_from_slice(&(self.slots.len() as u32).to_le_bytes());
        debug_assert_eq!(out.len(), LIVE_STUB_EXPORT_HEADER_LEN);
        for slot in &self.slots {
            out.extend_from_slice(&slot.index.to_le_bytes());
            out.extend_from_slice(&slot.tid.to_le_bytes());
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
        let spawn_seq = read_u32(64);
        let pidfd_idx = read_u32(68);
        let parent_sock_idx = read_u32(72);
        let ro_fd_idx = read_u32(76);
        let shm_fd_idx = read_u32(80);
        let reply_fd_idx = read_u32(84);
        let notif_fd_idx = read_u32(88);
        let slot_count = read_u32(92) as usize;
        if slot_count == 0 || slot_count as u64 > MAX_VCPU_SLOTS || spawn_seq == 0 {
            return Err(PlatformError::InvalidArgument);
        }
        let expected_len = LIVE_STUB_EXPORT_HEADER_LEN
            .checked_add(
                slot_count
                    .checked_mul(8)
                    .ok_or(PlatformError::InvalidArgument)?,
            )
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
        Ok(Self {
            version,
            arch,
            stub_abi_digest,
            old_space_id,
            stub_pid,
            stub_base,
            mm_seq,
            spawn_seq,
            lifeline_mode,
            pidfd_idx,
            parent_sock_idx,
            ro_fd_idx,
            shm_fd_idx,
            reply_fd_idx,
            notif_fd_idx,
            slots,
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
    /// Activate this staged space on `platform` after `Commit`, registering `notif_fd`,
    /// draining any stale `KICK_SIG`, confirming MM-thread liveness, and returning its
    /// freshly allocated [`SpaceId`].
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

/// Deterministic SHA-256 digest of the sealed arm64 stub code bytes, layout constants,
/// command/state/exit opcodes, and BPF templates.
pub fn stub_abi_digest() -> [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    *DIGEST.get_or_init(|| {
        let mut h = Sha256::new();
        h.update(b"rvisor-arm64-systrap-abi-v1");
        let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
        let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
        let len = end - start;
        // SAFETY: `start..end` is immutable `.text` embedded in this binary.
        let code_slice = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
        h.update_u64(len as u64);
        h.update(code_slice);

        let (entry_off, mm_off, vcpu_off, end_off) = stub_section_offsets();
        for v in [
            entry_off,
            mm_off,
            vcpu_off,
            end_off,
            STUB_CODE_OFFSET,
            STUB_CODE_SIZE,
            MM_REQ_OFFSET,
            MM_REQ_SIZE as u64,
            SLOT_RO_OFFSET,
            SLOT_RO_STRIDE,
            RO_SIZE as u64,
            SHM_OFFSET,
            SHM_GLOBAL_SIZE as u64,
            SLOT_SHM_OFFSET,
            SLOT_SHM_STRIDE,
            SHM_SIZE as u64,
            ALTSTACKS_OFFSET,
            ALTSTACK_STRIDE,
            MAX_VCPU_SLOTS,
            STUB_REGION_SIZE,
            MM_REPLY_SIZE as u64,
            STUB_SOCK_FD as u64,
            STUB_REPLY_FD as u64,
            FD_CACHE_BASE,
            FD_CACHE_SLOTS as u64,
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
            CMD_MMAP_INSTALL,
            CMD_MMAP_FD,
            CMD_CLOSE,
            EXIT_SYSCALL,
            EXIT_FAULT,
            EXIT_SIGNAL,
            EXIT_KICKED,
            EXIT_NOTIF_SYSCALL,
            TRAP_DATA_NORMAL,
            TRAP_DATA_NEG_514,
            TRAP_DATA_ZERO_514,
            TRAP_DATA_NEG_516,
            TRAP_DATA_ZERO_516,
            KICK_SIG as u32,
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
        let (vf, vlen) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32);
        let (mf, mlen) = build_mm_bpf(0, mm_off as u32, vcpu_off as u32);
        let (nf, nlen) = build_noclone_bpf(0, vcpu_off as u32, end_off as u32);
        hash_filters(&mut h, &vf, vlen);
        hash_filters(&mut h, &mf, mlen);
        hash_filters(&mut h, &nf, nlen);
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
    ro_ino: u64,
    shm_ino: u64,
) -> Result<(), PlatformError> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .map_err(|_| PlatformError::InvalidArgument)?;
    let code_start = stub_base + STUB_CODE_OFFSET;
    let code_end = code_start + STUB_CODE_SIZE;
    let ro_start = stub_base + MM_REQ_OFFSET;
    let ro_end = ro_start + RO_SIZE as u64;
    let shm_start = stub_base + SHM_OFFSET;
    let shm_end = shm_start + SHM_SIZE as u64;

    let mut found_code = false;
    let mut found_ro = false;
    let mut found_shm = false;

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
        } else if start == ro_start && end == ro_end && perms == "r--s" && off == 0 && ino == ro_ino
        {
            found_ro = true;
        } else if start == shm_start
            && end == shm_end
            && perms == "rw-s"
            && off == 0
            && ino == shm_ino
        {
            found_shm = true;
        }
    }

    if found_code && found_ro && found_shm {
        Ok(())
    } else {
        Err(PlatformError::InvalidArgument)
    }
}

fn verify_adopted_vcpu_process(stub_pid: i32, tid: i32) -> Option<OwnedFd> {
    let pidfd = try_pidfd_open(tid)?;
    let status = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::trim)
            .and_then(|v| v.parse::<i32>().ok())
    };
    let ours =
        field("Tgid:") == Some(tid) && field("PPid:") == Some(stub_pid) && !pidfd_exited(&pidfd);
    ours.then_some(pidfd)
}

// ---------------------------------------------------------------------------
// SeccompTrapPlatform
// ---------------------------------------------------------------------------

/// White-box virtual layout of a live stub process inside `ARM64_LAYOUT.stub_reserved`.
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
    pub shm_addr: u64,
    /// Slot 0's RO `USER_NOTIF` handoff; slot `k` is at `+ k * slot_ro_stride`.
    pub slot_ro_addr: u64,
    pub slot_ro_stride: u64,
    /// Slot 0's RW `VcpuShm`; slot `k` is at `+ k * slot_shm_stride`.
    pub slot_shm_addr: u64,
    pub slot_shm_stride: u64,
    /// Top of the MM thread's RW stack (its `recvmsg` `msghdr` sits just below).
    pub mm_stack_top: u64,
}

/// White-box view of the stub vCPU thread a vCPU is bound to in one space.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VcpuSlotLayout {
    pub index: u32,
    pub tid: i32,
    pub shm_addr: u64,
    pub ro_addr: u64,
    pub altstack_lo: u64,
    pub altstack_hi: u64,
}

/// Linux arm64 (`aarch64`) `SECCOMP_RET_TRAP` execution platform implementing [`Platform`].
pub struct SeccompTrapPlatform {
    registry: Arc<BackingRegistry>,
    config: SeccompTrapConfig,
    notif_watcher: NotifWatcher,
    dying: DyingStubs,
    stub_pool: Option<StubPool>,
    next_space_id: AtomicU64,
    next_vcpu_id: AtomicU32,
    spaces: ShardedMap<SpaceId, StubProcess>,
    vcpus: ShardedMap<VcpuId, VcpuState>,
    #[cfg(test)]
    destroy_fast_count: AtomicU64,
}

impl SeccompTrapPlatform {
    /// Create a new arm64 [`SeccompTrapPlatform`] with the global
    /// [`BackingRegistry`] and default [`SeccompTrapConfig`] (adaptive, `spin_ns = 50_000`).
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), SeccompTrapConfig::default())
    }

    /// Create a new arm64 [`SeccompTrapPlatform`] with a custom [`SeccompTrapConfig`].
    pub fn with_config(config: SeccompTrapConfig) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), config)
    }

    /// Create a new arm64 [`SeccompTrapPlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(registry, SeccompTrapConfig::default())
    }

    /// Create a new arm64 [`SeccompTrapPlatform`] using a specific
    /// [`BackingRegistry`] and [`SeccompTrapConfig`].
    pub fn with_registry_and_config(
        registry: Arc<BackingRegistry>,
        config: SeccompTrapConfig,
    ) -> Result<Self, PlatformError> {
        // Guest 4 KiB `ARM64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != ARM64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        // Warm up sealed stub code memfd, raw-cloned spawner, and NotifWatcher up front.
        let _ = stub_code_memfd()?;
        let _ = global_spawner()?;
        let notif_watcher = NotifWatcher::start()?;

        let mut config = config;
        config.stub_pool_size = config
            .stub_pool_size
            .min(SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        let stub_pool = StubPool::new(config.stub_pool_size, config, notif_watcher.shared());

        Ok(Self {
            registry,
            config,
            notif_watcher,
            dying: DyingStubs::default(),
            stub_pool,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: ShardedMap::new(),
            vcpus: ShardedMap::new(),
            #[cfg(test)]
            destroy_fast_count: AtomicU64::new(0),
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
            shm_addr: stub.stub_base + SHM_OFFSET,
            slot_ro_addr: stub.stub_base + SLOT_RO_OFFSET,
            slot_ro_stride: SLOT_RO_STRIDE,
            slot_shm_addr: stub.stub_base + SLOT_SHM_OFFSET,
            slot_shm_stride: SLOT_SHM_STRIDE,
            mm_stack_top: stub.stub_base + STUB_MM_STACK_TOP,
        })
    }

    /// Return the stub vCPU thread `vcpu` is bound to in `space` (after its first `run`).
    #[doc(hidden)]
    pub fn debug_vcpu_slot(&self, space: SpaceId, vcpu: VcpuId) -> Option<VcpuSlotLayout> {
        let stub = self.get_space(space).ok()?;
        let index = *stub
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .get(&vcpu)?;
        let slot = stub.slot_at(index)?;
        let altstack_lo =
            stub.stub_base + ALTSTACKS_OFFSET + (index as u64) * ALTSTACK_STRIDE + ALTSTACK_GUARD;
        Some(VcpuSlotLayout {
            index,
            tid: slot.tid,
            shm_addr: stub.stub_base + SLOT_SHM_OFFSET + (index as u64) * SLOT_SHM_STRIDE,
            ro_addr: stub.stub_base + SLOT_RO_OFFSET + (index as u64) * SLOT_RO_STRIDE,
            altstack_lo,
            altstack_hi: altstack_lo + ALTSTACK_SIZE,
        })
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

    /// Export a live address space from Blue for Blue -> Green warden handover.
    ///
    /// Fences the space (`map`/`protect`/`unmap`/`run`/`bind_slot`/`get_fp_state`/
    /// `destroy_address_space` and cross-space FP pulls from this space return `EBUSY`),
    /// unregisters `notif_fd` from Blue's `NotifWatcher`, adopts any pending slot 0,
    /// evicts the stub backing-fd cache via `CMD_CLOSE`, verifies every live slot is
    /// parked with even `run_gen`, and duplicates the 6 stub descriptors (`pidfd`,
    /// `parent_sock`, `ro_fd`, `shm_fd`, `reply_fd`, `notif_fd`) while keeping Blue's
    /// originals alive so [`Self::abort_space_handoff`] can roll back cleanly.
    ///
    /// If export fails after `notif_fd` has been unregistered and rollback fails to
    /// re-register `notif_fd`, the space stays fenced (`EBUSY`) so Blue cannot resume
    /// with broken `USER_NOTIF`; the caller should retry [`Self::abort_space_handoff`]
    /// (not [`Self::commit_space_handoff`]).
    pub fn export_space_live(
        &self,
        space: SpaceId,
    ) -> Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.lifeline_ns == 0 || stub.pidfd.is_none() || stub.notif_fd.is_none() {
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

        let mut notif_unregistered = false;

        let res: Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> = (|| {
            let mut mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Adopt pending slot 0 so Green always sees `slot0_pending == false`.
            if mm.slot0_pending {
                mm.slot0_pending = false;
                stub.adopt_kicked_locked(SLOT0_SPAWN_SEQ, 0, false)?;
                let mut table = stub
                    .slots
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                debug_assert!(table.slots.len() == 1);
                table.free.push(0);
            }

            // Verify every live slot is parked (`try_lock`, even `run_gen`, alive) BEFORE
            // unregistering `notif_fd` or evicting `fd_cache`. Because `handover_state` is
            // already `Exporting` (`!= Idle`), no concurrent `run()`, `bind_slot()`, or
            // `CMD_GET_FP` can enter any slot after these checks pass.
            let slots_snapshot = stub.all_slots();
            let mut exported_slots = Vec::with_capacity(slots_snapshot.len());
            for slot in &slots_snapshot {
                let _run_guard = match slot.run.try_lock() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                    }
                };
                let run_gen = stub.slot_run_gen(slot.index).load(Ordering::Acquire);
                if (run_gen & 1) != 0 {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                if slot.exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                exported_slots.push(LiveStubSlotV1 {
                    index: slot.index,
                    tid: slot.tid,
                });
            }

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Unregister notif_fd from Blue's watcher only after slot/liveness checks pass.
            stub.unregister_notif();
            notif_unregistered = true;

            // Evict every occupied entry in the stub fd cache so Green starts clean.
            for i in 0..FD_CACHE_SLOTS {
                if mm.fd_cache[i].take().is_some() {
                    stub.rpc_mm_prepare_locked(
                        &mm,
                        CMD_CLOSE,
                        [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                    );
                    stub.rpc_mm_submit_locked(&mut mm)?;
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
            let notif_raw = stub
                .notif_fd
                .as_ref()
                .ok_or(PlatformError::Unsupported)?
                .as_raw_fd();

            let fds = vec![
                dup_cloexec_std(pidfd_raw)?,
                dup_cloexec_std(stub.parent_sock.as_raw_fd())?,
                dup_cloexec_std(stub._ro_fd.as_raw_fd())?,
                dup_cloexec_std(stub._shm_fd.as_raw_fd())?,
                dup_cloexec_std(stub._reply_fd.as_raw_fd())?,
                dup_cloexec_std(notif_raw)?,
            ];

            let export = LiveStubExportV1 {
                version: LIVE_STUB_EXPORT_VERSION,
                arch: LIVE_STUB_ARCH_ARM64,
                stub_abi_digest: stub_abi_digest(),
                old_space_id: space.0,
                stub_pid: stub.pid,
                stub_base: stub.stub_base,
                mm_seq: mm.mm_seq,
                spawn_seq: mm.spawn_seq,
                lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
                pidfd_idx: 0,
                parent_sock_idx: 1,
                ro_fd_idx: 2,
                shm_fd_idx: 3,
                reply_fd_idx: 4,
                notif_fd_idx: 5,
                slots: exported_slots,
            };
            Ok((export, fds))
        })(
        );

        if res.is_ok() {
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
        } else if !notif_unregistered {
            stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
        } else if let Some(ref notif_fd) = stub.notif_fd
            && let Ok(token) = stub
                .notif_watcher
                .register(Arc::clone(notif_fd), Arc::downgrade(&stub))
        {
            stub.notif_token.store(token, Ordering::Release);
            stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
        } else {
            // Rollback failed to re-register `notif_fd`: keep the space Fenced rather than
            // returning to `Idle` with `NOTIF_TOKEN_NONE`.
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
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
        // Always clear any vCPU bindings/live-FP pointers referring to `space`, even if
        // a concurrent `destroy_address_space` removed the map entry after `HANDOVER_COMMITTED`.
        let bound: Vec<VcpuId> = stub
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .keys()
            .copied()
            .collect();
        for vcpu in bound {
            let Ok(state) = self.get_vcpu(vcpu) else {
                continue;
            };
            {
                let mut vi = state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if vi.live.is_some_and(|(s, _)| s == space) {
                    vi.live = None;
                    state.live_space.store(0, Ordering::Release);
                }
            }
            let mut binding = state
                .binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            binding.spaces.retain(|&s| s != space);
            if binding.last.as_ref().is_some_and(|(s, _)| *s == space) {
                binding.last = None;
            }
        }
        drop(removed);
        Ok(())
    }

    /// Roll back a fenced live handover on Blue before `Commit`: re-register `notif_fd`
    /// with Blue's `NotifWatcher` and clear the fence so Blue can resume running `space`.
    pub fn abort_space_handoff(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_FENCED,
                HANDOVER_ABORTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        let Some(ref notif_fd) = stub.notif_fd else {
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
            return Err(PlatformError::InvalidArgument);
        };
        match stub
            .notif_watcher
            .register(Arc::clone(notif_fd), Arc::downgrade(&stub))
        {
            Ok(token) => {
                stub.notif_token.store(token, Ordering::Release);
                stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                stub.handover_state
                    .store(HANDOVER_FENCED, Ordering::Release);
                Err(e)
            }
        }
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
            || export.arch != LIVE_STUB_ARCH_ARM64
            || export.lifeline_mode != LIVE_STUB_LIFELINE_SOCKET_PEEK
            || export.stub_abi_digest != stub_abi_digest()
            || export.stub_pid <= 0
            || export.spawn_seq == 0
            || export.slots.is_empty()
            || export.slots.len() as u64 > MAX_VCPU_SLOTS
        {
            return Err(PlatformError::InvalidArgument);
        }
        if !ARM64_LAYOUT
            .stub_reserved
            .contains_range(export.stub_base, STUB_REGION_SIZE)
            || !(export.stub_base - STUB_RESERVED_START).is_multiple_of(STUB_BASE_STEP)
        {
            return Err(PlatformError::InvalidAddress);
        }
        if fds.len() != LIVE_STUB_FD_COUNT {
            return Err(PlatformError::InvalidArgument);
        }

        let indices = [
            export.pidfd_idx,
            export.parent_sock_idx,
            export.ro_fd_idx,
            export.shm_fd_idx,
            export.reply_fd_idx,
            export.notif_fd_idx,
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
        let ro_fd = slots_fd[export.ro_fd_idx as usize].take().unwrap();
        let shm_fd = slots_fd[export.shm_fd_idx as usize].take().unwrap();
        let reply_fd = slots_fd[export.reply_fd_idx as usize].take().unwrap();
        let notif_fd = slots_fd[export.notif_fd_idx as usize].take().unwrap();

        // 1. Validate pidfd identity and liveness.
        if parse_pidfd_pid(pidfd.as_raw_fd())? != export.stub_pid {
            return Err(PlatformError::InvalidArgument);
        }
        if pidfd_exited(&pidfd) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        // 2. Validate socket and seccomp user-notif fd types.
        verify_socket_fd(parent_sock.as_raw_fd())?;
        let notif_link = std::fs::read_link(format!("/proc/self/fd/{}", notif_fd.as_raw_fd()))
            .map_err(|_| PlatformError::InvalidArgument)?;
        if notif_link.to_string_lossy() != "anon_inode:seccomp notify" {
            return Err(PlatformError::InvalidArgument);
        }

        // 3. Validate memfd sizes, types, and exact `/proc/<stub_pid>/maps` inodes/offsets.
        let ro_ino = stat_regular_fd(ro_fd.as_raw_fd(), RO_SIZE)?;
        let shm_ino = stat_regular_fd(shm_fd.as_raw_fd(), SHM_SIZE)?;
        let _reply_ino = stat_regular_fd(reply_fd.as_raw_fd(), MM_REPLY_SIZE)?;
        verify_stub_proc_maps(export.stub_pid, export.stub_base, ro_ino, shm_ino)?;

        // 4. Map reply, RO, and SHM memfds RW (`MAP_SHARED`).
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        // SAFETY: `ro_fd` was verified to be a regular file of exact size `RO_SIZE`.
        let ro_raw = unsafe {
            sys::mmap(
                0,
                RO_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                ro_fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;

        // SAFETY: `shm_fd` was verified to be a regular file of exact size `SHM_SIZE`.
        let shm_raw = match unsafe {
            sys::mmap(
                0,
                SHM_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                shm_fd.as_raw_fd(),
                0,
            )
        } {
            Ok(ptr) => ptr,
            Err(e) => {
                // SAFETY: Clean up `ro_raw` on partial failure.
                unsafe {
                    let _ = sys::munmap(ro_raw, RO_SIZE);
                }
                return Err(errno_to_platform_error(e));
            }
        };

        let unmap_both = || {
            // SAFETY: Both mappings were created above and are not yet owned by `StubProcess`.
            unsafe {
                let _ = sys::munmap(shm_raw, SHM_SIZE);
                let _ = sys::munmap(ro_raw, RO_SIZE);
            }
        };

        // 5. Cross-check shared-memory and stub-RO headers using raw volatile/atomic reads.
        let mm_req_ptr = ro_raw as *const MmReqPage;
        let shm_ptr = shm_raw as *const ShmControl;
        // SAFETY: Both pointers are page-aligned live mappings of `RO_SIZE`/`SHM_SIZE`.
        let (shm_stub_base, ro_mm_seq, ro_spawn_seq, ro_stub_pid, ro_life_sec, ro_life_nsec) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*shm_ptr).hdr.stub_base),
                raw_atomic(&raw const (*mm_req_ptr).mm_seq).load(Ordering::Acquire),
                raw_atomic(&raw const (*mm_req_ptr).spawn_seq).load(Ordering::Acquire),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).stub_pid),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_sec),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_nsec),
            )
        };
        if shm_stub_base != export.stub_base
            || ro_mm_seq != export.mm_seq
            || ro_spawn_seq != export.spawn_seq
            || ro_stub_pid != export.stub_pid as u32
            || ro_life_sec < 0
            || !(0..1_000_000_000).contains(&ro_life_nsec)
            || (ro_life_sec == 0 && ro_life_nsec == 0)
        {
            unmap_both();
            return Err(PlatformError::InvalidArgument);
        }

        // 6. Reopen and verify every slot's `pidfd` and check even `SlotRo.run_gen`.
        let mut adopted_slots = Vec::with_capacity(export.slots.len());
        let mut seen_tids = Vec::with_capacity(export.slots.len());
        for (expected_idx, slot_desc) in export.slots.iter().enumerate() {
            if slot_desc.index != expected_idx as u32
                || slot_desc.tid <= 0
                || seen_tids.contains(&slot_desc.tid)
            {
                unmap_both();
                return Err(PlatformError::InvalidArgument);
            }
            seen_tids.push(slot_desc.tid);
            let Some(slot_pidfd) = verify_adopted_vcpu_process(export.stub_pid, slot_desc.tid)
            else {
                unmap_both();
                return Err(PlatformError::InvalidArgument);
            };
            let slot_ro_ptr = (ro_raw as *const u8)
                .wrapping_add(MM_REQ_SIZE + (slot_desc.index as usize) * SLOT_RO_STRIDE as usize)
                .cast::<SlotRo>();
            // SAFETY: `slot_desc.index < MAX_VCPU_SLOTS` lies within `ro_raw..+RO_SIZE`.
            let run_gen = unsafe { raw_atomic_u64(&raw const (*slot_ro_ptr).run_gen) }
                .load(Ordering::Acquire);
            if (run_gen & 1) != 0 {
                unmap_both();
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            adopted_slots.push(Arc::new(Slot {
                index: slot_desc.index,
                tid: slot_desc.tid,
                pidfd: slot_pidfd,
                kicked_at: AtomicU64::new(0),
                run: Mutex::new(SlotRun {
                    fp_owner: None,
                    run_gen,
                }),
                notif_mu: Mutex::new(()),
                backoff: SpinBackoff::default(),
            }));
        }

        // 7. Re-check stub liveness AFTER reopening all slot pidfds (prevents PID-recycling race).
        if pidfd_exited(&pidfd) {
            unmap_both();
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let imported_lifeline_ns = (ro_life_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ro_life_nsec as u64);
        let free_slots: Vec<u32> = (0..adopted_slots.len() as u32).collect();

        let stub = StubProcess {
            pid: export.stub_pid,
            stub_base: export.stub_base,
            is_child: false,
            // Staged: dropping before `activate` MUST NOT kill Blue's live stub.
            handover_state: AtomicU8::new(HANDOVER_STAGED),
            lifeline_ns: imported_lifeline_ns,
            pidfd: Some(pidfd),
            reap_lock: Mutex::new(false),
            slot0_unadopted: AtomicBool::new(false),
            notif_watcher: self.notif_watcher.shared(),
            notif_token: AtomicU64::new(NOTIF_TOKEN_NONE),
            notif_fd: Some(Arc::new(notif_fd)),
            spin_ticks: spin_ns_to_ticks(self.config.spin_ns),
            spin_adaptive: self.config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            _ro_fd: ro_fd,
            ro_ptr: ro_raw as *mut u8,
            _shm_fd: shm_fd,
            shm_ptr: shm_raw as *mut u8,
            mm_reply,
            _reply_fd: reply_fd,
            mm_lock: Mutex::new(MmInner {
                mm_seq: export.mm_seq,
                spawn_seq: export.spawn_seq,
                slot0_pending: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
            }),
            slots: Mutex::new(SlotTable {
                slots: adopted_slots,
                by_vcpu: HashMap::new(),
                free: free_slots,
            }),
        };

        Ok(StagedLiveSpace { stub })
    }

    /// Activate a [`StagedLiveSpace`] on Green after `Commit`.
    ///
    /// Takes teardown ownership, updates stub-RO spin/lifeline config from Green,
    /// registers `notif_fd` with Green's `NotifWatcher`, drains any stale `KICK_SIG`
    /// on every slot, issues a lightweight no-op MM RPC (`mprotect(0, 0, 0)`) to verify
    /// lock-step MM-thread liveness, and publishes a fresh [`SpaceId`].
    pub fn activate_live_space(
        &self,
        mut staged: StagedLiveSpace,
    ) -> Result<SpaceId, PlatformError> {
        drop(self.dying.sweep(None));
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

        // Apply Green's spin/lifeline settings to stub-RO `MmReqPage`.
        // Order the two volatile stores with a Release fence so the non-zero field lands first.
        // Because `OFF_MM_LIFELINE_TS` (0x48) is 8-byte rather than 16-byte aligned, the stub's
        // `ldp` is not single-copy atomic across both words; the `CMD_MPROTECT(0, 0, 0)` liveness
        // RPC issued right below immediately wakes the MM thread so its next sleep always reads
        // the settled pair.
        let req = stub.mm_req();
        let (life_sec, life_nsec) = ns_to_timespec(stub.lifeline_ns);
        // SAFETY: Green is now the sole writer of `MmReqPage` after `Commit`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*req).spin_ticks, stub.spin_ticks);
            if life_sec > 0 {
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_sec, life_sec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_nsec, life_nsec);
            } else {
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_nsec, life_nsec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_sec, life_sec);
            }
            raw_atomic(&raw const (*req).mm_spin_hint)
                .store(u32::from(!stub.spin_adaptive), Ordering::Relaxed);
        }

        let notif_fd = stub
            .notif_fd
            .as_ref()
            .ok_or(PlatformError::InvalidArgument)?;
        let token = self
            .notif_watcher
            .shared()
            .register(Arc::clone(notif_fd), Arc::downgrade(&stub))?;
        stub.notif_token.store(token, Ordering::Release);

        // Drain any stale `KICK_SIG (64)` left over from Blue on every slot.
        for slot in stub.all_slots() {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stub.rpc_drain_kick_locked(slot.index, &mut run)?;
        }

        // Confirm MM thread is live and in lock-step with `mm_seq` via a zero-length mprotect.
        {
            let mut mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stub.rpc_mprotect_locked(&mut mm, 0, 0, 0)?;
        }

        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces.insert(id, id.0 as usize, stub);
        Ok(id)
    }
}

impl Drop for SeccompTrapPlatform {
    fn drop(&mut self) {
        // Stop and join the refill thread and reap all pooled stubs first so no new
        // stub is spawned while live and dying spaces are torn down.
        drop(self.stub_pool.take());
        // Kill and synchronously reap all remaining non-handed-off stub processes before
        // joining `NotifWatcher`.
        let remaining = self.spaces.drain_values();
        for stub in remaining {
            stub.unregister_notif();
            if !stub.skips_teardown() {
                stub.terminate_and_reap();
            }
        }
        drop(self.dying.take_all());
        self.notif_watcher.shutdown_and_join();
    }
}

impl Platform for SeccompTrapPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: true,
            vcpu_thread_movable: true,
            fp_state: DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        drop(self.dying.sweep(None));
        let stub = if let Some(pooled) = self.stub_pool.as_ref().and_then(StubPool::take) {
            pooled.kick_slot0();
            pooled
        } else {
            StubProcess::spawn(self.config, self.notif_watcher.shared(), true)?
        };
        let stub = Arc::new(stub);
        if let Err(e) = stub.register_notif() {
            stub.terminate_and_reap();
            return Err(e);
        }
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces.insert(id, id.0 as usize, stub);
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
                return match cur {
                    HANDOVER_EXPORTING | HANDOVER_FENCED | HANDOVER_ABORTING => {
                        Err(PlatformError::Backend(Errno::EBUSY.raw()))
                    }
                    HANDOVER_COMMITTED | HANDOVER_STAGED => {
                        let _ = self.spaces.remove(space, space.0 as usize);
                        Ok(())
                    }
                    _ => Err(PlatformError::InvalidArgument),
                };
            }
        }
        let Some(stub) = self.spaces.remove(space, space.0 as usize) else {
            return Err(PlatformError::InvalidArgument);
        };

        // Pull every vCPU's live FP state out of this stub's signal frames before killing.
        // Skip once the stub is dead/reaped; otherwise `rpc_get_fp_locked` enforces
        // `INTERNAL_RPC_TIMEOUT_NS` so a hostile guest can never wedge teardown.
        for slot in stub.all_slots() {
            let saved = {
                let mut run = lock_or_kill(&slot.run, &stub);
                let owner = run.fp_owner.take();
                let can_pull = owner.is_some()
                    && stub.global_state().load(Ordering::Acquire) != STATE_STUB_DEAD
                    && !stub.poll_stub_exited();
                let fp = if can_pull {
                    stub.rpc_get_fp_locked(slot.index, &mut run).ok()
                } else {
                    None
                };
                owner.zip(fp)
            };
            if let Some((vcpu_id, fp)) = saved
                && let Ok(vcpu) = self.get_vcpu(vcpu_id)
            {
                let mut vi = vcpu
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if vi.live == Some((space, slot.index)) {
                    if !vi.fp_dirty_to_stub {
                        vi.fp = fp;
                    }
                    vi.live = None;
                    vcpu.live_space.store(0, Ordering::Release);
                }
            }
        }

        // Unregister `notif_token` BEFORE killing the stub process so orderly teardown
        // doesn't generate spurious `EPOLLHUP` wakeups on `NotifWatcher`.
        stub.unregister_notif();

        let bound: Vec<VcpuId> = stub
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .keys()
            .copied()
            .collect();
        for vcpu in bound {
            let Ok(state) = self.get_vcpu(vcpu) else {
                continue;
            };
            let mut binding = state
                .binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            binding.spaces.retain(|&s| s != space);
            if binding.last.as_ref().is_some_and(|(s, _)| *s == space) {
                binding.last = None;
            }
        }

        // Fast path: if no concurrent `run()` still holds `stub` and slot 0 is not still
        // being cloned, kill the vCPU processes, synchronously unmap all guest memory
        // (flushing TLBs across all CPUs), wait until the vCPU processes have exited, send
        // `SIGKILL` to the stub, and leave `wait4` reaping to a later sweep. Otherwise fall
        // back to synchronous reap.
        match Arc::try_unwrap(stub) {
            Ok(stub) if stub.revoke_guest_memory_and_kill() => {
                #[cfg(test)]
                self.destroy_fast_count.fetch_add(1, Ordering::Relaxed);
                drop(self.dying.sweep(Some(stub)));
            }
            Ok(stub) => drop(stub),
            Err(stub) => stub.terminate_and_reap(),
        }
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let vcpu = Arc::new(VcpuState::new());
        if cfg.id.0 != 0 {
            if !self.vcpus.insert_if_absent(cfg.id, cfg.id.0 as usize, vcpu) {
                return Err(PlatformError::InvalidArgument);
            }
            return Ok(cfg.id);
        }
        loop {
            let cand = VcpuId(self.next_vcpu_id.fetch_add(1, Ordering::Relaxed));
            if cand.0 != 0
                && self
                    .vcpus
                    .insert_if_absent(cand, cand.0 as usize, Arc::clone(&vcpu))
            {
                return Ok(cand);
            }
        }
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
            let mut ks = state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        // Keep `resolved._fd_guard` alive across `sendmsg(SCM_RIGHTS)` and the stub `mmap` RPC.
        // A device descriptor never enters the fd cache: it is passed, mapped and closed.
        let (resolved, region) = match src {
            MapSource::Extents(run) => (
                resolve_map_source(&self.registry, &ARM64_LAYOUT, at, src)?,
                Some(run.region),
            ),
            MapSource::Device(dev) => (
                resolve_device_range(&self.registry, &ARM64_LAYOUT, at, dev)?,
                None,
            ),
        };
        let linux_prot = prot_to_linux(prot) as u64;
        let linux_flags = resolved.flags as u64;

        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        let res = stub.rpc_mmap_locked(
            &mut mm,
            StubMmapArgs {
                addr: at.start,
                len: at.len,
                prot: linux_prot,
                flags: linux_flags,
                fd: resolved.fd,
                offset: resolved.file_offset,
            },
            region.zip(resolved._fd_guard.as_ref()),
        );
        drop(resolved);
        res
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        stub.rpc_mprotect_locked(&mut mm, at.start, at.len, prot_to_linux(prot) as u64)
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        stub.rpc_munmap_locked(&mut mm, at.start, at.len)
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }

        // 1. Mark vCPU running & consume pre-latched kick BEFORE blocking on `slot.run`
        //    (without publishing `active` yet, preventing cross-vCPU spurious kicks).
        if vcpu_state.running.swap(true, Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        let _running_guard = RunningGuard(&vcpu_state);
        if vcpu_state.kick_pending.load(Ordering::Acquire) {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
        }

        // 2. Pre-validate guest registers BEFORE touching the stub:
        //    - Reject invalid/privileged `PSTATE` without killing the stub.
        if validate_user_pstate(regs.pt.pstate).is_err() {
            return Err(PlatformError::InvalidArgument);
        }
        //    - Reject PCs inside Rule H2 `stub_reserved` (including TBI0-tagged pointers
        //      whose untagged VA targets `stub_reserved`), while still allowing TBI0-tagged
        //      guest PCs (e.g. `0x0100_0000_0040_0000`) to run and trap normally.
        let pc = regs.pt.pc;
        let untagged_pc = pc & 0x00FF_FFFF_FFFF_FFFF;
        if (pc & (1u64 << 55)) == 0 && ARM64_LAYOUT.stub_reserved.contains(untagged_pc) {
            return Ok(Exit::Fault {
                addr: pc,
                access: Access::EXEC,
            });
        }

        // 3. Pull `vcpu`'s live FP state from any previous space BEFORE acquiring this
        //    space's slot so two `slot.run` locks are never held simultaneously (B6).
        self.pull_fp_from_other_space(vcpu, &vcpu_state, space)?;

        // 4. Execute on `vcpu`'s own stub thread in `space`.
        let slot = self.slot_for(vcpu, &vcpu_state, space, &stub)?;
        self.run_in_slot(vcpu, &vcpu_state, space, &stub, &slot, regs)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = DEFAULT_FP_LAYOUT.size as usize;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let (live, dirty, cached_fp) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.live, vi.fp_dirty_to_stub, vi.fp)
        };

        let fp = if let Some((space_id, index)) = live
            && !dirty
            && let Ok(stub) = self.get_space(space_id)
            && let Some(slot) = stub.slot_at(index)
        {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if run.fp_owner == Some(vcpu) {
                let live_fp = stub.rpc_get_fp_locked(index, &mut run)?;
                let mut vi = vcpu_state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !vi.fp_dirty_to_stub {
                    vi.fp = live_fp;
                }
                vi.fp
            } else {
                vcpu_state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .fp
            }
        } else {
            cached_fp
        };

        out[..sz].copy_from_slice(&fp.to_le_bytes());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let sz = DEFAULT_FP_LAYOUT.size as usize;
        if data.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let fp_arr: &[u8; FpState::SIZE] = data[..sz]
            .try_into()
            .map_err(|_| PlatformError::InvalidArgument)?;
        let mut fp = FpState::from_le_bytes(fp_arr);
        fp._reserved = [0; 2];

        let mut vi = vcpu_state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vi.fp = fp;
        vi.fp_dirty_to_stub = true;
        vcpu_state.fp_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        // Hold `kick_mu` across the pidfd-directed `KICK_SIG`
        // so `run()` exit + `rpc_drain_kick_locked()` can never run before `KICK_SIG` is enqueued,
        // and the slot pidfd can never signal a recycled tid.
        let mut ks = vcpu_state
            .kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ks.pending {
            return Ok(());
        }
        ks.pending = true;
        vcpu_state.kick_pending.store(true, Ordering::Release);
        if let Some(slot_ptr) = ks.active {
            // SAFETY: Holding `kick_mu` guarantees `run_in_slot` cannot return and drop
            // the `Arc<Slot>` backing `slot_ptr` until we release `kick_mu`.
            let slot = unsafe { &*slot_ptr };
            let _ = slot.kicked_at.compare_exchange(
                0,
                monotonic_nanos().max(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            match slot.signal(KICK_SIG) {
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
    /// Drop `vcpu`'s FP state and return every slot it holds across spaces to its free list.
    /// Shared by `destroy_vcpu` and `reset_vcpu`.
    fn release_vcpu(&self, vcpu: VcpuId, state: &VcpuState) {
        {
            let mut vi = state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vi.fp = FpState::default();
            vi.fp_dirty_to_stub = false;
            vi.live = None;
            state.fp_dirty.store(false, Ordering::Release);
            state.live_space.store(0, Ordering::Release);
        }
        let spaces = core::mem::take(
            &mut *state
                .binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .spaces;
        for space in spaces {
            let Ok(stub) = self.get_space(space) else {
                continue;
            };
            if let Some(slot) = stub.unbind_slot(vcpu) {
                let mut run = slot
                    .run
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if run.fp_owner == Some(vcpu) {
                    run.fp_owner = None;
                }
            }
        }
    }

    /// Return `vcpu`'s slot in `space`, hitting the per-vCPU cache on the hot path.
    fn slot_for(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
    ) -> Result<Arc<Slot>, PlatformError> {
        let mut binding = vcpu_state
            .binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_space, ref slot)) = binding.last
            && cached_space == space
        {
            return Ok(Arc::clone(slot));
        }
        let slot = stub.bind_slot(vcpu)?;
        if !binding.spaces.contains(&space) {
            binding.spaces.push(space);
        }
        binding.last = Some((space, Arc::clone(&slot)));
        Ok(slot)
    }

    /// Pull `vcpu`'s live FP state out of a different space BEFORE acquiring the target
    /// space's slot, eliminating AB-BA deadlocks during concurrent A<->B migrations (B6).
    #[inline]
    fn pull_fp_from_other_space(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        let live_space = vcpu_state.live_space.load(Ordering::Acquire);
        if live_space == 0
            || live_space == target_space.0
            || vcpu_state.fp_dirty.load(Ordering::Acquire)
        {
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
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.fp_dirty_to_stub, vi.live)
        };
        if dirty {
            return Ok(());
        }
        let Some((other_space, index)) = live else {
            return Ok(());
        };
        if other_space == target_space {
            return Ok(());
        }
        let Ok(other_stub) = self.get_space(other_space) else {
            return Ok(());
        };
        let Some(slot) = other_stub.slot_at(index) else {
            return Ok(());
        };

        let pulled_opt = {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if other_stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if run.fp_owner == Some(vcpu) {
                let pulled = other_stub.rpc_get_fp_locked(index, &mut run)?;
                run.fp_owner = None;
                Some(pulled)
            } else {
                None
            }
        };

        if let Some(pulled) = pulled_opt {
            let mut vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if vi.live == Some((other_space, index)) {
                if !vi.fp_dirty_to_stub {
                    vi.fp = pulled;
                }
                vi.live = None;
                vcpu_state.live_space.store(0, Ordering::Release);
            }
        }
        Ok(())
    }

    fn run_in_slot(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &Arc<StubProcess>,
        slot: &Arc<Slot>,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let mut run = slot
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }

        // Hot path: same vCPU, same slot, FP untouched by warden -> zero syscalls,
        // zero `vcpu_state.inner` lock, zero 528-byte `FpState` copy!
        // On the cold path, re-check pending kick under `kick_mu` before issuing an FP RPC (M1).
        if run.fp_owner != Some(vcpu) || vcpu_state.fp_dirty.load(Ordering::Acquire) {
            {
                let mut ks = vcpu_state
                    .kick_mu
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if ks.pending {
                    ks.pending = false;
                    vcpu_state.kick_pending.store(false, Ordering::Release);
                    return Ok(Exit::Kicked);
                }
            }
            self.sync_fp_on_slot_slow(vcpu, vcpu_state, space, stub, slot.index, &mut run)?;
        }

        // Publish `active` ONLY now that we own `slot.run` and are entering the stub;
        // re-check `pending` atomically under `kick_mu` so no kick during slot bind/FP sync is lost.
        {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
            slot.kicked_at.store(0, Ordering::Release);
            ks.active = Some(core::ptr::from_ref(slot.as_ref()));
        }
        let mut active_guard = ActiveGuard::new(vcpu_state);

        // Publish odd `run_gen` in the slot's stub-RO `SlotRo` before `CMD_RESUME`.
        // `notif_mu` is NOT needed here: the vCPU thread is parked in `cmd_loop` (not in
        // `seccomp_do_user_notification`), and the previous `run()` already synchronized
        // `notif_mu` on exit, so any stale `NotifWatcher` event fails `NOTIF_ID_VALID`.
        let mut odd_gen = run.run_gen.wrapping_add(1);
        if (odd_gen & 1) == 0 {
            odd_gen = odd_gen.wrapping_add(1);
        }
        stub.slot_run_gen(slot.index)
            .store(odd_gen, Ordering::Release);

        let hdr = stub.slot_hdr(slot.index);
        stub.write_resume_cmd(slot.index, regs);
        stub.signal_cmd_to_stub(slot.index, Some(slot));
        let wait_res = stub.wait_for_state_inner(hdr, STATE_STUB_EXIT, None, Some(slot));
        if stub.spin_adaptive {
            slot.backoff.done();
        }
        slot.kicked_at.store(0, Ordering::Release);

        // Transition `run_gen` to even under `notif_mu` so `NotifWatcher` cannot send a late
        // `KICK_SIG (64)` after we exit, and snapshot whether `NotifWatcher` fired for `odd_gen`.
        let (notif_fired, notif_x0, notif_pc) = {
            let _ng = slot
                .notif_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let next_even = odd_gen.wrapping_add(1);
            stub.slot_run_gen(slot.index)
                .store(next_even, Ordering::Release);
            run.run_gen = next_even;
            let fired = stub.slot_notif_gen(slot.index).load(Ordering::Acquire) == odd_gen;
            if fired {
                let ro = stub.slot_ro(slot.index);
                // SAFETY: `NotifWatcher` wrote `notif_x0`/`notif_pc` before Release-storing
                // `notif_gen = odd_gen`, and we hold `notif_mu`.
                unsafe {
                    (
                        true,
                        core::ptr::read_volatile(&raw const (*ro).notif_x0),
                        core::ptr::read_volatile(&raw const (*ro).notif_pc),
                    )
                }
            } else {
                (false, 0, 0)
            }
        };

        let mut exit_kind_opt: Option<u32> = None;
        let result = match wait_res {
            Ok(()) => {
                let st = stub.read_exit_meta(slot.index);
                exit_kind_opt = Some(st.exit_kind);
                match st.exit_kind {
                    EXIT_SYSCALL => {
                        if st.signo == SIGSYS
                            && st.code == SYS_SECCOMP
                            && st.arch == AUDIT_ARCH_AARCH64
                        {
                            // Restore exact `x0` for sign-/zero-extended `-514` (`-ERESTARTNOHAND`)
                            // and `-516` (`-ERESTART_RESTARTBLOCK`) clobbered to `-EINTR` by Linux
                            // arm64 `do_signal()` on the fast `SECCOMP_RET_TRAP | tag` path.
                            let x0_override = match st.errno as u32 {
                                TRAP_DATA_NORMAL => Some(None),
                                TRAP_DATA_NEG_514 => Some(Some((-514i64) as u64)),
                                TRAP_DATA_ZERO_514 => Some(Some(0x0000_0000_FFFF_FDFE)),
                                TRAP_DATA_NEG_516 => Some(Some((-516i64) as u64)),
                                TRAP_DATA_ZERO_516 => Some(Some(0x0000_0000_FFFF_FDFC)),
                                _ => None,
                            };
                            if let Some(override_x0) = x0_override {
                                stub.read_exit_regs_into(slot.index, regs);
                                if let Some(x0) = override_x0 {
                                    regs.pt.x[0] = x0;
                                }
                                // Always use `si_call_addr` (captured before arm64 `do_signal()`
                                // rewinds `pc -= 4` on `-ERESTARTSYS`/`-ERESTARTNOINTR`).
                                regs.pt.pc = st.addr;
                                regs.save_orig_x0();
                                Ok(Exit::Syscall)
                            } else {
                                // Forged `sig_errno` tag in RW SHM; kill stub fail-closed.
                                stub.terminate_and_reap();
                                Err(PlatformError::Backend(Errno::EIO.raw()))
                            }
                        } else {
                            // Forged `EXIT_SYSCALL` in RW SHM; kill stub fail-closed.
                            stub.terminate_and_reap();
                            Err(PlatformError::Backend(Errno::EIO.raw()))
                        }
                    }
                    EXIT_NOTIF_SYSCALL => {
                        if notif_fired {
                            stub.read_exit_regs_into(slot.index, regs);
                            regs.pt.x[0] = notif_x0;
                            regs.pt.pc = notif_pc;
                            regs.save_orig_x0();
                            Ok(Exit::Syscall)
                        } else {
                            // Hostile guest forged `EXIT_NOTIF_SYSCALL` without matching `notif_gen`.
                            stub.terminate_and_reap();
                            Err(PlatformError::Backend(Errno::EIO.raw()))
                        }
                    }
                    EXIT_FAULT => {
                        stub.read_exit_regs_into(slot.index, regs);
                        Ok(Exit::Fault {
                            addr: st.addr,
                            access: decode_arm64_esr(st.esr),
                        })
                    }
                    EXIT_SIGNAL => {
                        stub.read_exit_regs_into(slot.index, regs);
                        Ok(Exit::Signal(SignalInfo {
                            signo: st.signo,
                            code: st.code,
                            addr: st.addr,
                        }))
                    }
                    EXIT_KICKED => {
                        stub.read_exit_regs_into(slot.index, regs);
                        Ok(Exit::Kicked)
                    }
                    _ => {
                        // Invalid `sig_exit_kind` indicates corrupted/forged SHM; kill fail-closed.
                        stub.terminate_and_reap();
                        Err(PlatformError::Backend(Errno::EIO.raw()))
                    }
                }
            }
            Err(e) => Err(e),
        };

        // Clear `active` BEFORE releasing `slot.run` (B5 + M1).
        // If `kick()` raced with a non-Kicked exit (including `EXIT_NOTIF_SYSCALL`!),
        // leave `ks.pending = true` so the next `run()` returns `Exit::Kicked`.
        let kick_fired = {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ks.active = None;
            active_guard.disarm();
            let was_pending = ks.pending;
            if matches!(result, Ok(Exit::Kicked)) {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
            }
            was_pending
        };

        // Drain any excess queued `KICK_SIG (64)` signals before releasing `slot.run`:
        // - If `kick()` raced with a non-Kicked exit, or
        // - If both `kick()` and `NotifWatcher` sent `KICK_SIG (64)` in the same `run_gen`.
        let signals_sent = u8::from(kick_fired) + u8::from(notif_fired);
        let signals_consumed = u8::from(matches!(
            exit_kind_opt,
            Some(EXIT_KICKED | EXIT_NOTIF_SYSCALL)
        ));
        if signals_sent > signals_consumed && result.is_ok() {
            let _ = stub.rpc_drain_kick_locked(slot.index, &mut run);
        }

        result
    }

    #[cold]
    #[inline(never)]
    fn sync_fp_on_slot_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        index: u32,
        run: &mut SlotRun,
    ) -> Result<(), PlatformError> {
        let (dirty, fp_to_load) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.fp_dirty_to_stub, vi.fp)
        };

        if run.fp_owner == Some(vcpu) && !dirty {
            return Ok(());
        }

        // A slot is rebound only after its previous vCPU had `destroy_vcpu` or `reset_vcpu`, so a
        // foreign owner's state is discarded; `vcpu`'s state is pushed cleanly over `__reserved`.
        stub.rpc_set_fp_locked(index, run, &fp_to_load)?;
        run.fp_owner = Some(vcpu);
        let mut vi = vcpu_state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vi.fp_dirty_to_stub = false;
        vcpu_state.fp_dirty.store(false, Ordering::Release);
        vi.live = Some((space, index));
        vcpu_state.live_space.store(space.0, Ordering::Release);
        Ok(())
    }
}

// Keep unused-signal-constant warnings away while documenting handled signal set & ABI constants.
const _: [i32; 7] = [SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG];
const _: [u32; 3] = [ESR_MAGIC, FPSIMD_MAGIC, MAP_RESERVE_FLAGS];

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact classic-BPF evaluator matching Linux `seccomp_run_filters` for `seccomp_data`.
    fn eval_bpf(prog: &[SockFilter], nr: u32, arch: u32, ip: u64, arg0: u64) -> u32 {
        eval_bpf_args(prog, nr, arch, ip, arg0, 0)
    }

    fn eval_bpf_args(
        prog: &[SockFilter],
        nr: u32,
        arch: u32,
        ip: u64,
        arg0: u64,
        arg1: u64,
    ) -> u32 {
        eval_bpf_full(prog, nr, arch, ip, [arg0, arg1, 0, 0, 0, 0])
    }

    fn eval_bpf_full(prog: &[SockFilter], nr: u32, arch: u32, ip: u64, args: [u64; 6]) -> u32 {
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
                        SECCOMP_DATA_ARGS0_LO => args[0] as u32,
                        SECCOMP_DATA_ARGS0_HI => (args[0] >> 32) as u32,
                        SECCOMP_DATA_ARGS1_LO => args[1] as u32,
                        SECCOMP_DATA_ARGS1_HI => (args[1] >> 32) as u32,
                        SECCOMP_DATA_ARGS3_LO => args[3] as u32,
                        SECCOMP_DATA_ARGS3_HI => (args[3] >> 32) as u32,
                        SECCOMP_DATA_ARGS4_LO => args[4] as u32,
                        SECCOMP_DATA_ARGS4_HI => (args[4] >> 32) as u32,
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
    fn sealed_code_memfd_rejects_mprotect_prot_write_with_eacces() {
        let fd = stub_code_memfd().expect("stub_code_memfd");
        // SAFETY: Fresh `MAP_SHARED | PROT_READ | PROT_EXEC` mapping of sealed `code_memfd`.
        let addr = unsafe {
            sys::mmap(
                0,
                STUB_CODE_SIZE as usize,
                (PROT_READ | PROT_EXEC) as usize,
                MAP_SHARED as usize,
                fd.as_raw_fd(),
                0,
            )
        }
        .expect("mmap sealed code_memfd RX");

        // `F_SEAL_WRITE` clears `VM_MAYWRITE`, so `mprotect(..., PROT_WRITE)` MUST fail `EACCES`.
        // SAFETY: `addr` is our private test mapping of length `STUB_CODE_SIZE`.
        let prot_res = unsafe {
            sys::mprotect(
                addr,
                STUB_CODE_SIZE as usize,
                (PROT_READ | PROT_WRITE | PROT_EXEC) as usize,
            )
        };
        // SAFETY: Unmap our test mapping regardless of assertion outcome.
        let _ = unsafe { sys::munmap(addr, STUB_CODE_SIZE as usize) };
        assert_eq!(
            prot_res,
            Err(Errno::EACCES.raw()),
            "sealed code_memfd must reject mprotect(PROT_WRITE) with EACCES"
        );
    }

    #[test]
    fn stub_code_memfd_is_readonly_and_sealed_for_pre_6_13_map_shared() {
        const F_GETFD: usize = 1;
        const FD_CLOEXEC: usize = 1;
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
            "stub_code_memfd must be O_RDONLY so MAP_SHARED clears VM_MAYWRITE on Linux < 6.13 (#597)"
        );

        // SAFETY: `fd` is the live cached stub-code memfd.
        let fd_flags = sys::decode_ret(unsafe {
            sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GETFD, 0)
        })
        .expect("fcntl(F_GETFD)");
        assert_eq!(
            fd_flags & FD_CLOEXEC,
            FD_CLOEXEC,
            "stub_code_memfd must carry FD_CLOEXEC"
        );

        // SAFETY: `fd` is a sealed memfd.
        let seals = sys::decode_ret(unsafe {
            sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GET_SEALS, 0)
        })
        .expect("fcntl(F_GET_SEALS)");
        let want_seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL;
        assert_eq!(seals & want_seals, want_seals);
    }

    #[test]
    fn decode_arm64_esr_classifies_read_write_exec_and_unknown() {
        assert_eq!(decode_arm64_esr(0x20u64 << 26), Access::EXEC);
        assert_eq!(decode_arm64_esr(0x9200_0007), Access::READ);
        assert_eq!(decode_arm64_esr(0x9200_0047), Access::WRITE);
        // Cache maintenance (`CM = 1` bit 8) with `WnR = 1` bit 6 (e.g. `DC CVAU`,
        // `DC CVAC`, `DC CIVAC`) is a read abort per Linux `is_write_abort`.
        assert_eq!(decode_arm64_esr(0x9200_0147), Access::READ);
        assert_eq!(decode_arm64_esr(0x9200_0107), Access::READ);
        assert_eq!(decode_arm64_esr(0), Access::UNKNOWN);
        assert_eq!(decode_arm64_esr(0x22u64 << 26), Access::UNKNOWN);
    }

    #[test]
    fn drain_kick_loop_drains_multiple_queued_rt_kicks_in_one_rpc() {
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::Arm64;
        use rvisor_kernel_core::Host;

        let plat = SeccompTrapPlatform::new().expect("create SeccompTrapPlatform");
        let space = plat.new_address_space().expect("new_address_space");
        let vcpu = plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let stub = plat.get_space(space).expect("get_space");

        let host = crate::LinuxHost::with_registry(plat.registry());
        let mem = host.alloc_backing(4096).expect("alloc_backing");
        let code_va = 0x00d0_0000u64;
        // mov x8, #172 (SYS_GETPID); svc #0
        let code: [u32; 2] = [0xD280_1588, 0xD400_0001];
        // SAFETY: `mem.base` points to 4096 writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), mem.base as *mut u32, code.len());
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

        // First run binds slot 0 and spawns its vCPU thread.
        let mut regs = Arm64::init_user_regs(code_va, code_va + 4096);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let slot = stub.slot_at(0).expect("slot 0 bound");

        // Enqueue 3 real-time KICK_SIG (64) signals on the parked vCPU thread (Linux queues
        // all 3 without coalescing), then invoke `rpc_drain_kick_locked` ONCE.
        for _ in 0..3 {
            slot.signal(KICK_SIG).expect("send KICK_SIG");
        }
        {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stub.rpc_drain_kick_locked(slot.index, &mut run)
                .expect("rpc_drain_kick_locked");
        }

        // If any of the 3 queued `KICK_SIG` instances survived `.Lst_arm64_cmd_drain_kick_loop`,
        // `run()` would return `Exit::Kicked`!
        let mut regs = Arm64::init_user_regs(code_va, code_va + 4096);
        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Syscall),
            "all 3 queued SIGRTMAX (64) kicks must be drained in a single CMD_DRAIN_KICK RPC"
        );
        assert_eq!(regs.pt.x[8], 172);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(mem.id).expect("release_region");
    }

    #[test]
    fn vcpu_bpf_enforces_exact_ip_bounds_tbi0_user_notif_and_disallows_mm_syscalls() {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (17u64 << STUB_BASE_STEP_SHIFT);

        let (mut f, len) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32);
        // Simulate exact child bootstrap patching.
        f[3].k = (stub_base >> 32) as u32;
        f[5].k = f[5].k.wrapping_add(stub_base as u32);
        f[6].k = f[6].k.wrapping_add(stub_base as u32);
        let prog = &f[..len as usize];

        let vcpu_start = stub_base + vcpu_off;
        let vcpu_end = stub_base + end_off;

        // 1. Foreign architecture ALWAYS triggers KILL_PROCESS (both guest and stub IPs).
        assert_eq!(
            eval_bpf(prog, 172, 0xC000_003E, 0x0040_0004, 0),
            SECCOMP_RET_KILL_PROCESS
        );
        assert_eq!(
            eval_bpf(prog, 139, 0x4000_0028, vcpu_start + 8, 0),
            SECCOMP_RET_KILL_PROCESS
        );

        // 2. Outside vCPU window -> TRAP normally, USER_NOTIF when args[0]_lo is -514 or -516:
        for ip in [
            0x0040_0004,
            // TBI0 tagged guest PC (`0x0100_0000_0040_0004` has ip_hi > 0x7f00 but != stub_hi!)
            0x0100_0000_0040_0004,
            // TBI0-tagged alias of stub code (`0x0100_7fxx_...` has wrong ip_hi!)
            (vcpu_start + 8) | (0x01u64 << 56),
            // Section 1 bootstrap code and Section 2 MM code -> NEVER allowed on vCPU thread!
            stub_base + 16,
            stub_base + mm_off + 8,
            // Exact off-by-one boundary checks around [vcpu_start + 4 .. vcpu_end):
            vcpu_start,
            vcpu_start + 3,
            vcpu_end,
            vcpu_end + 4,
            // Trailing udf-fill page inside STUB_CODE_SIZE -> TRAP
            stub_base + STUB_CODE_SIZE - 4,
            // High-32-bit alias (same ip_lo, wrong ip_hi) -> TRAP
            (vcpu_start + 8) ^ (1u64 << 32),
        ] {
            assert_eq!(
                eval_bpf(prog, 172, AUDIT_ARCH_AARCH64, ip, 0),
                SECCOMP_RET_TRAP,
                "expected TRAP outside vCPU window for ip={ip:#x}"
            );
            assert_eq!(
                eval_bpf(prog, 139, AUDIT_ARCH_AARCH64, ip, (-512i64) as u64),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 172, AUDIT_ARCH_AARCH64, ip, (-513i64) as u64),
                SECCOMP_RET_TRAP
            );
            assert_eq!(
                eval_bpf(prog, 172, AUDIT_ARCH_AARCH64, ip, (-515i64) as u64),
                SECCOMP_RET_TRAP
            );
            // Sign-extended and zero-extended -514 / -516 stay on fast `SECCOMP_RET_TRAP | tag`
            // so they beat outer container `SECCOMP_RET_ERRNO` filters (`TRAP < ERRNO < USER_NOTIF`):
            for (x0, expected) in [
                ((-514i64) as u64, SECCOMP_RET_TRAP | TRAP_DATA_NEG_514),
                (0x0000_0000_FFFF_FDFE, SECCOMP_RET_TRAP | TRAP_DATA_ZERO_514),
                ((-516i64) as u64, SECCOMP_RET_TRAP | TRAP_DATA_NEG_516),
                (0x0000_0000_FFFF_FDFC, SECCOMP_RET_TRAP | TRAP_DATA_ZERO_516),
            ] {
                assert_eq!(
                    eval_bpf(prog, 172, AUDIT_ARCH_AARCH64, ip, x0),
                    expected,
                    "expected tagged SECCOMP_RET_TRAP for ip={ip:#x} x0={x0:#x}"
                );
            }
            // ONLY non-trivial upper 32 bits (`hi != 0 && hi != 0xFFFF_FFFF`) with low 32 bits
            // equal to -514 or -516 route to `SECCOMP_RET_USER_NOTIF`:
            for notif_x0 in [
                0x0000_7EFD_FFFF_FDFE,
                0x0000_0001_FFFF_FDFE,
                0xFFFF_FFFE_FFFF_FDFE,
                0x0000_7EFD_FFFF_FDFC,
                0x1234_5678_FFFF_FDFC,
                0xFFFF_FFFE_FFFF_FDFC,
            ] {
                assert_eq!(
                    eval_bpf(prog, 172, AUDIT_ARCH_AARCH64, ip, notif_x0),
                    SECCOMP_RET_USER_NOTIF,
                    "expected USER_NOTIF for ip={ip:#x} x0={notif_x0:#x}"
                );
            }
        }

        // 3. Inside [vcpu_start + 4 .. vcpu_end):
        for ip in [vcpu_start + 4, vcpu_start + 16, vcpu_end - 4] {
            for &nr in VCPU_ALLOWED_SYSCALLS {
                assert_eq!(
                    eval_bpf(prog, nr, AUDIT_ARCH_AARCH64, ip, (-516i64) as u64),
                    SECCOMP_RET_ALLOW,
                    "expected ALLOW for vCPU nr={nr} at ip={ip:#x}"
                );
            }
            // MM / fd / exec / prctl / seccomp syscalls MUST kill the process immediately:
            for &forbidden in &[56u32, 57, 167, 172, 211, 212, 215, 220, 221, 222, 226, 277] {
                assert_eq!(
                    eval_bpf(prog, forbidden, AUDIT_ARCH_AARCH64, ip, 0),
                    SECCOMP_RET_KILL_PROCESS,
                    "expected KILL_PROCESS for forbidden vCPU nr={forbidden} at ip={ip:#x}"
                );
            }
            // Spawner-only: `clone` with exactly `CLONE_VCPU_FLAGS`,
            // `prctl(PR_SET_PDEATHSIG, SIGKILL)` and `seccomp(SET_MODE_FILTER, 0)`.
            let flags = CLONE_VCPU_FLAGS as u64;
            assert_eq!(
                eval_bpf(prog, 220, AUDIT_ARCH_AARCH64, ip, flags),
                SECCOMP_RET_ALLOW
            );
            for bad in [
                flags | (1 << 32),
                flags | (sys::CLONE_THREAD | sys::CLONE_SIGHAND) as u64,
                flags & !(sys::CLONE_VM as u64),
                flags & !0xff,
                (flags & !0xff) | SIGKILL as u64,
                0x11,
            ] {
                assert_eq!(
                    eval_bpf(prog, 220, AUDIT_ARCH_AARCH64, ip, bad),
                    SECCOMP_RET_KILL_PROCESS,
                    "clone flags {bad:#x} must be killed"
                );
            }
            assert_eq!(
                eval_bpf_args(prog, 167, AUDIT_ARCH_AARCH64, ip, 1, 9),
                SECCOMP_RET_ALLOW
            );
            for (a0, a1) in [
                (1u64, 0u64),
                (1, 10),
                (1, 9 | (1 << 32)),
                (2, 9),
                (22, 9),
                (0, 0),
            ] {
                assert_eq!(
                    eval_bpf_args(prog, 167, AUDIT_ARCH_AARCH64, ip, a0, a1),
                    SECCOMP_RET_KILL_PROCESS,
                    "prctl({a0:#x}, {a1:#x}) must be killed"
                );
            }
            assert_eq!(
                eval_bpf_args(prog, 277, AUDIT_ARCH_AARCH64, ip, 1, 0),
                SECCOMP_RET_ALLOW
            );
            for (a0, a1) in [
                (1u64, SECCOMP_FILTER_FLAG_NEW_LISTENER as u64),
                (1, 1),
                (1, 1 << 32),
                (0, 0),
                (2, 0),
                (1 | (1 << 32), 0),
            ] {
                assert_eq!(
                    eval_bpf_args(prog, 277, AUDIT_ARCH_AARCH64, ip, a0, a1),
                    SECCOMP_RET_KILL_PROCESS,
                    "seccomp({a0:#x}, {a1:#x}) must be killed"
                );
            }
        }
    }

    /// Linux `seccomp_run_filters`: the lowest action wins across stacked filters.
    fn eval_stack(progs: &[&[SockFilter]], nr: u32, ip: u64, arg0: u64, arg1: u64) -> u32 {
        progs
            .iter()
            .map(|p| eval_bpf_args(p, nr, AUDIT_ARCH_AARCH64, ip, arg0, arg1))
            .min_by_key(|&ret| (ret & 0xffff_0000) as i32)
            .expect("at least one filter")
    }

    #[test]
    fn noclone_filter_revokes_spawner_syscalls_and_defers_everything_else_to_vcpu_filter() {
        let (_, _, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (321u64 << STUB_BASE_STEP_SHIFT);
        let (mut vf, vlen) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32);
        vf[3].k = (stub_base >> 32) as u32;
        vf[5].k = vf[5].k.wrapping_add(stub_base as u32);
        vf[6].k = vf[6].k.wrapping_add(stub_base as u32);
        let (nf, nlen) = build_noclone_bpf(stub_base, vcpu_off as u32, end_off as u32);
        let vcpu = &vf[..vlen as usize];
        let noclone = &nf[..nlen as usize];
        let both = [noclone, vcpu];
        let vcpu_start = stub_base + vcpu_off;
        let vcpu_end = stub_base + end_off;
        let flags = CLONE_VCPU_FLAGS as u64;

        // Inside the vCPU window: clone, prctl and seccomp die on vCPU threads; the rest is
        // unchanged.
        for ip in [vcpu_start + 4, vcpu_end - 4] {
            assert_eq!(
                eval_stack(&both, 220, ip, flags, 0),
                SECCOMP_RET_KILL_PROCESS
            );
            assert_eq!(eval_stack(&both, 167, ip, 1, 9), SECCOMP_RET_KILL_PROCESS);
            assert_eq!(eval_stack(&both, 277, ip, 1, 0), SECCOMP_RET_KILL_PROCESS);
            for &nr in VCPU_ALLOWED_SYSCALLS {
                assert_eq!(eval_stack(&both, nr, ip, 0, 0), SECCOMP_RET_ALLOW);
            }
        }
        // Outside the window the vCPU filter's action (including `TRAP | tag` and
        // `USER_NOTIF`) must survive the stack untouched, for guest clone/seccomp too.
        for ip in [
            0x0040_0004u64,
            vcpu_start,
            vcpu_end,
            stub_base + 16,
            (vcpu_start + 8) | (0x01u64 << 56),
            (vcpu_start + 8) ^ (1u64 << 32),
        ] {
            for nr in [172u32, 167, 220, 277] {
                for x0 in [
                    0u64,
                    flags,
                    (-514i64) as u64,
                    0x0000_0000_FFFF_FDFC,
                    0x0000_7EFD_FFFF_FDFE,
                ] {
                    assert_eq!(
                        eval_stack(&both, nr, ip, x0, 0),
                        eval_bpf(vcpu, nr, AUDIT_ARCH_AARCH64, ip, x0),
                        "nr={nr} ip={ip:#x} x0={x0:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn mm_bpf_enforces_exact_ip_bounds_and_kills_on_any_violation() {
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let stub_base = STUB_RESERVED_START + (2049u64 << STUB_BASE_STEP_SHIFT);

        let (mut f, len) = build_mm_bpf(0, mm_off as u32, vcpu_off as u32);
        f[3].k = (stub_base >> 32) as u32;
        f[5].k = f[5].k.wrapping_add(stub_base as u32);
        f[6].k = f[6].k.wrapping_add(stub_base as u32);
        let prog = &f[..len as usize];

        let mm_start = stub_base + mm_off;
        let mm_end = stub_base + vcpu_off;

        // Anywhere outside [mm_start + 4 .. mm_end) -> KILL_PROCESS (never TRAP, never ALLOW):
        for ip in [
            0x0040_0004,
            0x0100_0000_0040_0004,
            stub_base + 16,
            mm_start,
            mm_start + 3,
            mm_end,
            mm_end + 8,
            stub_base + end_off - 4,
            (mm_start + 8) ^ (1u64 << 32),
            (mm_start + 8) | (0x01u64 << 56),
        ] {
            assert_eq!(
                eval_bpf(prog, 222, AUDIT_ARCH_AARCH64, ip, 0),
                SECCOMP_RET_KILL_PROCESS,
                "MM filter must KILL_PROCESS outside MM window at ip={ip:#x}"
            );
        }

        // Inside [mm_start + 4 .. mm_end):
        for ip in [mm_start + 4, mm_start + 16, mm_end - 4] {
            for &nr in MM_ALLOWED_SYSCALLS {
                assert_eq!(
                    eval_bpf(prog, nr, AUDIT_ARCH_AARCH64, ip, 0),
                    SECCOMP_RET_ALLOW
                );
            }
            for &forbidden in &[29u32, 56, 63, 64, 137, 139, 167, 206, 211, 220, 221, 277] {
                assert_eq!(
                    eval_bpf(prog, forbidden, AUDIT_ARCH_AARCH64, ip, 0),
                    SECCOMP_RET_KILL_PROCESS
                );
            }
            // pwrite64 only on the reply memfd; the fd's high half is ignored by the kernel.
            let pwrite = sys::SYS_PWRITE64 as u32;
            assert_eq!(
                eval_bpf(prog, pwrite, AUDIT_ARCH_AARCH64, ip, STUB_REPLY_FD as u64),
                SECCOMP_RET_ALLOW
            );
            for fd in [0u64, 3, 5, FD_CACHE_BASE, 4 | (1 << 32)] {
                let want = if fd as u32 == 4 {
                    SECCOMP_RET_ALLOW
                } else {
                    SECCOMP_RET_KILL_PROCESS
                };
                assert_eq!(eval_bpf(prog, pwrite, AUDIT_ARCH_AARCH64, ip, fd), want);
            }
            // recvfrom only with exact 64-bit arg0 == STUB_SOCK_FD (3), arg3 == 0x42
            // (MSG_PEEK | MSG_DONTWAIT), and arg4 == 0 (src_addr == NULL).
            let recvfrom = sys::SYS_RECVFROM as u32;
            assert_eq!(
                eval_bpf_full(
                    prog,
                    recvfrom,
                    AUDIT_ARCH_AARCH64,
                    ip,
                    [
                        STUB_SOCK_FD as u64,
                        0x1000,
                        1,
                        MSG_PEEK_DONTWAIT as u64,
                        0,
                        0
                    ],
                ),
                SECCOMP_RET_ALLOW
            );
            for bad_args in [
                [0, 0, 1, MSG_PEEK_DONTWAIT as u64, 0, 0],
                [STUB_REPLY_FD as u64, 0, 1, MSG_PEEK_DONTWAIT as u64, 0, 0],
                [
                    STUB_SOCK_FD as u64 | (1 << 32),
                    0,
                    1,
                    MSG_PEEK_DONTWAIT as u64,
                    0,
                    0,
                ],
                [STUB_SOCK_FD as u64, 0, 1, 0, 0, 0],
                [STUB_SOCK_FD as u64, 0, 1, MSG_DONTWAIT as u64, 0, 0],
                [
                    STUB_SOCK_FD as u64,
                    0,
                    1,
                    MSG_PEEK_DONTWAIT as u64 | (1 << 32),
                    0,
                    0,
                ],
                [
                    STUB_SOCK_FD as u64,
                    0,
                    1,
                    MSG_PEEK_DONTWAIT as u64,
                    0x1000,
                    0,
                ],
                [
                    STUB_SOCK_FD as u64,
                    0,
                    1,
                    MSG_PEEK_DONTWAIT as u64,
                    1 << 32,
                    0,
                ],
            ] {
                assert_eq!(
                    eval_bpf_full(prog, recvfrom, AUDIT_ARCH_AARCH64, ip, bad_args),
                    SECCOMP_RET_KILL_PROCESS,
                    "recvfrom with bad args {bad_args:#x?} must be killed"
                );
            }
            assert_eq!(
                eval_bpf(prog, 222, 0xC000_003E, ip, 0),
                SECCOMP_RET_KILL_PROCESS
            );
        }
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
        for k in (2u64..=200).step_by(2) {
            assert_eq!(map.get(k, k as usize).as_deref(), Some(&(k * 10)));
        }
        let mut drained: Vec<u64> = map.drain_values().into_iter().map(|v| *v).collect();
        drained.sort_unstable();
        let expected: Vec<u64> = (2u64..=200).step_by(2).map(|k| k * 10).collect();
        assert_eq!(drained, expected);
        assert!(map.drain_values().is_empty());
    }

    #[test]
    fn sha256_matches_nist_vector_and_live_stub_export_roundtrips() {
        // FIPS 180-4 SHA-256("abc")
        let mut h = Sha256::new();
        h.update(b"abc");
        let digest = h.finalize();
        assert_eq!(
            digest,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );

        let export = LiveStubExportV1 {
            version: LIVE_STUB_EXPORT_VERSION,
            arch: LIVE_STUB_ARCH_ARM64,
            stub_abi_digest: stub_abi_digest(),
            old_space_id: 42,
            stub_pid: 12345,
            stub_base: STUB_RESERVED_START + STUB_BASE_STEP,
            mm_seq: 7,
            spawn_seq: 2,
            lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
            pidfd_idx: 0,
            parent_sock_idx: 1,
            ro_fd_idx: 2,
            shm_fd_idx: 3,
            reply_fd_idx: 4,
            notif_fd_idx: 5,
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
        };
        let bytes = export.to_bytes();
        let decoded = LiveStubExportV1::from_bytes(&bytes).expect("roundtrip decode");
        assert_eq!(decoded, export);

        // Corrupt magic and truncated payload must fail cleanly.
        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 1;
        assert_eq!(
            LiveStubExportV1::from_bytes(&bad_magic),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            LiveStubExportV1::from_bytes(&bytes[..bytes.len() - 1]),
            Err(PlatformError::InvalidArgument)
        );

        // Empty slots and `spawn_seq == 0` must be rejected by `from_bytes`.
        let mut empty_slots = export.clone();
        empty_slots.slots.clear();
        assert_eq!(
            LiveStubExportV1::from_bytes(&empty_slots.to_bytes()),
            Err(PlatformError::InvalidArgument)
        );
        let mut zero_spawn_seq = export;
        zero_spawn_seq.spawn_seq = 0;
        assert_eq!(
            LiveStubExportV1::from_bytes(&zero_spawn_seq.to_bytes()),
            Err(PlatformError::InvalidArgument)
        );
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

    /// `mov x8, #172; svc #0` (arm64 Linux `getpid`).
    const ARM64_GETPID_INSNS: [u8; 8] = [0x88, 0x15, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4];

    #[test]
    fn stub_pool_no_leak_on_drop_right_after_creation_and_during_refill() {
        const HELPER_ENV: &str = "RVISOR_SYSTRAP_ARM64_POOL_LEAK_HELPER";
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
                    "systrap::arm64::tests::stub_pool_no_leak_on_drop_right_after_creation_and_during_refill",
                    "--nocapture",
                ])
                .spawn()
                .expect("spawn subreaper helper");
            let mut guard = TestChildGuard(Some(child));
            let status = wait_child_bounded(&mut guard, Duration::from_secs(60));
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

        let pre_warmup_tasks = count_self_tasks();
        // Warm up process-global singletons (sealed code memfd, raw spawner) before baseline.
        drop(
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(0))
                .expect("warmup platform"),
        );
        // Wait for warmup's joined `NotifWatcher` thread to unlink from `/proc/self/task`;
        // `global_spawner` remains alive (+1 permanent thread).
        let tasks_before = wait_for_task_count(pre_warmup_tasks + 1, Duration::from_secs(10));
        assert_eq!(
            tasks_before,
            pre_warmup_tasks + 1,
            "unexpected baseline task count after warmup: pre={pre_warmup_tasks}, after={tasks_before}"
        );
        let fds_before = count_self_fds();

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
                    start.elapsed() < Duration::from_secs(20),
                    "refill thread never started spawning within 20s"
                );
                if start.elapsed() < Duration::from_millis(10) {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            drop(plat);
        }

        // Unused pooled stubs never kick slot 0, so zero children or reparented vCPUs remain.
        let mut status: c_int = 0;
        // SAFETY: `waitpid(-1, &mut status, WNOHANG | __WALL)` checks for any remaining child.
        let wrc = unsafe { waitpid(-1, &raw mut status, 1 | sys::__WALL as c_int) };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        assert!(
            wrc == -1 && err == Errno::ECHILD.raw(),
            "leaked child/zombie after unused pool drops: waitpid(-1)={wrc}, errno={err}"
        );

        // 3. Drop after full pool, takes, and partial destroys.
        let taken_pids = {
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default().with_stub_pool_size(3),
            )
            .expect("platform");
            wait_for_pool_ready(&plat, 3, Duration::from_secs(20));
            // Wait for any already-joined threads from step 2 to unlink from `/proc/self/task`.
            // Alive platform owns `NotifWatcher` + refill thread (+2 threads).
            let tasks_during = wait_for_task_count(tasks_before + 2, Duration::from_secs(10));
            assert_eq!(
                tasks_during,
                tasks_before + 2,
                "expected NotifWatcher + refill thread while pool is alive: before={tasks_before}, during={tasks_during}"
            );
            let s1 = plat.new_address_space().expect("s1");
            let s2 = plat.new_address_space().expect("s2");
            let s3 = plat.new_address_space().expect("s3");
            let s4 = plat.new_address_space().expect("s4");
            let pids = [
                plat.stub_pid(s1).expect("p1"),
                plat.stub_pid(s2).expect("p2"),
                plat.stub_pid(s3).expect("p3"),
                plat.stub_pid(s4).expect("p4"),
            ];
            plat.destroy_address_space(s1).expect("destroy s1");
            plat.destroy_address_space(s2).expect("destroy s2");
            drop(plat);
            pids
        };

        for &pid in &taken_pids {
            assert_pid_fully_reaped(pid);
        }

        // Every stub auto-reaped its slot-0 process before exiting, and the platform reaped
        // every stub: zero children and zero reparented slot processes may remain.
        // SAFETY: `waitpid(-1, &mut status, WNOHANG | __WALL)` checks for any remaining child.
        let wrc = unsafe { waitpid(-1, &raw mut status, 1 | sys::__WALL as c_int) };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        assert!(
            wrc == -1 && err == Errno::ECHILD.raw(),
            "leaked child/slot/orphan after pool drop: waitpid(-1)={wrc}, errno={err}"
        );

        let fds_after = count_self_fds();
        assert_eq!(
            fds_after, fds_before,
            "fd leak after pool drops: before={fds_before}, after={fds_after}"
        );
        let tasks_after = wait_for_task_count(tasks_before, Duration::from_secs(10));
        assert_eq!(
            tasks_after, tasks_before,
            "thread leak after pool drops: before={tasks_before}, after={tasks_after}"
        );
    }

    #[test]
    fn stub_pool_lifeline_kills_unused_pooled_stubs_on_warden_sigkill() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;

        const HELPER_ENV: &str = "RVISOR_SYSTRAP_ARM64_POOL_LIFELINE_NS";

        if let Ok(ns_str) = std::env::var(HELPER_ENV) {
            let lifeline_ns: u64 = ns_str.parse().expect("parse lifeline_ns");
            let plat = SeccompTrapPlatform::with_config(
                SeccompTrapConfig::default()
                    .with_stub_pool_size(2)
                    .with_handover_lifeline_ns(lifeline_ns),
            )
            .expect("helper platform");
            wait_for_pool_ready(&plat, 2, Duration::from_secs(20));
            let pids = plat.debug_pooled_stub_pids();
            assert_eq!(pids.len(), 2);
            println!("{} {}", pids[0], pids[1]);
            std::io::stdout().flush().expect("flush");
            // Keep platform alive until parent sends SIGKILL; bounded to prevent orphans.
            std::thread::sleep(Duration::from_secs(60));
            return;
        }

        for lifeline_ns in [0u64, 50_000_000u64] {
            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(HELPER_ENV, lifeline_ns.to_string())
                .args([
                    "--exact",
                    "systrap::arm64::tests::stub_pool_lifeline_kills_unused_pooled_stubs_on_warden_sigkill",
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
                .recv_timeout(Duration::from_secs(30))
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
                    poll_in(pidfd.as_raw_fd(), 15_000_000_000),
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
        wait_for_pool_ready(&plat, TARGET, Duration::from_secs(20));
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
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default().with_stub_pool_size(2),
        )
        .expect("plat");
        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("backing");
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ARM64_GETPID_INSNS.as_ptr(),
                code_reg.base as *mut u8,
                ARM64_GETPID_INSNS.len(),
            );
        }

        wait_for_pool_ready(&plat, 2, Duration::from_secs(20));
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
                start.elapsed() < Duration::from_secs(20),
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
        let mut regs = Arm64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, s3, &mut regs), Ok(Exit::Syscall));
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");

        // Clear fault injection; the next take wakes refill immediately and fills the pool.
        pool.shared.lock().fail_next_spawns = 0;
        let s4 = plat.new_address_space().expect("s4 triggers retry");
        pids.push(plat.stub_pid(s4).expect("p4"));
        wait_for_pool_ready(&plat, 2, Duration::from_secs(20));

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
        const HELPER_ENV: &str = "RVISOR_SYSTRAP_ARM64_POOL_EMFILE_HELPER";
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
                    "systrap::arm64::tests::stub_pool_real_emfile_failure_propagates_inline_error_and_recovers",
                    "--nocapture",
                ])
                .spawn()
                .expect("spawn emfile helper");
            let mut guard = TestChildGuard(Some(child));
            let status = wait_child_bounded(&mut guard, Duration::from_secs(60));
            assert!(status.success(), "emfile helper failed: {status}");
            return;
        }

        let plat =
            SeccompTrapPlatform::with_config(SeccompTrapConfig::default().with_stub_pool_size(1))
                .expect("plat");
        wait_for_pool_ready(&plat, 1, Duration::from_secs(20));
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
        // Leave 2 FDs free (not enough for the 6+ FDs `StubProcess::spawn` needs).
        fillers.pop();
        fillers.pop();

        // Taking the already-booted pooled stub succeeds even at EMFILE (`epoll_ctl` needs 0 FDs).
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
            assert!(start.elapsed() < Duration::from_secs(20));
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
        wait_for_pool_ready(&plat, 1, Duration::from_secs(20));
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
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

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

        wait_for_pool_ready(&plat_blue, 2, Duration::from_secs(20));
        let initial_pooled = plat_blue.debug_pooled_stub_pids();

        let space_blue = plat_blue.new_address_space().expect("space_blue");
        let handed_pid = plat_blue.stub_pid(space_blue).expect("handed_pid");
        assert!(
            initial_pooled.contains(&handed_pid),
            "expected space_blue pid {handed_pid} to come from pool {initial_pooled:?}"
        );
        wait_for_pool_ready(&plat_blue, 2, Duration::from_secs(20));
        let unused_blue_pooled = plat_blue.debug_pooled_stub_pids();
        assert!(!unused_blue_pooled.contains(&handed_pid));

        let code_reg = host_blue.alloc_backing(PAGE_SIZE as usize).expect("code");
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ARM64_GETPID_INSNS.as_ptr(),
                code_reg.base as *mut u8,
                ARM64_GETPID_INSNS.len(),
            );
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
        let mut regs = Arm64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
        assert_eq!(
            plat_blue.run(vcpu_blue, space_blue, &mut regs),
            Ok(Exit::Syscall)
        );

        let (export, export_fds) = plat_blue
            .export_space_live(space_blue)
            .expect("export_space_live");
        assert_eq!(export.stub_pid, handed_pid);
        assert_eq!(export.old_space_id, space_blue.0);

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
        let mut regs_green = Arm64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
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
            poll_in(handed_pidfd.as_raw_fd(), 15_000_000_000),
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
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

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
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ARM64_GETPID_INSNS.as_ptr(),
                code_reg.base as *mut u8,
                ARM64_GETPID_INSNS.len(),
            );
        }

        wait_for_pool_ready(&plat, 2, Duration::from_secs(20));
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
                    let mut regs = Arm64::init_user_regs(0x0040_0000, 0x7eff_ff00_0000);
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
    fn stub_pool_pooled_space_handles_user_notif_fp_and_export_space_id() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        const CODE_VA: u64 = 0x0100_0000;
        const SYS_GETPID: u64 = 172;
        const LIFELINE_NS: u64 = 100_000_000;
        // Non-trivial upper 32 bits of `-516` and `-514` route through `SECCOMP_RET_USER_NOTIF`.
        const NOTIF_X0_A: u64 = 0x0000_7EFD_FFFF_FDFC;
        const NOTIF_X0_B: u64 = 0x1234_5678_FFFF_FDFE;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default()
                .with_handover_lifeline_ns(LIFELINE_NS)
                .with_stub_pool_size(1),
        )
        .expect("plat");

        wait_for_pool_ready(&plat, 1, Duration::from_secs(20));
        let pooled_pids = plat.debug_pooled_stub_pids();
        let space = plat.new_address_space().expect("pooled space");
        let pid = plat.stub_pid(space).expect("stub pid");
        assert!(
            pooled_pids.contains(&pid),
            "expected pooled stub hit: pid {pid} not in {pooled_pids:?}"
        );
        let stub = plat.get_space(space).expect("get_space");
        assert_ne!(
            stub.notif_token.load(Ordering::Acquire),
            NOTIF_TOKEN_NONE,
            "pooled stub must be registered with NotifWatcher at take time"
        );
        drop(stub);

        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ARM64_GETPID_INSNS.as_ptr(),
                code_reg.base as *mut u8,
                ARM64_GETPID_INSNS.len(),
            );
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

        // 1. Normal `SECCOMP_RET_TRAP` syscall (adopts pipelined slot 0 kicked at take time).
        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        regs.pt.x[0] = 42;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[8], SYS_GETPID);
        assert_eq!(regs.pt.x[0], 42);
        assert_eq!(regs.pt.pc, CODE_VA + 8);

        // 2. `SECCOMP_RET_USER_NOTIF` syscall: requires live `NotifWatcher` registration.
        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        regs.pt.x[0] = NOTIF_X0_A;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[8], SYS_GETPID);
        assert_eq!(regs.pt.x[0], NOTIF_X0_A);
        assert_eq!(regs.pt.pc, CODE_VA + 8);

        // 3. Lazy FP state round-trip and migration away from the pooled space's `SpaceId`.
        let mut fp = FpState::default();
        fp.vregs[0] = [0x99aa_bbcc_ddee_ff00, 0x1122_3344_5566_7788];
        fp.vregs[31] = [0x0123_4567_89ab_cdef, 0xdead_beef_cafe_babe];
        fp.fpsr = 0x1f;
        let fp_bytes = fp.to_le_bytes();
        plat.set_fp_state(vcpu, &fp_bytes).expect("set_fp_state");
        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let mut got_fp = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu, &mut got_fp).expect("get_fp_state");
        assert_eq!(got_fp, fp_bytes);

        let other = plat.new_address_space().expect("other space");
        let other_pid = plat.stub_pid(other).expect("other pid");
        plat.map(
            other,
            GuestRange::new(CODE_VA, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: code_reg.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map other");
        let mut regs_other = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, other, &mut regs_other), Ok(Exit::Syscall));
        let mut migrated_fp = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu, &mut migrated_fp)
            .expect("get_fp_state after migration");
        assert_eq!(migrated_fp, fp_bytes);

        // 4. `export_space_live` records assigned `SpaceId` and `abort_space_handoff`
        //    re-registers `notif_fd` so `USER_NOTIF` continues working afterwards.
        let (export, export_fds) = plat.export_space_live(space).expect("export_space_live");
        assert_eq!(export.old_space_id, space.0);
        assert_eq!(export.stub_pid, pid);
        drop(export_fds);
        plat.abort_space_handoff(space)
            .expect("abort_space_handoff");

        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        regs.pt.x[0] = NOTIF_X0_B;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[8], SYS_GETPID);
        assert_eq!(regs.pt.x[0], NOTIF_X0_B);
        assert_eq!(regs.pt.pc, CODE_VA + 8);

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
    fn stub_pool_taken_space_exports_before_first_run() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        const CODE_VA: u64 = 0x0100_0000;
        const SYS_GETPID: u64 = 172;
        const LIFELINE_NS: u64 = 100_000_000;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default()
                .with_handover_lifeline_ns(LIFELINE_NS)
                .with_stub_pool_size(1),
        )
        .expect("plat");

        wait_for_pool_ready(&plat, 1, Duration::from_secs(20));
        let pooled_pids = plat.debug_pooled_stub_pids();

        let space = plat.new_address_space().expect("pooled space");
        let pid = plat.stub_pid(space).expect("stub pid");
        assert!(
            pooled_pids.contains(&pid),
            "expected pooled stub hit: pid {pid} not in {pooled_pids:?}"
        );
        {
            let stub = plat.get_space(space).expect("get_space");
            assert!(
                stub.mm_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .slot0_pending,
                "expected deferred slot 0 kick to still be pending before export"
            );
        }

        // Export before any `run()` so `export_space_live` adopts the deferred slot-0 kick.
        let (export, export_fds) = plat
            .export_space_live(space)
            .expect("export_space_live before first run");
        assert_eq!(export_fds.len(), LIVE_STUB_FD_COUNT);
        assert_eq!(export.old_space_id, space.0);
        assert_eq!(export.stub_pid, pid);
        assert_eq!(export.spawn_seq, SLOT0_SPAWN_SEQ);
        assert_eq!(export.slots.len(), 1);
        assert_eq!(export.slots[0].index, 0);
        assert!(export.slots[0].tid > 0);
        assert_ne!(export.slots[0].tid, pid);
        assert!(
            verify_adopted_vcpu_process(pid, export.slots[0].tid).is_some(),
            "exported slot 0 tid {} is not a live child vCPU of stub {pid}",
            export.slots[0].tid
        );
        assert_eq!(LiveStubExportV1::from_bytes(&export.to_bytes()), Ok(export));
        {
            let stub = plat.get_space(space).expect("get_space");
            assert!(
                !stub
                    .mm_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .slot0_pending,
                "export_space_live must clear slot0_pending after adopting slot 0"
            );
        }
        drop(export_fds);

        plat.abort_space_handoff(space)
            .expect("abort_space_handoff");

        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ARM64_GETPID_INSNS.as_ptr(),
                code_reg.base as *mut u8,
                ARM64_GETPID_INSNS.len(),
            );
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
        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        regs.pt.x[0] = 42;
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.pt.x[8], SYS_GETPID);
        assert_eq!(regs.pt.x[0], 42);
        assert_eq!(regs.pt.pc, CODE_VA + 8);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space).expect("destroy space");
        let mut pids = vec![pid];
        pids.extend(plat.debug_pooled_stub_pids());
        drop(plat);
        pids.sort_unstable();
        pids.dedup();
        for p in pids {
            assert_pid_fully_reaped(p);
        }
        host.release_region(code_reg.id).expect("release");
    }

    // -----------------------------------------------------------------------
    // Subreaper tests for stub-auto-reaped vCPU slots (zero orphans)
    // -----------------------------------------------------------------------

    fn run_in_subreaper_child(
        test_path: &str,
        env_key: &str,
        timeout: Duration,
        body: impl FnOnce(),
    ) {
        const PR_SET_CHILD_SUBREAPER: c_int = 36;
        unsafe extern "C" {
            fn prctl(option: c_int, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> c_int;
        }
        if std::env::var_os(env_key).is_none() {
            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(env_key, "1")
                .args(["--exact", test_path, "--nocapture"])
                .spawn()
                .expect("spawn subreaper child");
            let mut guard = TestChildGuard(Some(child));
            let status = wait_child_bounded(&mut guard, timeout);
            assert!(
                status.success(),
                "subreaper child for {test_path} failed: {status}"
            );
            return;
        }
        // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)` takes plain integer arguments.
        assert_eq!(
            unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0,
            "PR_SET_CHILD_SUBREAPER failed"
        );
        body();
    }

    fn children_of_pid(parent: i32) -> Vec<i32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&pid| {
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|s| {
                        let rest = s.rsplit_once(')')?.1.to_owned();
                        rest.split_whitespace().nth(1)?.parse::<i32>().ok()
                    })
                    == Some(parent)
            })
            .collect()
    }

    fn zombie_children_of_self() -> Vec<i32> {
        let my_pid = sys::getpid();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut zombies = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };
            let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
                continue;
            };
            let mut ppid = None;
            let mut is_zombie = false;
            for line in st.lines() {
                if let Some(v) = line.strip_prefix("PPid:") {
                    ppid = v.trim().parse::<i32>().ok();
                } else if let Some(v) = line.strip_prefix("State:") {
                    is_zombie = v.trim().starts_with('Z');
                }
            }
            if ppid == Some(my_pid) && is_zombie {
                zombies.push(pid);
            }
        }
        zombies
    }

    fn waitpid_any_nowait_all() -> (c_int, i32) {
        unsafe extern "C" {
            fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        }
        let mut status: c_int = 0;
        // SAFETY: `waitpid(-1, &mut status, WNOHANG | __WALL)` polls any exited child without blocking.
        let rc = unsafe { waitpid(-1, &raw mut status, 1 | sys::__WALL as c_int) };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        (rc, err)
    }

    fn wait_proc_gone(pid: i32, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let st = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
            if st.is_empty() {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} still present after {timeout:?}:\n{st}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_no_zombies_or_orphans_while_alive(plat: &SeccompTrapPlatform, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while plat.dying.len() > 0 {
            drop(plat.dying.sweep(None));
            if plat.dying.len() == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "dying stubs did not finish reaping within {timeout:?}: {} remaining",
                plat.dying.len()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let zombies = zombie_children_of_self();
        assert!(
            zombies.is_empty(),
            "zombie children remained while platform is alive: {zombies:?}"
        );
        let (rc, err) = waitpid_any_nowait_all();
        assert!(
            rc == 0 || (rc == -1 && err == Errno::ECHILD.raw()),
            "unexpected exited/reparented child while platform is alive: waitpid(-1)={rc}, errno={err}"
        );
    }

    fn assert_echild_after_drop() {
        let (rc, err) = waitpid_any_nowait_all();
        assert!(
            rc == -1 && err == Errno::ECHILD.raw(),
            "leaked child/slot/orphan after platform drop: waitpid(-1)={rc}, errno={err}"
        );
    }

    #[test]
    fn slot_reap_fast_destroy_many_cycles_zero_orphans() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        run_in_subreaper_child(
            "systrap::arm64::tests::slot_reap_fast_destroy_many_cycles_zero_orphans",
            "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T1",
            Duration::from_secs(120),
            || {
                const CODE_VA: u64 = 0x0040_0000;
                const SYS_GETPID: u64 = 172;
                const CYCLES: usize = MAX_DYING_STUBS * 4;

                let host = LinuxHost::new();
                let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
                // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ARM64_GETPID_INSNS.as_ptr(),
                        code_reg.base as *mut u8,
                        ARM64_GETPID_INSNS.len(),
                    );
                }

                let plat = SeccompTrapPlatform::new().expect("platform");
                for i in 0..CYCLES {
                    let space = plat.new_address_space().expect("space");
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
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    regs.pt.x[0] = i as u64;
                    assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
                    assert_eq!(regs.pt.x[8], SYS_GETPID);
                    assert_eq!(regs.pt.x[0], i as u64);
                    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
                    plat.destroy_address_space(space).expect("destroy_space");

                    // Only stubs still held in `DyingStubs` may be zombies of this process;
                    // auto-reaped slots are never reparented here.
                    let z = zombie_children_of_self();
                    assert!(
                        z.len() <= MAX_DYING_STUBS + 1,
                        "unbounded zombie growth at cycle {i}: {} zombies ({z:?})",
                        z.len()
                    );
                }
                assert_eq!(
                    plat.destroy_fast_count.load(Ordering::Relaxed),
                    CYCLES as u64,
                    "all cycles should use the fast path"
                );
                assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));
                drop(plat);
                assert_echild_after_drop();
                host.release_region(code_reg.id).expect("release");
            },
        );
    }

    #[test]
    fn slot_reap_multi_vcpu_fast_destroy_zero_orphans() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        run_in_subreaper_child(
            "systrap::arm64::tests::slot_reap_multi_vcpu_fast_destroy_zero_orphans",
            "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T2",
            Duration::from_secs(120),
            || {
                const CODE_VA: u64 = 0x0040_0000;
                const CYCLES: usize = MAX_DYING_STUBS + 4;

                let host = LinuxHost::new();
                let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
                // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ARM64_GETPID_INSNS.as_ptr(),
                        code_reg.base as *mut u8,
                        ARM64_GETPID_INSNS.len(),
                    );
                }

                let plat = SeccompTrapPlatform::new().expect("platform");
                for i in 0..CYCLES {
                    let space = plat.new_address_space().expect("space");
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

                    let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("v0");
                    let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
                    let v2 = plat.new_vcpu(&VcpuConfig::default()).expect("v2");
                    for (idx, v) in [v0, v1, v2].into_iter().enumerate() {
                        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                        regs.pt.x[0] = idx as u64;
                        assert_eq!(plat.run(v, space, &mut regs), Ok(Exit::Syscall));
                    }
                    let s0 = plat.debug_vcpu_slot(space, v0).expect("slot 0");
                    let s1 = plat.debug_vcpu_slot(space, v1).expect("slot 1");
                    let s2 = plat.debug_vcpu_slot(space, v2).expect("slot 2");
                    assert_ne!(s0.tid, s1.tid);
                    assert_ne!(s1.tid, s2.tid);
                    assert_ne!(s0.tid, s2.tid);

                    if i % 2 == 0 {
                        // Unbind v1 and reuse its slot with v3, then destroy all vCPUs BEFORE space.
                        plat.destroy_vcpu(v1).expect("destroy v1");
                        let v3 = plat.new_vcpu(&VcpuConfig::default()).expect("v3");
                        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                        assert_eq!(plat.run(v3, space, &mut regs), Ok(Exit::Syscall));
                        let s3 = plat.debug_vcpu_slot(space, v3).expect("slot 3");
                        assert_eq!(s3.tid, s1.tid, "v3 should reuse unbound slot 1");
                        plat.destroy_vcpu(v0).expect("destroy v0");
                        plat.destroy_vcpu(v2).expect("destroy v2");
                        plat.destroy_vcpu(v3).expect("destroy v3");
                        plat.destroy_address_space(space).expect("destroy space");
                    } else {
                        // Destroy space BEFORE destroying any of the 3 bound vCPUs.
                        plat.destroy_address_space(space).expect("destroy space");
                        plat.destroy_vcpu(v0).expect("destroy v0");
                        plat.destroy_vcpu(v1).expect("destroy v1");
                        plat.destroy_vcpu(v2).expect("destroy v2");
                    }
                }
                assert_eq!(
                    plat.destroy_fast_count.load(Ordering::Relaxed),
                    CYCLES as u64,
                    "all multi-vCPU cycles should use the fast path"
                );
                assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));
                drop(plat);
                assert_echild_after_drop();
                host.release_region(code_reg.id).expect("release");
            },
        );
    }

    #[test]
    fn slot_reap_synchronous_destroy_multi_vcpu_zero_orphans() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        run_in_subreaper_child(
            "systrap::arm64::tests::slot_reap_synchronous_destroy_multi_vcpu_zero_orphans",
            "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T3",
            Duration::from_secs(90),
            || {
                const CODE_VA: u64 = 0x0040_0000;

                let host = LinuxHost::new();
                let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
                // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ARM64_GETPID_INSNS.as_ptr(),
                        code_reg.base as *mut u8,
                        ARM64_GETPID_INSNS.len(),
                    );
                }

                let plat = SeccompTrapPlatform::new().expect("platform");
                for n_vcpus in [1usize, 3, 3, 3, 3] {
                    let space = plat.new_address_space().expect("space");
                    let stub_pid = plat.stub_pid(space).expect("stub_pid");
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

                    let mut vcpus = Vec::with_capacity(n_vcpus);
                    let mut slot_tids = Vec::with_capacity(n_vcpus);
                    for _ in 0..n_vcpus {
                        let v = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
                        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                        assert_eq!(plat.run(v, space, &mut regs), Ok(Exit::Syscall));
                        slot_tids.push(plat.debug_vcpu_slot(space, v).expect("slot").tid);
                        vcpus.push(v);
                    }

                    // Holding an extra `Arc<StubProcess>` forces `Arc::try_unwrap` to return
                    // `Err(stub)` inside `destroy_address_space`, taking `terminate_and_reap`.
                    let held = plat.get_space(space).expect("hold Arc<StubProcess>");
                    plat.destroy_address_space(space).expect("sync destroy");
                    assert_eq!(
                        plat.destroy_fast_count.load(Ordering::Relaxed),
                        0,
                        "expected synchronous destroy path, not DyingStubs fast path"
                    );

                    // Immediately upon return, stub is reaped and every slot was auto-reaped.
                    assert_pid_fully_reaped(stub_pid);
                    for tid in slot_tids {
                        wait_proc_gone(tid, Duration::from_secs(5));
                    }
                    assert!(
                        zombie_children_of_self().is_empty(),
                        "zombie child remained after synchronous destroy"
                    );
                    let (rc, err) = waitpid_any_nowait_all();
                    assert!(
                        rc == 0 || (rc == -1 && err == Errno::ECHILD.raw()),
                        "orphan left after synchronous destroy: waitpid(-1)={rc}, errno={err}"
                    );

                    drop(held);
                    for v in vcpus {
                        plat.destroy_vcpu(v).expect("destroy vcpu");
                    }
                }
                drop(plat);
                assert_echild_after_drop();
                host.release_region(code_reg.id).expect("release");
            },
        );
    }

    #[test]
    fn slot_reap_destroy_before_run_and_pooled_stubs_zero_orphans() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        run_in_subreaper_child(
            "systrap::arm64::tests::slot_reap_destroy_before_run_and_pooled_stubs_zero_orphans",
            "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T4",
            Duration::from_secs(120),
            || {
                const CODE_VA: u64 = 0x0040_0000;

                let host = LinuxHost::new();
                let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
                // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ARM64_GETPID_INSNS.as_ptr(),
                        code_reg.base as *mut u8,
                        ARM64_GETPID_INSNS.len(),
                    );
                }

                // Part A: spaces destroyed before their first `run` (slot 0 kicked, never adopted).
                {
                    let plat = SeccompTrapPlatform::new().expect("platform");
                    // 16 immediate destroys (some slot-0 clones still in flight -> sync fallback).
                    for _ in 0..16 {
                        let s = plat.new_address_space().expect("space");
                        plat.destroy_address_space(s).expect("immediate destroy");
                    }
                    // 8 destroys after slot 0's clone ack has landed -> non-blocking adoption.
                    let fast_before = plat.destroy_fast_count.load(Ordering::Relaxed);
                    for _ in 0..8 {
                        let s = plat.new_address_space().expect("space");
                        let stub = plat.get_space(s).expect("get_space");
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        loop {
                            // SAFETY: `shm_ptr` stays mapped while `stub` is alive.
                            let ack = unsafe { raw_atomic(&raw const (*stub.shm()).spawn_ack_seq) }
                                .load(Ordering::Acquire);
                            if ack == SLOT0_SPAWN_SEQ {
                                break;
                            }
                            assert!(
                                std::time::Instant::now() < deadline,
                                "slot 0 spawn ack did not land within 5s"
                            );
                            std::thread::sleep(Duration::from_micros(200));
                        }
                        drop(stub);
                        plat.destroy_address_space(s)
                            .expect("destroy completed unadopted slot 0");
                    }
                    let fast_after = plat.destroy_fast_count.load(Ordering::Relaxed);
                    assert_eq!(
                        fast_after - fast_before,
                        8,
                        "completed unadopted slot 0 should use the fast path"
                    );
                    assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));
                    drop(plat);
                    assert_echild_after_drop();
                }

                // Part B: pooled stubs taken (run and never-run) and unused pool drop.
                {
                    let plat = SeccompTrapPlatform::with_config(
                        SeccompTrapConfig::default().with_stub_pool_size(2),
                    )
                    .expect("platform");
                    wait_for_pool_ready(&plat, 2, Duration::from_secs(20));

                    let pooled_before = plat.debug_pooled_stub_pids();
                    assert_eq!(pooled_before.len(), 2);
                    for &stub_pid in &pooled_before {
                        assert!(
                            children_of_pid(stub_pid).is_empty(),
                            "unused pooled stub {stub_pid} must not spawn slot 0"
                        );
                    }

                    // Take 1st pooled stub: map, run 2 vCPUs, destroy.
                    let s1 = plat.new_address_space().expect("pooled s1");
                    let p1 = plat.stub_pid(s1).expect("p1");
                    assert!(pooled_before.contains(&p1), "expected pool hit for s1");
                    plat.map(
                        s1,
                        GuestRange::new(CODE_VA, PAGE_SIZE),
                        MapSource::Extents(ExtentRun {
                            region: code_reg.id,
                            offset: 0,
                            len: PAGE_SIZE,
                        }),
                        Prot::READ.union(Prot::EXEC),
                    )
                    .expect("map code");
                    let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("v0");
                    let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
                    for v in [v0, v1] {
                        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                        assert_eq!(plat.run(v, s1, &mut regs), Ok(Exit::Syscall));
                    }
                    plat.destroy_vcpu(v0).expect("destroy v0");
                    plat.destroy_vcpu(v1).expect("destroy v1");
                    plat.destroy_address_space(s1).expect("destroy s1");

                    // Take 2nd pooled stub: destroy immediately before first `run`.
                    let s2 = plat.new_address_space().expect("pooled s2");
                    let p2 = plat.stub_pid(s2).expect("p2");
                    assert!(pooled_before.contains(&p2), "expected pool hit for s2");
                    plat.destroy_address_space(s2).expect("destroy s2");

                    wait_for_pool_ready(&plat, 2, Duration::from_secs(20));
                    assert_no_zombies_or_orphans_while_alive(&plat, Duration::from_secs(10));

                    // Drop platform with 2 unused stubs ready in the pool.
                    drop(plat);
                    assert_echild_after_drop();
                }

                host.release_region(code_reg.id).expect("release");
            },
        );
    }

    #[test]
    fn slot_reap_external_stub_sigkill_leaves_at_most_its_slots() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        run_in_subreaper_child(
            "systrap::arm64::tests::slot_reap_external_stub_sigkill_leaves_at_most_its_slots",
            "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T6",
            Duration::from_secs(60),
            || {
                const CODE_VA: u64 = 0x0040_0000;

                let host = LinuxHost::new();
                let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
                // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ARM64_GETPID_INSNS.as_ptr(),
                        code_reg.base as *mut u8,
                        ARM64_GETPID_INSNS.len(),
                    );
                }

                let plat = SeccompTrapPlatform::new().expect("platform");
                let space = plat.new_address_space().expect("space");
                let stub_pid = plat.stub_pid(space).expect("stub_pid");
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

                let v0 = plat.new_vcpu(&VcpuConfig::default()).expect("v0");
                let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("v1");
                for v in [v0, v1] {
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(plat.run(v, space, &mut regs), Ok(Exit::Syscall));
                }
                let s0 = plat.debug_vcpu_slot(space, v0).expect("slot 0");
                let s1 = plat.debug_vcpu_slot(space, v1).expect("slot 1");
                assert_ne!(s0.tid, s1.tid);

                // Abnormal path: kill ONLY the stub externally. Its slots die via kernel
                // `PR_SET_PDEATHSIG(SIGKILL)`; `kill` returns before any of that has happened,
                // and a slot can still run until it has.
                sys::kill(stub_pid, SIGKILL).expect("kill stub_pid");
                let slots = plat.get_space(space).expect("stub").all_slots();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !slots.iter().all(|s| s.exited()) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "slots outlived their killed stub"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                drop(slots);

                let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                assert_eq!(
                    plat.run(v0, space, &mut regs),
                    Err(PlatformError::Backend(Errno::ESRCH.raw()))
                );
                assert_eq!(
                    plat.run(v1, space, &mut regs),
                    Err(PlatformError::Backend(Errno::ESRCH.raw()))
                );

                plat.destroy_vcpu(v0).expect("destroy v0");
                plat.destroy_vcpu(v1).expect("destroy v1");
                plat.destroy_address_space(space).expect("destroy space");
                drop(plat);

                // The platform reaped the stub itself. A slot that exits while a stub thread
                // is still alive is auto-reaped; one that exits after the last stub thread is
                // reparented here. Which happens depends on the order the stub's threads die
                // in, so the residue is some subset of the 2 slots and nothing else.
                assert_pid_fully_reaped(stub_pid);
                let mut reaped = Vec::new();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let (rc, err) = waitpid_any_nowait_all();
                    if rc > 0 {
                        reaped.push(rc);
                        continue;
                    }
                    if rc == -1 && err == Errno::ECHILD.raw() {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "reparented slots did not exit within 10s: reaped={reaped:?}"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                reaped.sort_unstable();
                reaped.dedup();
                assert!(
                    reaped.iter().all(|t| [s0.tid, s1.tid].contains(t)),
                    "reparented residue {reaped:?} must hold only the 2 slots \
                     ({}, {}), never stub {stub_pid}",
                    s0.tid,
                    s1.tid
                );
                wait_proc_gone(s0.tid, Duration::from_secs(5));
                wait_proc_gone(s1.tid, Duration::from_secs(5));
                assert_echild_after_drop();
                host.release_region(code_reg.id).expect("release");
            },
        );
    }

    #[test]
    fn slot_reap_handover_abort_and_adopted_second_slot() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        run_in_subreaper_child(
            "systrap::arm64::tests::slot_reap_handover_abort_and_adopted_second_slot",
            "RVISOR_SYSTRAP_ARM64_SLOT_REAP_T7",
            Duration::from_secs(60),
            || {
                const CODE_VA: u64 = 0x0040_0000;
                const LIFELINE_NS: u64 = 100_000_000;

                let host = LinuxHost::new();
                let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
                // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        ARM64_GETPID_INSNS.as_ptr(),
                        code_reg.base as *mut u8,
                        ARM64_GETPID_INSNS.len(),
                    );
                }

                // Subcase A: handover abort in lifeline mode — Blue retains `is_child == true`,
                // stub auto-reaps both slots, Blue reaps the stub -> zero orphans.
                {
                    let cfg = SeccompTrapConfig::default()
                        .with_handover_lifeline_ns(LIFELINE_NS)
                        .with_stub_pool_size(0);
                    let blue = SeccompTrapPlatform::with_config(cfg).expect("blue");
                    let green = SeccompTrapPlatform::with_config(cfg).expect("green");

                    let space = blue.new_address_space().expect("space");
                    blue.map(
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
                    let v0 = blue.new_vcpu(&VcpuConfig::default()).expect("v0");
                    let v1 = blue.new_vcpu(&VcpuConfig::default()).expect("v1");
                    for v in [v0, v1] {
                        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                        assert_eq!(blue.run(v, space, &mut regs), Ok(Exit::Syscall));
                    }

                    let (export, fds) = blue.export_space_live(space).expect("export");
                    assert_eq!(export.slots.len(), 2);
                    let staged = green.import_space_live(&export, fds).expect("import");
                    drop(staged);
                    blue.abort_space_handoff(space).expect("abort");

                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(blue.run(v0, space, &mut regs), Ok(Exit::Syscall));

                    blue.destroy_vcpu(v0).expect("destroy v0");
                    blue.destroy_vcpu(v1).expect("destroy v1");
                    blue.destroy_address_space(space).expect("destroy space");
                    drop(green);
                    drop(blue);
                    assert_echild_after_drop();
                }

                // Subcase B: committed handover — Green (`is_child == false`) adopts slot 0 and
                // spawns a new slot 1 after adoption. On teardown the adopted stub auto-reaps
                // both slot 0 and slot 1 before Green kills the stub; only `stub_pid` itself
                // remains for this process (its original parent, matching `main`) to reap.
                {
                    let cfg = SeccompTrapConfig::default()
                        .with_handover_lifeline_ns(LIFELINE_NS)
                        .with_stub_pool_size(0);
                    let blue = SeccompTrapPlatform::with_config(cfg).expect("blue");
                    let green = SeccompTrapPlatform::with_config(cfg).expect("green");

                    let space_b = blue.new_address_space().expect("space_b");
                    let stub_pid = blue.stub_pid(space_b).expect("stub_pid");
                    blue.map(
                        space_b,
                        GuestRange::new(CODE_VA, PAGE_SIZE),
                        MapSource::Extents(ExtentRun {
                            region: code_reg.id,
                            offset: 0,
                            len: PAGE_SIZE,
                        }),
                        Prot::READ.union(Prot::EXEC),
                    )
                    .expect("map code");
                    let vb0 = blue.new_vcpu(&VcpuConfig::default()).expect("vb0");
                    let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(blue.run(vb0, space_b, &mut regs), Ok(Exit::Syscall));
                    let slot0_tid = blue.debug_vcpu_slot(space_b, vb0).expect("slot 0").tid;

                    let (export, fds) = blue.export_space_live(space_b).expect("export");
                    let staged = green.import_space_live(&export, fds).expect("import");
                    let space_g = green.activate_live_space(staged).expect("activate");
                    blue.commit_space_handoff(space_b).expect("commit");
                    blue.destroy_vcpu(vb0).expect("destroy vb0");
                    drop(blue);

                    // Green runs adopted slot 0 and spawns a second slot (slot 1) on the stub.
                    let vg0 = green.new_vcpu(&VcpuConfig::default()).expect("vg0");
                    let vg1 = green.new_vcpu(&VcpuConfig::default()).expect("vg1");
                    let mut r0 = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    let mut r1 = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
                    assert_eq!(green.run(vg0, space_g, &mut r0), Ok(Exit::Syscall));
                    assert_eq!(green.run(vg1, space_g, &mut r1), Ok(Exit::Syscall));
                    let slot1_tid = green.debug_vcpu_slot(space_g, vg1).expect("slot 1").tid;
                    assert_ne!(slot0_tid, slot1_tid);
                    let mut stub_kids = children_of_pid(stub_pid);
                    stub_kids.sort_unstable();
                    let mut both_slots = vec![slot0_tid, slot1_tid];
                    both_slots.sort_unstable();
                    assert_eq!(stub_kids, both_slots);

                    green.destroy_vcpu(vg0).expect("destroy vg0");
                    green.destroy_vcpu(vg1).expect("destroy vg1");
                    green
                        .destroy_address_space(space_g)
                        .expect("destroy space_g");
                    drop(green);

                    // Both slots were auto-reaped by `stub_pid` before Green killed `stub_pid`.
                    wait_proc_gone(slot0_tid, Duration::from_secs(5));
                    wait_proc_gone(slot1_tid, Duration::from_secs(5));

                    // Green has `is_child == false` so it never calls `wait4(stub_pid)`,
                    // leaving ONLY `stub_pid` (same as `main`) and ZERO slots for this process.
                    let mut reaped = Vec::new();
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        let (rc, err) = waitpid_any_nowait_all();
                        if rc > 0 {
                            reaped.push(rc);
                            continue;
                        }
                        if rc == -1 && err == Errno::ECHILD.raw() {
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "adopted stub still alive after Green teardown: reaped={reaped:?}"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(
                        reaped,
                        vec![stub_pid],
                        "only stub_pid may remain for its parent; slots must be auto-reaped"
                    );
                }

                host.release_region(code_reg.id).expect("release");
            },
        );
    }

    #[test]
    fn reset_vcpu_releases_slot_and_does_not_accumulate_past_max_slots() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::arm64::{Arm64, PAGE_SIZE};
        use rvisor_kernel_core::{ExtentRun, Host};

        const CODE_VA: u64 = 0x0040_0000;
        const SYS_GETPID: u64 = 172;
        const ITERS: u64 = MAX_VCPU_SLOTS + 16;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default(),
        )
        .expect("plat");
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");

        let code_reg = host.alloc_backing(PAGE_SIZE as usize).expect("code");
        // SAFETY: `code_reg.base` is a fresh writable page of `PAGE_SIZE` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                ARM64_GETPID_INSNS.as_ptr(),
                code_reg.base as *mut u8,
                ARM64_GETPID_INSNS.len(),
            );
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

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let vcpu2 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu 2");
        let stub = plat.get_space(space).expect("get_space");

        // Run once, reset, confirm the slot is back on the free list and handed to `vcpu2`.
        let mut regs = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        let slot1 = plat
            .debug_vcpu_slot(space, vcpu)
            .expect("vcpu bound before reset");
        plat.reset_vcpu(vcpu).expect("reset_vcpu");
        assert!(plat.debug_vcpu_slot(space, vcpu).is_none());
        {
            let table = stub
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(table.by_vcpu.is_empty());
            assert_eq!(table.slots.len(), 1);
            assert_eq!(table.free, vec![slot1.index]);
        }

        let mut regs2 = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
        assert_eq!(plat.run(vcpu2, space, &mut regs2), Ok(Exit::Syscall));
        let slot2 = plat
            .debug_vcpu_slot(space, vcpu2)
            .expect("vcpu2 bound after reset");
        assert_eq!(slot2.index, slot1.index);
        assert_eq!(slot2.tid, slot1.tid);
        plat.reset_vcpu(vcpu2).expect("reset_vcpu 2");

        // One vCPU id, one long-lived space: run + reset > MAX_VCPU_SLOTS times.
        for iter in 0..ITERS {
            let mut r = Arm64::init_user_regs(CODE_VA, 0x7eff_ff00_0000);
            r.pt.x[0] = iter;
            assert_eq!(
                plat.run(vcpu, space, &mut r),
                Ok(Exit::Syscall),
                "run failed at iter {iter}"
            );
            assert!(
                plat.debug_vcpu_slot(space, vcpu).is_some(),
                "vcpu must be bound in space after run at iter {iter}"
            );
            assert_eq!(r.pt.x[8], SYS_GETPID);
            assert_eq!(r.pt.x[0], iter);
            assert_eq!(r.pt.pc, CODE_VA + 8);
            plat.reset_vcpu(vcpu).expect("reset_vcpu in loop");
            let table = stub
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                table.by_vcpu.is_empty(),
                "bound map must be empty after reset at iter {iter}"
            );
            assert_eq!(
                table.slots.len(),
                1,
                "slot count must not grow at iter {iter}"
            );
            assert_eq!(
                table.free,
                vec![slot1.index],
                "slot must return to free list at iter {iter}"
            );
        }

        drop(stub);
        plat.destroy_vcpu(vcpu2).expect("destroy_vcpu 2");
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space).expect("destroy space");
        drop(plat);
        assert_pid_fully_reaped(pid);
        host.release_region(code_reg.id).expect("release");
    }

    #[test]
    fn mm_range_unmap_and_protect_chunk_rpc_counts() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::arm64::PAGE_SIZE;
        use rvisor_kernel_core::{ExtentRun, Host};

        const BASE: u64 = 0x1000_0000;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default(),
        )
        .expect("plat");
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        let stub = plat.get_space(space).expect("get_space");

        let read_seq = || {
            let mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let seq = mm.mm_seq;
            assert_eq!(stub.mm_req_seq().load(Ordering::Acquire), seq);
            seq
        };

        let cases = [
            (PAGE_SIZE, 1u32),
            (MAX_MM_RANGE_RPC_LEN - PAGE_SIZE, 1),
            (MAX_MM_RANGE_RPC_LEN, 1),
            (MAX_MM_RANGE_RPC_LEN + PAGE_SIZE, 2),
            (3 * MAX_MM_RANGE_RPC_LEN, 3),
            (3 * MAX_MM_RANGE_RPC_LEN + 2 * PAGE_SIZE, 4),
        ];
        for (len, want_rpcs) in cases {
            let before = read_seq();
            plat.unmap(space, GuestRange::new(BASE, len))
                .expect("unmap range");
            let after = read_seq();
            assert_eq!(
                after.wrapping_sub(before),
                want_rpcs,
                "unmap len={len:#x} should send {want_rpcs} RPCs"
            );
        }

        let map_len = 2 * MAX_MM_RANGE_RPC_LEN + PAGE_SIZE;
        let big_reg = host
            .alloc_backing(map_len as usize)
            .expect("alloc sparse backing");
        plat.map(
            space,
            GuestRange::new(BASE, map_len),
            MapSource::Extents(ExtentRun {
                region: big_reg.id,
                offset: 0,
                len: map_len,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map sparse range");

        let prot_cases = [
            (MAX_MM_RANGE_RPC_LEN, 1u32),
            (MAX_MM_RANGE_RPC_LEN + PAGE_SIZE, 2),
            (map_len, 3),
        ];
        for (len, want_rpcs) in prot_cases {
            let before = read_seq();
            plat.protect(space, GuestRange::new(BASE, len), Prot::READ)
                .expect("protect range");
            let after = read_seq();
            assert_eq!(
                after.wrapping_sub(before),
                want_rpcs,
                "protect len={len:#x} should send {want_rpcs} RPCs"
            );
        }

        // Release the backing so its cached fd becomes dead; `rpc_munmap_locked` runs
        // `close_dead_fds_locked` once after the 3 `CMD_MUNMAP` pieces (3 + 1 = 4 RPCs).
        host.release_region(big_reg.id).expect("release big_reg");
        let before = read_seq();
        plat.unmap(space, GuestRange::new(BASE, map_len))
            .expect("unmap sparse range");
        let after = read_seq();
        assert_eq!(
            after.wrapping_sub(before),
            4,
            "multi-piece unmap should run 3 CMD_MUNMAP RPCs plus 1 CMD_CLOSE"
        );
        {
            let mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(mm.fd_cache.iter().all(Option::is_none));
        }

        drop(stub);
        plat.destroy_address_space(space).expect("destroy space");
        drop(plat);
        assert_pid_fully_reaped(pid);
    }

    #[test]
    fn rpc_mprotect_zero_len_probe_sends_one_rpc() {
        let plat = SeccompTrapPlatform::new().expect("plat");
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        let stub = plat.get_space(space).expect("get_space");

        {
            let mut mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = mm.mm_seq;
            stub.rpc_mprotect_locked(&mut mm, 0, 0, 0)
                .expect("zero-length mprotect probe must succeed");
            let after = before.wrapping_add(1);
            assert_eq!(mm.mm_seq, after);
            assert_eq!(stub.mm_req_seq().load(Ordering::Acquire), after);
            assert_eq!(stub.shm_mm_ack_seq().load(Ordering::Acquire), after);

            let err = stub
                .rpc_munmap_locked(&mut mm, 0, 0)
                .expect_err("zero-length munmap must reach stub and return EINVAL");
            assert_eq!(err, PlatformError::InvalidArgument);
            let after_unmap = after.wrapping_add(1);
            assert_eq!(mm.mm_seq, after_unmap);
            assert_eq!(stub.mm_req_seq().load(Ordering::Acquire), after_unmap);
            assert_eq!(stub.shm_mm_ack_seq().load(Ordering::Acquire), after_unmap);
        }

        drop(stub);
        plat.destroy_address_space(space).expect("destroy space");
        drop(plat);
        assert_pid_fully_reaped(pid);
    }

    #[test]
    fn rpc_mprotect_error_on_middle_piece_stops_walk() {
        use crate::host::LinuxHost;
        use rvisor_kernel_arch::arm64::PAGE_SIZE;
        use rvisor_kernel_core::{ExtentRun, Host};

        const BASE: u64 = 0x1000_0000;
        const PIECE1_LEN: u64 = MAX_MM_RANGE_RPC_LEN;
        const PIECE3_VA: u64 = BASE + 2 * MAX_MM_RANGE_RPC_LEN;
        const TOTAL_LEN: u64 = 2 * MAX_MM_RANGE_RPC_LEN + PAGE_SIZE;

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = SeccompTrapPlatform::with_registry_and_config(
            Arc::clone(&registry),
            SeccompTrapConfig::default(),
        )
        .expect("plat");
        let space = plat.new_address_space().expect("new_address_space");
        let pid = plat.stub_pid(space).expect("stub_pid");
        let stub = plat.get_space(space).expect("get_space");

        let reg1 = host
            .alloc_backing(PIECE1_LEN as usize)
            .expect("alloc piece 1");
        let reg3 = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc piece 3");

        // Piece 1 mapped RW, piece 2 left unmapped (host mprotect returns ENOMEM), piece 3 RW.
        plat.map(
            space,
            GuestRange::new(BASE, PIECE1_LEN),
            MapSource::Extents(ExtentRun {
                region: reg1.id,
                offset: 0,
                len: PIECE1_LEN,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map piece 1");
        plat.map(
            space,
            GuestRange::new(PIECE3_VA, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: reg3.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .expect("map piece 3");

        let before = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mm_seq;
        let res = plat.protect(space, GuestRange::new(BASE, TOTAL_LEN), Prot::READ);
        assert_eq!(res, Err(PlatformError::OutOfMemory));
        let after = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mm_seq;
        assert_eq!(
            after.wrapping_sub(before),
            2,
            "walk must stop after piece 2 fails and not issue piece 3"
        );

        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).expect("read stub maps");
        let mut saw_piece1 = false;
        let mut saw_piece3 = false;
        for line in maps.lines() {
            let mut cols = line.split_whitespace();
            let Some((lo_hex, hi_hex)) = cols.next().and_then(|r| r.split_once('-')) else {
                continue;
            };
            let Some(perms) = cols.next() else {
                continue;
            };
            let Ok(lo) = u64::from_str_radix(lo_hex, 16) else {
                continue;
            };
            let Ok(hi) = u64::from_str_radix(hi_hex, 16) else {
                continue;
            };
            if lo == BASE && hi == BASE + PIECE1_LEN {
                assert_eq!(perms, "r--s", "piece 1 should already be protected R");
                saw_piece1 = true;
            }
            if lo == PIECE3_VA && hi == PIECE3_VA + PAGE_SIZE {
                assert_eq!(perms, "rw-s", "piece 3 must remain untouched RW");
                saw_piece3 = true;
            }
        }
        assert!(saw_piece1, "missing piece 1 mapping in /proc/{pid}/maps");
        assert!(saw_piece3, "missing piece 3 mapping in /proc/{pid}/maps");

        drop(stub);
        plat.unmap(space, GuestRange::new(BASE, TOTAL_LEN))
            .expect("cleanup unmap");
        plat.destroy_address_space(space).expect("destroy space");
        drop(plat);
        assert_pid_fully_reaped(pid);
        host.release_region(reg3.id).expect("release reg3");
        host.release_region(reg1.id).expect("release reg1");
    }
}
