//! Position-independent AArch64 stub assembly code embedded into a sealed
//! read+exec `memfd` and shared across all arm64 systrap stub processes.

use core::arch::global_asm;
use core::mem::offset_of;

use rvisor_kernel_abi::signal::SIGCHLD;
use rvisor_kernel_arch::Regs;

use super::super::common::{
    CMD_CLOSE, CMD_DRAIN_KICK, CMD_GET_FP, CMD_MMAP, CMD_MMAP_FD, CMD_MMAP_INSTALL, CMD_MPROTECT,
    CMD_MPROTECT_BATCH, CMD_MUNMAP, CMD_RESUME, CMD_SET_FP, EXIT_FAULT, EXIT_KICKED, EXIT_SIGNAL,
    EXIT_SYSCALL, MAP_ANON_FIXED, MAP_SHARED_FIXED, MSG_PEEK_DONTWAIT, PROT_R, PROT_RW, PROT_RX,
    SECCOMP_FILTER_FLAG_NEW_LISTENER, SECCOMP_SET_MODE_FILTER, SI_CODE_SYS_SECCOMP,
    STATE_STUB_DEAD, STATE_STUB_EXIT, STATE_STUB_READY, STATE_STUB_RUNNING, STATE_WARDEN_CMD,
    SockFilter, SockFprog,
};
use super::abi::{
    ALTSTACK_GUARD, ALTSTACK_SHIFT, ALTSTACK_SIZE, ALTSTACK_STRIDE, ALTSTACKS_OFFSET,
    EXIT_NOTIF_SYSCALL, FAKE_SIGFRAME_SIZE, GUEST_MASK_H0, GUEST_MASK_H1, GUEST_MASK_H2,
    GUEST_MASK_H3, KICK_SIG, MAX_VCPU_SLOTS, MM_REQ_OFFSET, MmReqPage, PROTECT_BATCH_MAX, RO_SIZE,
    SHM_OFFSET, SHM_SIZE, SLOT_RO_OFFSET, SLOT_RO_SHIFT, SLOT_SHM_OFFSET, SLOT_SHM_SHIFT,
    STUB_BASE_PROBES, STUB_BASE_SLOT_MASK, STUB_BASE_STEP_SHIFT, STUB_CODE_SIZE,
    STUB_MM_STACK_OFFSET, STUB_MM_STACK_SIZE, STUB_MM_STACK_TOP, STUB_REGION_SIZE, STUB_REPLY_FD,
    STUB_SOCK_FD, STUB_SPAWNER_STACK_OFFSET, STUB_SPAWNER_STACK_SIZE, STUB_SPAWNER_STACK_TOP,
    ShmControl, ShmHeader, SlotRo, SpawnRequest, UC_REGS, UC_RESERVED, UC_SIGMASK, VcpuShm,
};

unsafe extern "C" {
    pub(super) static __rvisor_arm64_stub_code_start: u8;
    pub(super) static __rvisor_arm64_stub_entry: u8;
    pub(super) static __rvisor_arm64_stub_mm_start: u8;
    pub(super) static __rvisor_arm64_stub_vcpu_start: u8;
    pub(super) static __rvisor_arm64_stub_vcpu_futex_ret: u8;
    pub(super) static __rvisor_arm64_stub_code_end: u8;
    pub(super) fn __rvisor_arm64_systrap_spawner_loop() -> !;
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
    "cmp w9, #{CMD_MPROTECT_BATCH}",
    "b.eq .Lst_arm64_mm_cmd_mprotect_batch",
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

    // --- CMD_MPROTECT_BATCH ---
    // `mm_arg0` = entry count (0..=PROTECT_BATCH_MAX) in stub-RO `MmReqPage::protect_batch`.
    ".Lst_arm64_mm_cmd_mprotect_batch:",
    "ldr x24, [x21, #{OFF_MM_ARG0}]",
    "cbz x24, .Lst_arm64_mm_reply_ok",
    "cmp x24, #{PROTECT_BATCH_MAX}",
    "b.hi .Lst_arm64_mm_batch_einval",
    "add x25, x21, #{OFF_MM_PROTECT_BATCH}",
    ".Lst_arm64_mm_mprotect_batch_loop:",
    "ldr x0, [x25, #0]",                    // addr
    "ldr x1, [x25, #8]",                    // len
    "ldr x2, [x25, #16]",                   // prot
    "mov x8, #226",                         // SYS_MPROTECT
    "svc #0",
    "cbnz x0, .Lst_arm64_mm_reply_ret",
    "add x25, x25, #24",
    "subs x24, x24, #1",
    "b.ne .Lst_arm64_mm_mprotect_batch_loop",
    "b .Lst_arm64_mm_reply_ok",
    ".Lst_arm64_mm_batch_einval:",
    "mov x0, #-22",                         // -EINVAL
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
    "cmp w9, #{SI_CODE_SYS_SECCOMP}",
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
    // Re-check stub-RO `spin_hint` each outer iteration so `Platform::quiesce`
    // clearing `spin_hint = 0` drops spinning vCPU threads into `FUTEX_WAIT` promptly.
    "ldr w13, [x21, #{OFF_SLOT_SPIN_HINT}]",
    "cbz w13, .Lst_arm64_cmd_futex_loop",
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
    ".globl __rvisor_arm64_stub_vcpu_futex_ret",
    ".hidden __rvisor_arm64_stub_vcpu_futex_ret",
    "__rvisor_arm64_stub_vcpu_futex_ret:",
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
    SI_CODE_SYS_SECCOMP = const SI_CODE_SYS_SECCOMP,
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
    CMD_MPROTECT_BATCH = const CMD_MPROTECT_BATCH,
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
    OFF_MM_PROTECT_BATCH = const offset_of!(MmReqPage, protect_batch),
    PROTECT_BATCH_MAX = const PROTECT_BATCH_MAX,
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
