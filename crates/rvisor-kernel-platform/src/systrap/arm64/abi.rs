//! Linux arm64 systrap virtual address layout, shared-memory ABI structs, and
//! compile-time layout assertions.

use core::mem::offset_of;
use core::sync::atomic::{AtomicU32, AtomicU64};

use rvisor_kernel_abi::signal::{
    SEGV_ACCERR, SEGV_MAPERR, SIGBUS, SIGCHLD, SIGFPE, SIGILL, SIGSEGV, SIGSYS, SIGTRAP,
};
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, FpState};

use super::super::common::{
    CmsgFdBuf, EpollEvent, MsgHdr, SeccompData, SeccompNotif, SockFilter, SockFprog,
};
use crate::sys;

// ---------------------------------------------------------------------------
// Stub virtual address layout inside ARM64_LAYOUT.stub_reserved
// ---------------------------------------------------------------------------

/// Base of `ARM64_LAYOUT.stub_reserved` (`0x0000_7f00_0000_0000`).
/// Probing 4096 slots at 256 MiB stride covers the lower 1 TiB
/// `[0x0000_7f00_0000_0000, 0x0000_8000_0000_0000)`, staying clear of arm64
/// PIE binaries (`0xaaaa_...`) and high libraries (`0xffff_...`).
pub(super) const STUB_RESERVED_START: u64 = ARM64_LAYOUT.stub_reserved.start;
/// 256 MiB stride (`1 << 28`) across 4096 aligned slots inside `stub_reserved`.
pub(super) const STUB_BASE_STEP_SHIFT: u32 = 28;
pub(super) const STUB_BASE_STEP: u64 = 1u64 << STUB_BASE_STEP_SHIFT;
pub(super) const STUB_BASE_SLOTS: u64 = 4096;
pub(super) const STUB_BASE_SLOT_MASK: u64 = STUB_BASE_SLOTS - 1;
/// Probe every 256 MiB slot before giving up.
pub(super) const STUB_BASE_PROBES: u64 = STUB_BASE_SLOTS;

/// Maximum vCPU threads (slots) per stub; a slot is bound to one vCPU until `destroy_vcpu` or
/// `reset_vcpu`.
pub(super) const MAX_VCPU_SLOTS: u64 = 1024;

/// Sealed read+exec PIC stub code mapping (`+0x00000..+0x04000`, 16 KiB).
pub(super) const STUB_CODE_OFFSET: u64 = 0x0_0000;
pub(super) const STUB_CODE_SIZE: u64 = 0x0_4000;
/// Stub read-only memfd at `+0x04000`: the global [`MmReqPage`] followed by one
/// 128-byte [`SlotRo`] per vCPU slot.
pub(super) const MM_REQ_OFFSET: u64 = 0x0_4000;
pub(super) const MM_REQ_SIZE: usize = 0x0_1000;
pub(super) const SLOT_RO_SHIFT: u32 = 7;
pub(super) const SLOT_RO_STRIDE: u64 = 1 << SLOT_RO_SHIFT;
pub(super) const SLOT_RO_OFFSET: u64 = MM_REQ_OFFSET + MM_REQ_SIZE as u64;
pub(super) const RO_SIZE: usize = MM_REQ_SIZE + (MAX_VCPU_SLOTS * SLOT_RO_STRIDE) as usize;
/// RW shared memfd: the global [`ShmControl`] page followed by one [`VcpuShm`] page per slot.
pub(super) const SHM_OFFSET: u64 = MM_REQ_OFFSET + RO_SIZE as u64;
pub(super) const SHM_GLOBAL_SIZE: usize = 0x0_1000;
pub(super) const SLOT_SHM_SHIFT: u32 = 12;
pub(super) const SLOT_SHM_STRIDE: u64 = 1 << SLOT_SHM_SHIFT;
pub(super) const SLOT_SHM_OFFSET: u64 = SHM_OFFSET + SHM_GLOBAL_SIZE as u64;
pub(super) const SHM_SIZE: usize = SHM_GLOBAL_SIZE + (MAX_VCPU_SLOTS * SLOT_SHM_STRIDE) as usize;
/// 4 KiB `PROT_NONE` guard page below the 32 KiB MM/bootstrap stack.
pub(super) const STUB_MM_STACK_OFFSET: u64 = SHM_OFFSET + SHM_SIZE as u64 + 0x1000;
pub(super) const STUB_MM_STACK_SIZE: u64 = 0x0_8000;
pub(super) const STUB_MM_STACK_TOP: u64 = STUB_MM_STACK_OFFSET + STUB_MM_STACK_SIZE;
/// 4 KiB `PROT_NONE` guard page below the 32 KiB spawner-thread stack.
pub(super) const STUB_SPAWNER_STACK_OFFSET: u64 = STUB_MM_STACK_TOP + 0x1000;
pub(super) const STUB_SPAWNER_STACK_SIZE: u64 = 0x0_8000;
pub(super) const STUB_SPAWNER_STACK_TOP: u64 = STUB_SPAWNER_STACK_OFFSET + STUB_SPAWNER_STACK_SIZE;
/// Per-slot `sigaltstack`s: slot `k` owns `[ALTSTACKS + k * 64 KiB, +64 KiB)`, a 4 KiB
/// `PROT_NONE` guard followed by a 60 KiB stack made RW (MM `mprotect`) when the slot spawns;
/// slot 0's is made RW by the stub bootstrap itself, so its spawn needs no MM RPC.
/// The signal handler recovers `k` from `sp`.
pub(super) const ALTSTACKS_OFFSET: u64 = 0x0100_0000;
pub(super) const ALTSTACK_SHIFT: u32 = 16;
pub(super) const ALTSTACK_STRIDE: u64 = 1 << ALTSTACK_SHIFT;
pub(super) const ALTSTACK_GUARD: u64 = 0x1000;
pub(super) const ALTSTACK_SIZE: u64 = ALTSTACK_STRIDE - ALTSTACK_GUARD;
/// Total virtual footprint of one stub process inside `stub_reserved` (80 MiB, reserved
/// `PROT_NONE` and populated lazily).
pub(super) const STUB_REGION_SIZE: u64 = ALTSTACKS_OFFSET + MAX_VCPU_SLOTS * ALTSTACK_STRIDE;
/// `rt_sigframe` (4,688 bytes) plus a 16-byte frame record, built by a freshly spawned
/// vCPU thread at the top of its altstack so its first `rt_sigreturn` enters the guest.
pub(super) const FAKE_SIGFRAME_SIZE: u64 = 4704;

/// 48-bit Linux arm64 `TASK_SIZE` (`1 << 48`).
pub(super) const LINUX_TASK_SIZE_MAX: u64 = 0x0001_0000_0000_0000;

/// Fixed file descriptor number inside the stub process for the Unix socketpair.
pub(super) const STUB_SOCK_FD: i32 = 3;
/// Stub fd of the MM reply memfd: installed during child bootstrap and never mapped in the
/// stub; the MM thread `pwrite64`s each MM status byte into it.
pub(super) const STUB_REPLY_FD: i32 = 4;
const _: () = assert!(STUB_SOCK_FD == 3 && STUB_REPLY_FD == 4);
/// Size of the MM reply memfd; the warden reads byte 0.
pub(super) const MM_REPLY_SIZE: usize = 4096;

/// Raw-cloned spawner thread stack geometry (4 KiB `PROT_NONE` guard + 16 KiB RW stack).
pub(super) const SPAWNER_GUARD_SIZE: usize = 4096;
pub(super) const SPAWNER_STACK_SIZE: usize = 16 * 1024;
pub(super) const SPAWNER_MAP_SIZE: usize = SPAWNER_GUARD_SIZE + SPAWNER_STACK_SIZE;

/// `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`.
pub(super) const CLONE_THREAD_FLAGS: usize = sys::CLONE_VM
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
pub(super) const CLONE_VCPU_FLAGS: usize =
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

/// Sentinel stored in `shm.boot_notif_fd` before Thread 1 publishes its `SECCOMP_FILTER_FLAG_NEW_LISTENER` fd.
pub(super) const BOOT_NOTIF_FD_PENDING: u32 = u32::MAX;

/// Guest `svc #0` with `args[0]_lo == -514 || -516` intercepted via `SECCOMP_RET_USER_NOTIF`
/// and interrupted cleanly with `KICK_SIG (64)` after `NotifWatcher` published `notif_gen == run_gen`.
pub(super) const EXIT_NOTIF_SYSCALL: u32 = 5;

/// Magic number for `struct esr_context` inside arm64 `sigcontext.__reserved`.
pub(super) const ESR_MAGIC: u32 = 0x4553_5201;

/// Asynchronous vCPU kick signal (`SIGRTMAX = 64`).
///
/// Using `SIGRTMAX (64)` ensures every synchronous fault/trap signal
/// (`SIGILL=4`, `SIGTRAP=5`, `SIGBUS=7`, `SIGFPE=8`, `SIGSEGV=11`, `SIGSYS=31`)
/// has BOTH `SYNCHRONOUS_MASK` priority AND a strictly lower signal number than
/// `KICK_SIG`, so an asynchronous kick can never preempt a synchronous fault or
/// syscall trap.
pub(super) const KICK_SIG: i32 = 64;
pub(super) const KICK_SIG_MASK: u64 = 1u64 << ((KICK_SIG - 1) as u32);

/// Bitmask of the 7 signals trapped by the stub while guest code executes:
/// `SIGILL(4) | SIGTRAP(5) | SIGBUS(7) | SIGFPE(8) | SIGSEGV(11) | SIGSYS(31) | KICK_SIG(64)`.
pub(super) const TRAPPED_SIGMASK: u64 = (1u64 << (SIGILL - 1))
    | (1u64 << (SIGTRAP - 1))
    | (1u64 << (SIGBUS - 1))
    | (1u64 << (SIGFPE - 1))
    | (1u64 << (SIGSEGV - 1))
    | (1u64 << (SIGSYS - 1))
    | KICK_SIG_MASK;

/// `ucontext.uc_sigmask` loaded atomically on `rt_sigreturn`: unmasks ONLY the
/// 7 trapped signals and keeps all other maskable signals blocked.
pub(super) const GUEST_BLOCKED_SIGMASK: u64 = !TRAPPED_SIGMASK;
pub(super) const GUEST_MASK_H0: u64 = GUEST_BLOCKED_SIGMASK & 0xffff;
pub(super) const GUEST_MASK_H1: u64 = (GUEST_BLOCKED_SIGMASK >> 16) & 0xffff;
pub(super) const GUEST_MASK_H2: u64 = (GUEST_BLOCKED_SIGMASK >> 32) & 0xffff;
pub(super) const GUEST_MASK_H3: u64 = (GUEST_BLOCKED_SIGMASK >> 48) & 0xffff;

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
pub(super) const UC_SIGMASK: usize = 40;
pub(super) const UC_REGS: usize = 184; // uc_mcontext (176) + regs[0] (8)
pub(super) const UC_RESERVED: usize = 464; // uc_mcontext (176) + __reserved (288)

pub(super) const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;

/// `SECCOMP_RET_TRAP | tag` codes delivered in `siginfo.si_errno` for sign-extended
/// and zero-extended `-514` (`-ERESTARTNOHAND`) / `-516` (`-ERESTART_RESTARTBLOCK`).
/// Keeping these on `SECCOMP_RET_TRAP` preserves the fast path AND beats outer
/// container `SECCOMP_RET_ERRNO` filters (`0x0003_0000 < 0x0005_0000`).
pub(super) const TRAP_DATA_NORMAL: u32 = 0;
pub(super) const TRAP_DATA_NEG_514: u32 = 1;
pub(super) const TRAP_DATA_ZERO_514: u32 = 2;
pub(super) const TRAP_DATA_NEG_516: u32 = 3;
pub(super) const TRAP_DATA_ZERO_516: u32 = 4;

pub(super) const NOTIF_TOKEN_NONE: u64 = 0;
pub(super) const NOTIF_SHUTDOWN_TOKEN: u64 = u64::MAX;

pub(super) const MAX_BPF_INSNS: usize = 64;
pub(super) const NOCLONE_BPF_INSNS: usize = 16;

/// Minimal syscall allowlist for vCPU-filtered threads inside `[vcpu_start + 4 .. code_end)`.
/// Zero MM, fd, or exec syscalls are allowed. Besides these, the vCPU filter admits only
/// `clone(CLONE_VCPU_FLAGS, ..)`, `prctl(PR_SET_PDEATHSIG, SIGKILL)` and
/// `seccomp(SECCOMP_SET_MODE_FILTER, 0, ..)` for the spawner and the first instructions of a
/// fresh vCPU thread, which then stacks the no-clone filter that kills all three.
pub(super) const VCPU_ALLOWED_SYSCALLS: &[u32] = &[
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
pub(super) const MM_ALLOWED_SYSCALLS: &[u32] = &[
    sys::SYS_FUTEX as u32,      // 98
    sys::SYS_MMAP as u32,       // 222
    sys::SYS_MPROTECT as u32,   // 226
    sys::SYS_MUNMAP as u32,     // 215
    sys::SYS_RECVMSG as u32,    // 212
    sys::SYS_CLOSE as u32,      // 57
    sys::SYS_DUP3 as u32,       // 24 (move a received backing fd into the fd cache)
    sys::SYS_EXIT_GROUP as u32, // 94
];

/// First stub fd number of the backing-fd cache (fds `FD_CACHE_BASE..+FD_CACHE_SLOTS`).
pub(super) const FD_CACHE_BASE: u64 = 16;
pub(super) const FD_CACHE_SLOTS: usize = 64;

/// Spawn sequence number of slot 0, the first spawn of every stub.
pub(super) const SLOT0_SPAWN_SEQ: u32 = 1;

/// Live handover state machine for [`StubProcess::handover_state`].
pub(super) const HANDOVER_IDLE: u8 = 0;
pub(super) const HANDOVER_EXPORTING: u8 = 1;
pub(super) const HANDOVER_FENCED: u8 = 2;
pub(super) const HANDOVER_ABORTING: u8 = 3;
pub(super) const HANDOVER_COMMITTED: u8 = 4;
pub(super) const HANDOVER_STAGED: u8 = 5;
pub(super) const HANDOVER_DESTROYING: u8 = 6;

/// Maximum `mprotect` entries executed per `CMD_MPROTECT_BATCH` MM RPC.
/// `64 * 24 = 1,536` bytes (`0x0600`), fitting inside the 4 KiB stub-RO [`MmReqPage`]
/// starting at offset `0x200`. Capping at 64 entries keeps each batch (~22 µs on arm64)
/// well below the default 50 µs `spin_ns` adaptive spin budget so the warden catches the
/// reply without triggering a `futex_wait` / `SpinBackoff::miss()` penalty (benchmarked
/// ~1.94x speedup at 128–256 ranges vs ~1.18x with 128 entries).
pub(super) const PROTECT_BATCH_MAX: usize = 64;

/// One `(addr, len, prot)` operation inside [`MmReqPage::protect_batch`].
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct ProtectBatchEntry {
    pub(super) addr: u64,
    pub(super) len: u64,
    pub(super) prot: u64,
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
pub(super) struct MmReqPage {
    // Cache line 0 (0x000..0x080, 128-byte aligned for Apple Silicon / ARMv8): MM RPC inputs
    pub(super) mm_seq: AtomicU32,
    pub(super) mm_cmd: u32,
    /// Non-zero: the MM thread spins (up to `spin_ticks`) before sleeping for the next request.
    pub(super) mm_spin_hint: AtomicU32,
    pub(super) _pad0: u32,
    pub(super) spin_ticks: u64,
    pub(super) mm_arg0: u64,
    pub(super) mm_arg1: u64,
    pub(super) mm_arg2: u64,
    pub(super) mm_arg3: u64,
    pub(super) mm_arg4: u64,
    pub(super) mm_arg5: u64,
    /// Relative timeout (`struct timespec`) for MM-thread `FUTEX_WAIT` lifeline probing.
    /// Zero (`0, 0`) disables the timeout (traditional `PR_SET_PDEATHSIG` mode).
    pub(super) lifeline_tv_sec: i64,
    pub(super) lifeline_tv_nsec: i64,
    pub(super) _pad_cl0: [u8; 0x28],

    // Cache line 1 (0x080..0x100): spawner-thread request
    pub(super) spawn_seq: AtomicU32,
    pub(super) spawn_slot: u32,
    pub(super) stub_pid: u32,
    pub(super) _pad_cl1: [u8; 0x74],

    // 0x100..0x190: no-clone filter every spawned vCPU thread installs on itself
    pub(super) noclone_fprog: SockFprog,
    pub(super) noclone_filters: [SockFilter; NOCLONE_BPF_INSNS],
    pub(super) _pad_before_batch: [u8; 0x200 - 0x190],

    // 0x200..0x800: `CMD_MPROTECT_BATCH` entries (64 * 24 = 1,536 bytes)
    pub(super) protect_batch: [ProtectBatchEntry; PROTECT_BATCH_MAX],
    pub(super) _pad_tail: [u8; MM_REQ_SIZE - (0x200 + PROTECT_BATCH_MAX * 24)],
}

/// Per-slot stub-RO `USER_NOTIF` handoff and `spin_hint` (warden + `NotifWatcher` RW).
#[repr(C, align(128))]
pub(super) struct SlotRo {
    pub(super) run_gen: AtomicU64,
    pub(super) notif_gen: AtomicU64,
    pub(super) notif_x0: u64,
    pub(super) notif_pc: u64,
    /// Like `MmReqPage::mm_spin_hint`, for this slot's wait after its next exit.
    pub(super) spin_hint: AtomicU32,
    pub(super) _pad: [u8; 0x5c],
}

/// Command/handshake header shared by the global [`ShmControl`] and every [`VcpuShm`].
#[repr(C)]
pub(super) struct ShmHeader {
    pub(super) state: AtomicU32,
    pub(super) stub_sleeping: AtomicU32,
    pub(super) warden_sleeping: AtomicU32,
    pub(super) cmd: u32,
    pub(super) stub_base: u64,
    pub(super) rpc_ret: i64,
    pub(super) stub_err: i64,
}

/// Global RW shared-memory page (boot handshake, MM and spawn channels, BPF templates).
///
/// Accessed exclusively through raw pointers (`&raw const`/`&raw mut` + volatile
/// reads/writes for non-atomic fields, and `raw_atomic(&raw const (*ptr).field)`
/// for atomic words) — never via `&mut ShmControl` or `&ShmControl`.
#[repr(C, align(4096))]
pub(super) struct ShmControl {
    // Cache line 0 (0x000..0x080): boot handshake & bootstrap notif_fd handoff
    pub(super) hdr: ShmHeader,
    pub(super) boot_notif_fd: AtomicU32,
    pub(super) _pad_cl0: [u8; 0x54],

    // Cache line 1 (0x080..0x100): MM-thread response channel
    pub(super) mm_ack_seq: AtomicU32,
    pub(super) mm_sleeping: AtomicU32,
    pub(super) mm_warden_sleeping: AtomicU32,
    pub(super) _pad_mm0: u32,
    pub(super) _pad_mm_ret: i64,
    pub(super) mm_err: i64,
    pub(super) _pad_mm1: [u8; 0x60],

    // Cache line 2 (0x100..0x180): spawner-thread response channel
    pub(super) spawn_ack_seq: AtomicU32,
    pub(super) spawn_warden_sleeping: AtomicU32,
    pub(super) spawn_ret: i64,
    pub(super) _pad_spawn: [u8; 0x70],

    // Pre-built seccomp BPF programs installed during bootstrap (0x180..0x5a0).
    // Linux copies each filter into kernel memory before any guest instruction executes.
    pub(super) vcpu_bpf_fprog: SockFprog,
    pub(super) vcpu_bpf_filters: [SockFilter; MAX_BPF_INSNS],
    pub(super) mm_bpf_fprog: SockFprog,
    pub(super) mm_bpf_filters: [SockFilter; MAX_BPF_INSNS],
}

/// Per-slot RW page owned by one vCPU thread (registers, trap metadata, FP transfer).
#[repr(C, align(4096))]
pub(super) struct VcpuShm {
    pub(super) hdr: ShmHeader,
    pub(super) _pad_hdr: [u8; 0x100 - 0x28],

    // 0x100..0x180: signal / fault metadata
    pub(super) sig_exit_kind: u32,
    pub(super) sig_signo: i32,
    pub(super) sig_code: i32,
    pub(super) sig_arch: u32,
    pub(super) sig_addr: u64,
    pub(super) sig_esr: u64,
    pub(super) sig_errno: i32,
    pub(super) _pad_sig_u32: u32,
    pub(super) _pad_sig: [u8; 0x58],

    // Guest general registers + TPIDR_EL0 + orig_x0 (0x180..0x2a0, 288 bytes)
    pub(super) regs: Regs,
    pub(super) _pad_after_regs: [u8; 0x60],

    // 528-byte FPSIMD transfer buffer (0x300..0x510; used ONLY on GET_FP/SET_FP)
    pub(super) fp_buf: [u8; FpState::SIZE],
    pub(super) _pad_after_fp: [u8; 0x1000 - (0x300 + FpState::SIZE)],
}

/// Request block shared between callers and the raw-cloned process-lifetime
/// stub spawner thread (`__rvisor_arm64_systrap_spawner_loop`).
#[repr(C)]
pub(super) struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    pub(super) state: AtomicU32,
    pub(super) warden_pid: i32,
    pub(super) code_fd: i32,
    pub(super) mm_req_fd: i32,
    pub(super) shm_fd: i32,
    pub(super) parent_sock_fd: i32,
    pub(super) child_sock_fd: i32,
    pub(super) reply_fd: i32,
    pub(super) max_fd_fallback: u32,
    /// Non-zero: skip `PR_SET_PDEATHSIG(SIGKILL)` and `getppid() == warden_pid` in the
    /// stub leader so the stub can outlive its spawning warden during live handover.
    pub(super) skip_pdeathsig: u32,
    pub(super) probe_start_slot: u64,
    pub(super) entry_off: u64,
    pub(super) result: isize,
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
    assert!(core::mem::size_of::<ProtectBatchEntry>() == 24);
    assert!(offset_of!(ProtectBatchEntry, addr) == 0);
    assert!(offset_of!(ProtectBatchEntry, len) == 8);
    assert!(offset_of!(ProtectBatchEntry, prot) == 16);
    assert!(offset_of!(MmReqPage, protect_batch) == 0x200);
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
