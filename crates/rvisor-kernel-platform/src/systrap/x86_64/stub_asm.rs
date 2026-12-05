//! Position-independent x86-64 stub machine code (copied into sealed memfd)
//! and raw-cloned spawner loop.

use core::arch::global_asm;
use core::mem::offset_of;

use rvisor_kernel_arch::x86_64::{USER_CS, USER_DS, UserRegs, eflags};

use super::super::common::{
    CMD_DRAIN_KICK, CMD_GET_FP, CMD_MMAP, CMD_MPROTECT, CMD_MUNMAP, CMD_RESUME, CMD_SET_FP,
    EXIT_FAULT, EXIT_KICKED, EXIT_SIGNAL, EXIT_SYSCALL, MAP_ANON_FIXED, MAP_RESERVE_FLAGS,
    MAP_SHARED_FIXED, MSG_PEEK_DONTWAIT, PROT_R, PROT_RW, PROT_RX, SI_CODE_SYS_SECCOMP,
    STATE_STUB_DEAD, STATE_STUB_EXIT, STATE_STUB_READY, STATE_STUB_RUNNING, STATE_WARDEN_CMD,
    SockFilter, SockFprog,
};
use super::abi::{
    ALTSTACK_ARRAY_SIZE, ALTSTACK_GUARD, ALTSTACK_OFFSET, ALTSTACK_SHIFT, ALTSTACK_STRIDE,
    AUDIT_ARCH_X86_64, BOOT_SIG, CMD_CLONE_VCPU, CMD_CLOSE, CMD_MMAP_FD, CMD_MMAP_INSTALL,
    EXIT_SYSCALL_PATCHED, FP_BUF_MAX, FP_RANGES, GUEST_BLOCKED_SIGMASK, KICK_SIG, KICK_SIG_MASK,
    LINUX_TASK_SIZE_MAX, MAP_ANON_FIXED_NORESERVE, MAX_MPROTECT_BATCH, MAX_VCPU_THREADS,
    MM_CMD_MPROTECT_BATCH, MM_REQ_OFFSET, MM_REQ_SIZE, MmReqPage, PROC_SHM_OFFSET, ProcShm,
    RESET_SIG_SKIP_MASK, RW_SHM_SIZE, STUB_BASE_PROBES, STUB_BASE_SLOT_MASK, STUB_BASE_STEP_SHIFT,
    STUB_CODE_OFFSET, STUB_CODE_SIZE, STUB_MM_STACK_OFFSET, STUB_MM_STACK_SIZE, STUB_MM_STACK_TOP,
    STUB_REGION_SIZE, STUB_REPLY_FD, STUB_RESERVED_START, STUB_SOCK_FD, SpawnRequest, UC_CSGSFS,
    UC_EFL, UC_ERR, UC_FPREGS, UC_R8, UC_R9, UC_R10, UC_R11, UC_R12, UC_R13, UC_R14, UC_R15,
    UC_RAX, UC_RBP, UC_RBX, UC_RCX, UC_RDI, UC_RDX, UC_RIP, UC_RSI, UC_RSP, UC_SIGMASK, UC_TRAPNO,
    UT_SHM_OFF_MASK, UT_STACK_TOP, UT_TRAMP_OFFSET, UT_TRAMP_SIZE, VCPU_CLONE_FLAGS,
    VCPU_SHM_OFFSET, VcpuShm, X86_TRAP_PF,
};

unsafe extern "C" {
    pub(super) static __rvisor_stub_code_start: u8;
    pub(super) static __rvisor_stub_ut_entry: u8;
    pub(super) static __rvisor_stub_ut_fallback: u8;
    pub(super) static __rvisor_stub_ut_tail: u8;
    pub(super) static __rvisor_stub_ut_slow_resume: u8;
    pub(super) static __rvisor_stub_ut_tail_end: u8;
    pub(super) static __rvisor_stub_entry: u8;
    pub(super) static __rvisor_stub_mm_start: u8;
    pub(super) static __rvisor_stub_vcpu_start: u8;
    pub(super) static __rvisor_stub_vcpu_futex_ret: u8;
    pub(super) static __rvisor_stub_code_end: u8;
    pub(super) fn __rvisor_systrap_spawner_loop() -> !;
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

    // 1b. Reset hardware guest FP/vector registers (x87, SSE, AVX, AVX-512, APX) to the
    //     architectural initial state (`FCW=0x037f`, `MXCSR=0x1f80`, all vector regs zero)
    //     BEFORE cloning slot 0 so every freshly cloned vCPU thread (slot 0 and slots 1+)
    //     inherits clean default FP state matching `HostXsave::init_image()`.
    //     Reserve the full `FP_BUF_MAX` (3072 B, 64-byte aligned) on the 32 KiB MM stack:
    //     hardware `xrstor64` (e.g. AMD Zen 4 AVX-512) validates page permissions across
    //     the full RFBM extent even when `XSTATE_BV == 0`, so a 576-byte buffer at the
    //     top of `STUB_MM_STACK` would fault on the upper guard page.
    "sub rsp, {FP_BUF_MAX}",        // 64-byte aligned (3072 = 48 * 64) for xrstor64
    "mov rdi, rsp",
    "xor eax, eax",
    "mov ecx, 72",                  // zero legacy + 64-byte XSAVE header (576 bytes)
    "rep stosq",
    "mov word ptr [rsp + 0], 0x037f",  // FCW = DEFAULT_FCW
    "mov eax, 0x1f80",                 // MXCSR = DEFAULT_MXCSR
    "and eax, dword ptr [r15 + {OFF_MM_MXCSR_MASK}]",
    "mov dword ptr [rsp + 24], eax",
    "cmp dword ptr [r15 + {OFF_MM_HAS_XSAVE}], 0",
    "je .Lst_boot_fxrstor",
    "mov eax, dword ptr [r15 + {OFF_MM_FP_GUEST_MASK}]",
    "mov edx, dword ptr [r15 + {OFF_MM_FP_GUEST_MASK} + 4]",
    "xrstor64 [rsp]",
    "jmp .Lst_boot_fp_done",
    ".Lst_boot_fxrstor:",
    "fxrstor64 [rsp]",
    ".Lst_boot_fp_done:",
    "add rsp, {FP_BUF_MAX}",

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
    "cmp eax, {MM_CMD_MPROTECT_BATCH}",
    "je .Lst_mm_cmd_mprotect_batch",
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

    // --- MM_CMD_MPROTECT_BATCH ---
    // mm_arg0 = count (<= MAX_MPROTECT_BATCH); entries live in RO `MmReqPage::mprotect_batch`.
    ".Lst_mm_cmd_mprotect_batch:",
    "mov r13, qword ptr [r15 + {OFF_MM_ARG0}]",
    "cmp r13, {MAX_MPROTECT_BATCH}",
    "ja .Lst_mm_batch_inval",
    "test r13, r13",
    "jz .Lst_mm_batch_done",
    "lea rbp, [r15 + {OFF_MM_MPROTECT_BATCH}]",
    ".Lst_mm_batch_loop:",
    "mov eax, 10",                                  // SYS_MPROTECT
    "mov rdi, qword ptr [rbp + 0]",                 // addr
    "mov rsi, qword ptr [rbp + 8]",                 // len
    "mov rdx, qword ptr [rbp + 16]",                // prot
    "syscall",
    "test rax, rax",
    "jnz .Lst_mm_err",
    "add rbp, 24",
    "dec r13",
    "jnz .Lst_mm_batch_loop",
    ".Lst_mm_batch_done:",
    "xor eax, eax",
    "jmp .Lst_mm_ok",
    ".Lst_mm_batch_inval:",
    "mov rax, -22",                                 // -EINVAL
    "jmp .Lst_mm_err",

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
    ".globl __rvisor_stub_vcpu_futex_ret",
    "__rvisor_stub_vcpu_futex_ret:",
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
    SYS_SECCOMP = const SI_CODE_SYS_SECCOMP,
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
    MM_CMD_MPROTECT_BATCH = const MM_CMD_MPROTECT_BATCH,
    MAX_MPROTECT_BATCH = const MAX_MPROTECT_BATCH,
    FP_BUF_MAX = const FP_BUF_MAX,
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
    OFF_MM_HAS_XSAVE = const offset_of!(MmReqPage, has_xsave),
    OFF_MM_MXCSR_MASK = const offset_of!(MmReqPage, mxcsr_mask),
    OFF_MM_FP_GUEST_MASK = const offset_of!(MmReqPage, fp_guest_mask),
    OFF_MM_MPROTECT_BATCH = const offset_of!(MmReqPage, mprotect_batch),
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
