//! arm64 `SeccompTrapPlatform` trap-cost split and syscall-site patching ceiling.
//!
//! One optimised invocation measures, on the same host, the parts of the arm64
//! `SECCOMP_RET_TRAP` round trip separately and the whole:
//! - `svc #0` `getpid` with no extra filter, with a one-instruction allow filter, and with
//!   one and two filters shaped like the vCPU filter but returning `ALLOW`;
//! - `SIGSYS` delivery and `rt_sigreturn` under the vCPU-shaped filter to a handler that does
//!   nothing, and to one that does the real stub handler's register work minus the hand-off,
//!   each with and without the guest writing NEON (and, where present, SVE) registers;
//! - the shared-memory hand-off alone (two processes, no signal), spinning and futex;
//! - a patched-site prototype: the guest's `svc #0` replaced by `b` into a trampoline that
//!   takes the hand-off directly (see `docs/designs/k3-patching-arm64.md` for what it is not);
//! - the full `SeccompTrapPlatform::run` round trip, spinning and futex.
//!
//! Every part that installs a filter or a handler runs in a child process it creates and reaps.
//!
//! `cargo bench -p rvisor-kernel-platform --bench trap_split`

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn main() {
    eprintln!("trap_split benchmark requires Linux aarch64");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    arm64::run();
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod arm64 {
    use core::arch::{asm, global_asm};
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use rvisor_kernel_arch::Arch;
    use rvisor_kernel_arch::arm64::Arm64;
    use rvisor_kernel_core::{
        Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, VcpuConfig, VcpuId,
    };
    use rvisor_kernel_platform::{LinuxHost, SeccompTrapConfig, SeccompTrapPlatform};

    const SYS_SIGALTSTACK: u64 = 132;
    const SYS_KILL: u64 = 129;
    const SYS_RT_SIGACTION: u64 = 134;
    const SYS_RT_SIGPROCMASK: u64 = 135;
    const SYS_RT_SIGTIMEDWAIT: u32 = 137;
    const SYS_RT_SIGRETURN: u32 = 139;
    const SYS_PRCTL: u64 = 167;
    const SYS_GETPID: u64 = 172;
    const SYS_EXIT_GROUP: u64 = 94;
    const SYS_FUTEX: u64 = 98;
    const SYS_MUNMAP: u64 = 215;
    const SYS_CLONE: u64 = 220;
    const SYS_MMAP: u64 = 222;
    const SYS_MPROTECT: u64 = 226;
    const SYS_WAIT4: u64 = 260;
    const SYS_SECCOMP: u64 = 277;

    const PROT_READ: u64 = 1;
    const PROT_WRITE: u64 = 2;
    const PROT_EXEC: u64 = 4;
    const MAP_SHARED: u64 = 0x01;
    const MAP_PRIVATE: u64 = 0x02;
    const MAP_FIXED: u64 = 0x10;
    const MAP_ANONYMOUS: u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
    const SIGCHLD: u64 = 17;
    const SIGKILL: u64 = 9;
    const SIGSYS: u64 = 31;
    const WNOHANG: u64 = 1;
    const SA_SIGINFO: u64 = 0x4;
    const SA_ONSTACK: u64 = 0x0800_0000;
    const SA_RESTART: u64 = 0x1000_0000;
    const SA_RESTORER: u64 = 0x0400_0000;
    const PR_SET_NO_NEW_PRIVS: u64 = 38;
    const SECCOMP_SET_MODE_FILTER: u64 = 1;
    const FUTEX_WAIT: u64 = 0;
    const FUTEX_WAKE: u64 = 1;

    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
    const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_JMP_JGE_K: u16 = 0x35;
    const BPF_RET_K: u16 = 0x06;

    const AT_HWCAP: u64 = 16;
    const AT_HWCAP2: u64 = 26;
    const HWCAP_ATOMICS: u64 = 1 << 8;
    const HWCAP_SVE: u64 = 1 << 22;
    const HWCAP2_SME: u64 = 1 << 23;

    /// The seven signals the real stub traps; everything else stays blocked while the guest runs.
    const TRAPPED_SIGMASK: u64 =
        (1 << 3) | (1 << 4) | (1 << 6) | (1 << 7) | (1 << 10) | (1 << 30) | (1 << 63);
    const GUEST_BLOCKED_SIGMASK: u64 = !TRAPPED_SIGMASK;

    const CODE_SIZE: u64 = 0x4000;
    const DATA_OFF: u64 = 0x1_0000;
    const ALT_OFF: u64 = 0x2_0000;
    const ALT_SIZE: u64 = 0x1_0000;
    const REGION_SIZE: u64 = 0x4_0000;
    const REGION_CANDIDATES: [u64; 4] = [
        0x0000_0010_0000_0000,
        0x0000_0020_0000_0000,
        0x0000_0030_0000_0000,
        0x0000_0040_0000_0000,
    ];

    const D_STATE: usize = 0x000;
    const D_WARDEN_SLEEPING: usize = 0x008;
    const D_STUB_SLEEPING: usize = 0x00C;
    const D_CMD: usize = 0x010;
    const D_SPIN_TICKS: usize = 0x018;
    const D_ITERS: usize = 0x020;
    const D_BATCHES: usize = 0x028;
    const D_FPMODE: usize = 0x030;
    const D_HMODE: usize = 0x038;
    const D_RECORD: usize = 0x040;
    const D_DONE: usize = 0x048;
    const D_TRAPS: usize = 0x050;
    const D_GMASK: usize = 0x058;
    const D_LOCK: usize = 0x060;
    const D_NREC: usize = 0x068;
    const D_SIG: usize = 0x080;
    const D_SR_BATCH: usize = 0x0A0;
    const D_SR_LEFT: usize = 0x0A8;
    const D_SR_T0: usize = 0x0B0;
    const FRAME_SIZE: usize = 4688;
    const FRAME_PC: usize = 128 + UC_REGS + 256;
    const D_REGS: usize = 0x100;
    const D_REGS_TPIDR: usize = D_REGS + 272;
    const D_REGS_ORIG_X0: usize = D_REGS + 280;
    const D_FAKEUC: usize = 0x300;
    const D_TICKS: usize = 0x500;
    const D_FRAME: usize = 0x700;
    const MAX_BATCHES: usize = 64;
    const REGS_WORDS: usize = 36;

    const STATE_WARDEN_CMD: u32 = 2;
    const STATE_STUB_RUNNING: u32 = 3;
    const STATE_STUB_EXIT: u32 = 4;
    const CMD_RESUME: u32 = 1;
    const CMD_EXIT: u32 = 99;

    const UC_SIGMASK: usize = 40;
    const UC_REGS: usize = 184;
    const UC_RESERVED: usize = 464;

    const BATCHES: usize = 15;
    const KERNEL_ITERS: u64 = 20_000;
    const SPIN_ITERS: u64 = 20_000;
    const FUTEX_ITERS: u64 = 1_000;
    const CHILD_TIMEOUT: Duration = Duration::from_secs(60);
    const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

    global_asm!(
        ".pushsection .text.rvisor_trap_split,\"ax\",@progbits",
        ".arch_extension lse",
        ".arch_extension sve",
        ".balign 4096",
        ".globl __rvisor_ts_blob_start",
        ".hidden __rvisor_ts_blob_start",
        "__rvisor_ts_blob_start:",

        // Guest part: kernel-row loop. Batches of `iters` x (optional FP writes; mov x8; svc #0).
        ".globl __rvisor_ts_kloop",
        ".hidden __rvisor_ts_kloop",
        "__rvisor_ts_kloop:",
        "adr x19, __rvisor_ts_blob_start",
        "add x19, x19, #{DATA_PAGES}, lsl #12",
        "ldr x20, [x19, #{D_ITERS}]",
        "ldr x21, [x19, #{D_BATCHES}]",
        "ldr x22, [x19, #{D_FPMODE}]",
        "add x23, x19, #{D_TICKS}",
        ".Lts_k_batch:",
        "isb",
        "mrs x24, cntvct_el0",
        "mov x25, x20",
        ".Lts_k_iter:",
        "cbz x22, .Lts_k_svc",
        "cmp x22, #1",
        "b.ne .Lts_k_sve",
        ".irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
        "dup v\\n\\().2d, x25",
        ".endr",
        "b .Lts_k_svc",
        ".Lts_k_sve:",
        ".irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
        "dup z\\n\\().d, x25",
        ".endr",
        ".Lts_k_svc:",
        "mov x8, #{SYS_GETPID}",
        "svc #0",
        "subs x25, x25, #1",
        "b.ne .Lts_k_iter",
        "isb",
        "mrs x26, cntvct_el0",
        "sub x26, x26, x24",
        "str x26, [x23], #8",
        "subs x21, x21, #1",
        "b.ne .Lts_k_batch",
        "b __rvisor_ts_exit",

        // Guest part: one trapping svc whose frame the handler captures, then the
        // rt_sigreturn-only loop.
        ".globl __rvisor_ts_sr_capture",
        ".hidden __rvisor_ts_sr_capture",
        "__rvisor_ts_sr_capture:",
        "mov x8, #{SYS_GETPID}",
        "svc #0",
        "b __rvisor_ts_sr_main",

        // Guest part: patched-site prototype. The site was `svc #0`; it is now `b` to the trampoline.
        ".globl __rvisor_ts_pg_loop",
        ".hidden __rvisor_ts_pg_loop",
        "__rvisor_ts_pg_loop:",
        "mov x8, #{SYS_GETPID}",
        "b __rvisor_ts_pg_tramp",
        ".Lts_pg_ret:",
        "b __rvisor_ts_pg_loop",

        // Trampoline: x8 is the only register it may use until it has saved the rest.
        // 1. x8 specialisation: x8 must hold the site's syscall number, else take the slow path.
        // 2. one-register trylock (`swpal`): free = lock + 1, held = lock.
        // 3. save x0..x30, sp, pc (site + 4), nzcv, tpidr_el0 into the register area, hand off,
        //    restore everything but x8, release with `stur` at -1, put back x8 and branch back.
        "__rvisor_ts_pg_tramp:",
        "sub x8, x8, #{SYS_GETPID}",
        "cbnz x8, .Lts_pg_slow",
        "adr x8, __rvisor_ts_blob_start",
        "add x8, x8, #{DATA_PAGES}, lsl #12",
        "add x8, x8, #{D_LOCK}",
        "swpal x8, x8, [x8]",
        "tbz x8, #0, .Lts_pg_busy",
        "add x8, x8, #{LOCK_TO_REGS}",
        "stp x0, x1, [x8, #0]",
        "stp x2, x3, [x8, #16]",
        "stp x4, x5, [x8, #32]",
        "stp x6, x7, [x8, #48]",
        "stp x9, x10, [x8, #72]",
        "stp x11, x12, [x8, #88]",
        "stp x13, x14, [x8, #104]",
        "stp x15, x16, [x8, #120]",
        "stp x17, x18, [x8, #136]",
        "stp x19, x20, [x8, #152]",
        "stp x21, x22, [x8, #168]",
        "stp x23, x24, [x8, #184]",
        "stp x25, x26, [x8, #200]",
        "stp x27, x28, [x8, #216]",
        "stp x29, x30, [x8, #232]",
        "mov x9, #{SYS_GETPID}",
        "str x9, [x8, #64]",
        "mov x9, sp",
        "str x9, [x8, #248]",
        "adr x9, .Lts_pg_ret",
        "str x9, [x8, #256]",
        "mrs x9, nzcv",
        "str x9, [x8, #264]",
        "mrs x9, tpidr_el0",
        "str x9, [x8, #272]",
        "sub x20, x8, #{D_REGS}",
        "bl __rvisor_ts_handoff",
        "cmp w9, #{CMD_EXIT}",
        "b.eq __rvisor_ts_exit",
        "add x8, x20, #{D_REGS}",
        "ldr x9, [x8, #272]",
        "msr tpidr_el0, x9",
        "ldr x9, [x8, #264]",
        "msr nzcv, x9",
        "ldp x0, x1, [x8, #0]",
        "ldp x2, x3, [x8, #16]",
        "ldp x4, x5, [x8, #32]",
        "ldp x6, x7, [x8, #48]",
        "ldp x9, x10, [x8, #72]",
        "ldp x11, x12, [x8, #88]",
        "ldp x13, x14, [x8, #104]",
        "ldp x15, x16, [x8, #120]",
        "ldp x17, x18, [x8, #136]",
        "ldp x19, x20, [x8, #152]",
        "ldp x21, x22, [x8, #168]",
        "ldp x23, x24, [x8, #184]",
        "ldp x25, x26, [x8, #200]",
        "ldp x27, x28, [x8, #216]",
        "ldp x29, x30, [x8, #232]",
        "sub x8, x8, #{LOCK_TO_REGS}",
        "dmb ish",
        "stur x8, [x8, #-1]",
        "mov x8, #{SYS_GETPID}",
        "b .Lts_pg_ret",
        ".Lts_pg_busy:",
        "udf #1",
        ".Lts_pg_slow:",
        "add x8, x8, #{SYS_GETPID}",
        "svc #0",
        "b .Lts_pg_ret",

        // Stub window: the only place the vCPU-shaped filter allows syscalls from.
        ".balign 64",
        ".globl __rvisor_ts_win_start",
        ".hidden __rvisor_ts_win_start",
        "__rvisor_ts_win_start:",
        "udf #0",

        ".globl __rvisor_ts_restorer",
        ".hidden __rvisor_ts_restorer",
        "__rvisor_ts_restorer:",
        "mov x8, #{SYS_RT_SIGRETURN}",
        "svc #0",
        "udf #0",

        ".globl __rvisor_ts_exit",
        ".hidden __rvisor_ts_exit",
        "__rvisor_ts_exit:",
        "adr x9, __rvisor_ts_blob_start",
        "add x9, x9, #{DATA_PAGES}, lsl #12",
        "mov x10, #1",
        "str x10, [x9, #{D_DONE}]",
        "mov x0, #0",
        "mov x8, #{SYS_EXIT_GROUP}",
        "svc #0",
        "udf #0",

        // SIGSYS handler (x0 = signo, x1 = siginfo, x2 = ucontext), on the sigaltstack.
        // Mode 0 returns at once; mode 1 does the real stub handler's register work without the
        // hand-off: regs and siginfo out to shared memory, x0 = result, regs back, sigmask.
        ".globl __rvisor_ts_handler",
        ".hidden __rvisor_ts_handler",
        "__rvisor_ts_handler:",
        "adr x9, __rvisor_ts_blob_start",
        "add x9, x9, #{DATA_PAGES}, lsl #12",
        "ldr x10, [x9, #{D_TRAPS}]",
        "add x10, x10, #1",
        "str x10, [x9, #{D_TRAPS}]",
        "ldr x10, [x9, #{D_RECORD}]",
        "cbz x10, .Lts_h_mode",
        "str xzr, [x9, #{D_RECORD}]",
        "add x11, x2, #{UC_RESERVED}",
        "add x12, x9, #{D_FRAME}",
        "mov x13, #0",
        "mov x14, #0",
        ".Lts_h_rec:",
        "cmp x14, #32",
        "b.hs .Lts_h_rec_done",
        "add x15, x13, #8",
        "cmp x15, #4096",
        "b.hi .Lts_h_rec_done",
        "ldr w15, [x11, x13]",
        "add x16, x13, #4",
        "ldr w16, [x11, x16]",
        "stp w15, w16, [x12], #8",
        "add x14, x14, #1",
        "cbz w15, .Lts_h_rec_done",
        "cbz w16, .Lts_h_rec_done",
        "add x13, x13, x16",
        "b .Lts_h_rec",
        ".Lts_h_rec_done:",
        "str x14, [x9, #{D_NREC}]",
        ".Lts_h_mode:",
        "ldr x10, [x9, #{D_HMODE}]",
        "cbz x10, .Lts_h_ret",
        "cmp x10, #2",
        "b.eq .Lts_h_capture",
        "add x10, x2, #{UC_REGS}",
        "add x11, x9, #{D_REGS}",
        "mov x12, #17",
        ".Lts_h_out:",
        "ldp x13, x14, [x10], #16",
        "stp x13, x14, [x11], #16",
        "subs x12, x12, #1",
        "b.ne .Lts_h_out",
        "mrs x13, tpidr_el0",
        "str x13, [x9, #{D_REGS_TPIDR}]",
        "str xzr, [x9, #{D_REGS_ORIG_X0}]",
        "str w0, [x9, #{D_SIG}]",
        "ldr w13, [x1, #4]",
        "str w13, [x9, #{D_SIG_ERRNO}]",
        "ldr w14, [x1, #8]",
        "str w14, [x9, #{D_SIG_CODE}]",
        "ldr x15, [x1, #16]",
        "str x15, [x9, #{D_SIG_ADDR}]",
        "ldr w16, [x1, #28]",
        "str w16, [x9, #{D_SIG_ARCH}]",
        "cmp w0, #31",
        "b.ne .Lts_h_ret",
        "cmp w14, #1",
        "b.ne .Lts_h_ret",
        "mov x13, #1234",
        "str x13, [x9, #{D_REGS}]",
        "add x10, x9, #{D_REGS}",
        "add x11, x2, #{UC_REGS}",
        "mov x12, #17",
        ".Lts_h_in:",
        "ldp x13, x14, [x10], #16",
        "stp x13, x14, [x11], #16",
        "subs x12, x12, #1",
        "b.ne .Lts_h_in",
        "ldr x13, [x9, #{D_REGS_TPIDR}]",
        "msr tpidr_el0, x13",
        "ldr x13, [x9, #{D_GMASK}]",
        "str x13, [x2, #{UC_SIGMASK}]",
        ".Lts_h_ret:",
        "ret",
        // Mode 2: copy this rt_sigframe (siginfo at x1) to the bottom of the sigaltstack and
        // point its saved pc at the rt_sigreturn-only loop.
        ".Lts_h_capture:",
        "adr x11, __rvisor_ts_blob_start",
        "add x11, x11, #{ALT_PAGES}, lsl #12",
        "mov x10, x1",
        "mov x12, #{FRAME_PAIRS}",
        ".Lts_h_cap:",
        "ldp x13, x14, [x10], #16",
        "stp x13, x14, [x11], #16",
        "subs x12, x12, #1",
        "b.ne .Lts_h_cap",
        "adr x11, __rvisor_ts_blob_start",
        "add x11, x11, #{ALT_PAGES}, lsl #12",
        "adr x13, .Lts_sr_iter",
        "str x13, [x11, #{FRAME_PC}]",
        "ret",

        // rt_sigreturn alone: point sp at the captured frame and return into it; its pc brings
        // execution back here. Counters live in memory since every register comes from the frame.
        ".globl __rvisor_ts_sr_main",
        ".hidden __rvisor_ts_sr_main",
        "__rvisor_ts_sr_main:",
        "adr x19, __rvisor_ts_blob_start",
        "add x19, x19, #{DATA_PAGES}, lsl #12",
        ".Lts_sr_batch:",
        "ldr x20, [x19, #{D_SR_BATCH}]",
        "ldr x21, [x19, #{D_BATCHES}]",
        "cmp x20, x21",
        "b.hs __rvisor_ts_exit",
        "ldr x21, [x19, #{D_ITERS}]",
        "str x21, [x19, #{D_SR_LEFT}]",
        "isb",
        "mrs x22, cntvct_el0",
        "str x22, [x19, #{D_SR_T0}]",
        ".Lts_sr_iter:",
        "adr x19, __rvisor_ts_blob_start",
        "add x19, x19, #{DATA_PAGES}, lsl #12",
        "ldr x20, [x19, #{D_SR_LEFT}]",
        "cbz x20, .Lts_sr_batch_end",
        "sub x20, x20, #1",
        "str x20, [x19, #{D_SR_LEFT}]",
        "adr x9, __rvisor_ts_blob_start",
        "add x9, x9, #{ALT_PAGES}, lsl #12",
        "mov sp, x9",
        "mov x8, #{SYS_RT_SIGRETURN}",
        "svc #0",
        "udf #0",
        ".Lts_sr_batch_end:",
        "isb",
        "mrs x22, cntvct_el0",
        "ldr x23, [x19, #{D_SR_T0}]",
        "sub x22, x22, x23",
        "ldr x20, [x19, #{D_SR_BATCH}]",
        "add x24, x19, #{D_TICKS}",
        "str x22, [x24, x20, lsl #3]",
        "add x20, x20, #1",
        "str x20, [x19, #{D_SR_BATCH}]",
        "b .Lts_sr_batch",

        // Hand-off (x20 = data; clobbers x0..x5, x8..x13; returns w9 = command). Same protocol as
        // the real stub: publish STUB_EXIT, wake the warden if it sleeps, spin `spin_ticks` with
        // `yield`, then FUTEX_WAIT with the `stub_sleeping` Dekker check.
        ".globl __rvisor_ts_handoff",
        ".hidden __rvisor_ts_handoff",
        "__rvisor_ts_handoff:",
        "mov w9, #{STATE_STUB_EXIT}",
        "stlr w9, [x20]",
        "dmb ish",
        "ldr w10, [x20, #{D_WARDEN_SLEEPING}]",
        "cbz w10, .Lts_ho_wait",
        "mov x0, x20",
        "mov x1, #{FUTEX_WAKE}",
        "mov x2, #1",
        "mov x3, #0",
        "mov x4, #0",
        "mov x5, #0",
        "mov x8, #{SYS_FUTEX}",
        "svc #0",
        ".Lts_ho_wait:",
        "ldar w9, [x20]",
        "cmp w9, #{STATE_WARDEN_CMD}",
        "b.eq .Lts_ho_done",
        "ldr x12, [x20, #{D_SPIN_TICKS}]",
        "cbz x12, .Lts_ho_futex",
        "mrs x10, cntvct_el0",
        ".Lts_ho_outer:",
        "mov w13, #16",
        ".Lts_ho_inner:",
        "yield",
        "ldar w9, [x20]",
        "cmp w9, #{STATE_WARDEN_CMD}",
        "b.eq .Lts_ho_done",
        "subs w13, w13, #1",
        "b.ne .Lts_ho_inner",
        "mrs x11, cntvct_el0",
        "sub x11, x11, x10",
        "cmp x11, x12",
        "b.lo .Lts_ho_outer",
        ".Lts_ho_futex:",
        "ldar w9, [x20]",
        "cmp w9, #{STATE_WARDEN_CMD}",
        "b.eq .Lts_ho_done",
        "mov w10, #1",
        "add x11, x20, #{D_STUB_SLEEPING}",
        "stlr w10, [x11]",
        "dmb ish",
        "ldar w9, [x20]",
        "cmp w9, #{STATE_WARDEN_CMD}",
        "b.eq .Lts_ho_clear",
        "mov x0, x20",
        "mov x1, #{FUTEX_WAIT}",
        "mov w2, w9",
        "mov x3, #0",
        "mov x4, #0",
        "mov x5, #0",
        "mov x8, #{SYS_FUTEX}",
        "svc #0",
        "add x11, x20, #{D_STUB_SLEEPING}",
        "stlr wzr, [x11]",
        "b .Lts_ho_futex",
        ".Lts_ho_clear:",
        "add x11, x20, #{D_STUB_SLEEPING}",
        "stlr wzr, [x11]",
        ".Lts_ho_done:",
        "ldr w9, [x20, #{D_CMD}]",
        "mov w10, #{STATE_STUB_RUNNING}",
        "stlr w10, [x20]",
        "ret",

        // Hand-off alone: the stub side copies 272 bytes from a stand-in ucontext like the real
        // handler does, hands off, and copies them back. No signal anywhere.
        ".globl __rvisor_ts_hs_loop",
        ".hidden __rvisor_ts_hs_loop",
        "__rvisor_ts_hs_loop:",
        "adr x20, __rvisor_ts_blob_start",
        "add x20, x20, #{DATA_PAGES}, lsl #12",
        "add x22, x20, #{D_FAKEUC}",
        ".Lts_hs_top:",
        "mov x10, x22",
        "add x11, x20, #{D_REGS}",
        "mov x12, #17",
        ".Lts_hs_out:",
        "ldp x13, x14, [x10], #16",
        "stp x13, x14, [x11], #16",
        "subs x12, x12, #1",
        "b.ne .Lts_hs_out",
        "mrs x9, tpidr_el0",
        "str x9, [x20, #{D_REGS_TPIDR}]",
        "bl __rvisor_ts_handoff",
        "cmp w9, #{CMD_EXIT}",
        "b.eq __rvisor_ts_exit",
        "add x10, x20, #{D_REGS}",
        "mov x11, x22",
        "mov x12, #17",
        ".Lts_hs_in:",
        "ldp x13, x14, [x10], #16",
        "stp x13, x14, [x11], #16",
        "subs x12, x12, #1",
        "b.ne .Lts_hs_in",
        "ldr x9, [x20, #{D_REGS_TPIDR}]",
        "msr tpidr_el0, x9",
        "b .Lts_hs_top",
        "udf #0",
        ".globl __rvisor_ts_win_end",
        ".hidden __rvisor_ts_win_end",
        "__rvisor_ts_win_end:",
        ".globl __rvisor_ts_blob_end",
        ".hidden __rvisor_ts_blob_end",
        "__rvisor_ts_blob_end:",
        ".popsection",
        DATA_PAGES = const DATA_OFF >> 12,
        ALT_PAGES = const ALT_OFF >> 12,
        FRAME_PAIRS = const FRAME_SIZE / 16,
        FRAME_PC = const FRAME_PC,
        D_SR_BATCH = const D_SR_BATCH,
        D_SR_LEFT = const D_SR_LEFT,
        D_SR_T0 = const D_SR_T0,
        D_ITERS = const D_ITERS,
        D_BATCHES = const D_BATCHES,
        D_FPMODE = const D_FPMODE,
        D_TICKS = const D_TICKS,
        D_LOCK = const D_LOCK,
        D_REGS = const D_REGS,
        D_REGS_TPIDR = const D_REGS_TPIDR,
        D_REGS_ORIG_X0 = const D_REGS_ORIG_X0,
        D_DONE = const D_DONE,
        D_TRAPS = const D_TRAPS,
        D_RECORD = const D_RECORD,
        D_NREC = const D_NREC,
        D_FRAME = const D_FRAME,
        D_HMODE = const D_HMODE,
        D_GMASK = const D_GMASK,
        D_SIG = const D_SIG,
        D_SIG_ERRNO = const D_SIG + 4,
        D_SIG_CODE = const D_SIG + 8,
        D_SIG_ARCH = const D_SIG + 12,
        D_SIG_ADDR = const D_SIG + 16,
        D_WARDEN_SLEEPING = const D_WARDEN_SLEEPING,
        D_STUB_SLEEPING = const D_STUB_SLEEPING,
        D_SPIN_TICKS = const D_SPIN_TICKS,
        D_CMD = const D_CMD,
        D_FAKEUC = const D_FAKEUC,
        LOCK_TO_REGS = const D_REGS - D_LOCK - 1,
        UC_REGS = const UC_REGS,
        UC_RESERVED = const UC_RESERVED,
        UC_SIGMASK = const UC_SIGMASK,
        SYS_GETPID = const SYS_GETPID,
        SYS_RT_SIGRETURN = const SYS_RT_SIGRETURN,
        SYS_EXIT_GROUP = const SYS_EXIT_GROUP,
        SYS_FUTEX = const SYS_FUTEX,
        FUTEX_WAIT = const FUTEX_WAIT,
        FUTEX_WAKE = const FUTEX_WAKE,
        STATE_STUB_EXIT = const STATE_STUB_EXIT,
        STATE_WARDEN_CMD = const STATE_WARDEN_CMD,
        STATE_STUB_RUNNING = const STATE_STUB_RUNNING,
        CMD_EXIT = const CMD_EXIT,
    );

    unsafe extern "C" {
        static __rvisor_ts_blob_start: u8;
        static __rvisor_ts_blob_end: u8;
        static __rvisor_ts_kloop: u8;
        static __rvisor_ts_pg_loop: u8;
        static __rvisor_ts_win_start: u8;
        static __rvisor_ts_win_end: u8;
        static __rvisor_ts_restorer: u8;
        static __rvisor_ts_handler: u8;
        static __rvisor_ts_hs_loop: u8;
        static __rvisor_ts_sr_capture: u8;
    }

    fn sym(p: &u8) -> u64 {
        p as *const u8 as u64
    }

    fn blob_off(p: &u8) -> u64 {
        // SAFETY: taking the address of a linker symbol.
        sym(p) - sym(unsafe { &__rvisor_ts_blob_start })
    }

    #[inline(always)]
    fn sys(nr: u64, a: [u64; 6]) -> i64 {
        let ret: i64;
        // SAFETY: raw Linux syscall; callers pass arguments valid for `nr`.
        unsafe {
            asm!(
                "svc #0",
                in("x8") nr,
                inlateout("x0") a[0] => ret,
                in("x1") a[1],
                in("x2") a[2],
                in("x3") a[3],
                in("x4") a[4],
                in("x5") a[5],
                options(nostack),
            );
        }
        ret
    }

    fn exit_now(code: u64) -> ! {
        sys(SYS_EXIT_GROUP, [code, 0, 0, 0, 0, 0]);
        unreachable!()
    }

    fn cntvct() -> u64 {
        let v: u64;
        // SAFETY: reading the EL0-accessible virtual counter.
        unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nostack)) };
        v
    }

    fn cntfrq() -> u64 {
        let v: u64;
        // SAFETY: reading the EL0-accessible counter frequency.
        unsafe { asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack)) };
        v
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    fn ins(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
        SockFilter { code, jt, jf, k }
    }

    /// Same shape and hot-path length as `build_vcpu_bpf` in `systrap/arm64.rs`: arch check,
    /// exact stub window (`ip_hi`, `ip_lo` range) with a four-syscall allowlist, and for every
    /// other pc the `args[0]` `-514`/`-516` checks before `guest_action`.
    fn vcpu_shaped_filter(region: u64, guest_action: u32) -> Vec<SockFilter> {
        // SAFETY: taking the addresses of linker symbols.
        let (win_start, win_end) = unsafe {
            (
                region + blob_off(&__rvisor_ts_win_start),
                region + blob_off(&__rvisor_ts_win_end),
            )
        };
        let hi = (region >> 32) as u32;
        let lo_start = (win_start as u32).wrapping_add(4);
        let lo_end = win_end as u32;
        vec![
            ins(BPF_LD_W_ABS, 0, 0, 4),
            ins(BPF_JMP_JEQ_K, 0, 10, AUDIT_ARCH_AARCH64),
            ins(BPF_LD_W_ABS, 0, 0, 12),
            ins(BPF_JMP_JEQ_K, 0, 9, hi),
            ins(BPF_LD_W_ABS, 0, 0, 8),
            ins(BPF_JMP_JGE_K, 0, 7, lo_start),
            ins(BPF_JMP_JGE_K, 6, 0, lo_end),
            ins(BPF_LD_W_ABS, 0, 0, 0),
            ins(BPF_JMP_JEQ_K, 9, 0, SYS_RT_SIGRETURN),
            ins(BPF_JMP_JEQ_K, 8, 0, SYS_FUTEX as u32),
            ins(BPF_JMP_JEQ_K, 7, 0, SYS_RT_SIGTIMEDWAIT),
            ins(BPF_JMP_JEQ_K, 6, 0, SYS_EXIT_GROUP as u32),
            ins(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
            ins(BPF_LD_W_ABS, 0, 0, 16),
            ins(BPF_JMP_JEQ_K, 2, 0, (-514i32) as u32),
            ins(BPF_JMP_JEQ_K, 1, 0, (-516i32) as u32),
            ins(BPF_RET_K, 0, 0, guest_action),
            ins(BPF_RET_K, 0, 0, SECCOMP_RET_TRAP | 1),
            ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW),
        ]
    }

    struct Region {
        base: u64,
    }

    impl Region {
        fn new() -> Region {
            for base in REGION_CANDIDATES {
                let r = sys(
                    SYS_MMAP,
                    [
                        base,
                        REGION_SIZE,
                        0,
                        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
                        u64::MAX,
                        0,
                    ],
                );
                if r as u64 != base {
                    continue;
                }
                let map = |off: u64, len: u64, prot: u64, flags: u64| {
                    let r = sys(
                        SYS_MMAP,
                        [
                            base + off,
                            len,
                            prot,
                            flags | MAP_FIXED | MAP_ANONYMOUS,
                            u64::MAX,
                            0,
                        ],
                    );
                    assert_eq!(r as u64, base + off, "mmap region part at {off:#x}");
                };
                map(0, CODE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE);
                map(DATA_OFF, 4096, PROT_READ | PROT_WRITE, MAP_SHARED);
                map(ALT_OFF, ALT_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE);
                // SAFETY: the blob symbols bracket position-independent code in this binary, and
                // the destination is the freshly mapped writable code part of the region.
                unsafe {
                    let start = &__rvisor_ts_blob_start as *const u8;
                    let len = blob_off(&__rvisor_ts_blob_end) as usize;
                    assert!(len as u64 <= CODE_SIZE);
                    core::ptr::copy_nonoverlapping(start, base as *mut u8, len);
                }
                let r = sys(
                    SYS_MPROTECT,
                    [base, CODE_SIZE, PROT_READ | PROT_EXEC, 0, 0, 0],
                );
                assert_eq!(r, 0, "mprotect code RX");
                // SAFETY: the code range was just written; make it visible to instruction fetch.
                unsafe {
                    let mut a = base;
                    while a < base + CODE_SIZE {
                        asm!("dc cvau, {0}", "ic ivau, {0}", in(reg) a, options(nostack));
                        a += 64;
                    }
                    asm!("dsb ish", "isb", options(nostack));
                }
                return Region { base };
            }
            panic!("no free 256 KiB region at any candidate address");
        }

        fn data(&self) -> *mut u8 {
            (self.base + DATA_OFF) as *mut u8
        }

        fn u32(&self, off: usize) -> &AtomicU32 {
            // SAFETY: `off` is a 4-aligned offset inside the shared data page, which lives as long
            // as the process; atomics are interior-mutable.
            unsafe { &*(self.data().add(off) as *const AtomicU32) }
        }

        fn u64(&self, off: usize) -> &AtomicU64 {
            // SAFETY: as `u32`, 8-aligned.
            unsafe { &*(self.data().add(off) as *const AtomicU64) }
        }

        fn entry(&self, p: &u8) -> u64 {
            self.base + blob_off(p)
        }

        fn reset(&self) {
            // SAFETY: the data page is 4096 bytes and no child is running.
            unsafe { core::ptr::write_bytes(self.data(), 0, 4096) };
            self.u64(D_GMASK)
                .store(GUEST_BLOCKED_SIGMASK, Ordering::Relaxed);
            self.u64(D_LOCK)
                .store(self.base + DATA_OFF + D_LOCK as u64 + 1, Ordering::Relaxed);
        }

        fn ticks(&self) -> Vec<u64> {
            (0..MAX_BATCHES)
                .map(|i| self.u64(D_TICKS + 8 * i).load(Ordering::Relaxed))
                .collect()
        }
    }

    impl Drop for Region {
        fn drop(&mut self) {
            sys(SYS_MUNMAP, [self.base, REGION_SIZE, 0, 0, 0, 0]);
        }
    }

    /// A child process created by `fork_child`; killed and reaped on drop unless already reaped.
    struct Child {
        pid: u64,
        reaped: bool,
    }

    impl Child {
        fn try_wait(&mut self) -> Option<i32> {
            let mut status: i32 = 0;
            let r = sys(
                SYS_WAIT4,
                [self.pid, &raw mut status as u64, WNOHANG, 0, 0, 0],
            );
            if r as u64 == self.pid {
                self.reaped = true;
                Some(status)
            } else {
                None
            }
        }

        fn wait(&mut self) -> i32 {
            let deadline = Instant::now() + CHILD_TIMEOUT;
            loop {
                if let Some(s) = self.try_wait() {
                    return s;
                }
                assert!(Instant::now() < deadline, "child {} timed out", self.pid);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            if !self.reaped {
                sys(SYS_KILL, [self.pid, SIGKILL, 0, 0, 0, 0]);
                let mut status: i32 = 0;
                sys(SYS_WAIT4, [self.pid, &raw mut status as u64, 0, 0, 0, 0]);
            }
        }
    }

    /// Fork with a raw `clone(SIGCHLD)`; the child runs `body`, which must not return, allocate
    /// or take locks.
    fn fork_child(body: impl FnOnce() -> !) -> Child {
        let r = sys(SYS_CLONE, [SIGCHLD, 0, 0, 0, 0, 0]);
        assert!(r >= 0, "clone failed: {r}");
        if r == 0 {
            body();
        }
        Child {
            pid: r as u64,
            reaped: false,
        }
    }

    fn jump(entry: u64) -> ! {
        // SAFETY: `entry` is a code address in the region; the code never returns.
        unsafe { asm!("br {0}", in(reg) entry, options(noreturn)) }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Filters {
        None,
        AllowAll,
        Shaped(u32, usize),
    }

    struct KernelRow {
        label: &'static str,
        filters: Filters,
        handler_mode: u64,
        fp_mode: u64,
    }

    struct Summary {
        median: f64,
        min: f64,
        max: f64,
    }

    fn summarize(mut v: Vec<f64>) -> Summary {
        v.sort_by(f64::total_cmp);
        Summary {
            median: v[v.len() / 2],
            min: v[0],
            max: v[v.len() - 1],
        }
    }

    fn print_row(label: &str, s: &Summary, n: u64) {
        println!(
            "{label:<58} | median {:9.1} ns | min {:9.1} | max {:9.1} | {BATCHES} x {n}",
            s.median, s.min, s.max
        );
    }

    fn run_kernel_row(region: &Region, row: &KernelRow) -> (Summary, Vec<(u32, u32)>) {
        region.reset();
        region.u64(D_ITERS).store(KERNEL_ITERS, Ordering::Relaxed);
        region
            .u64(D_BATCHES)
            .store(BATCHES as u64 + 1, Ordering::Relaxed);
        region.u64(D_FPMODE).store(row.fp_mode, Ordering::Relaxed);
        region
            .u64(D_HMODE)
            .store(row.handler_mode, Ordering::Relaxed);
        region.u64(D_RECORD).store(1, Ordering::Relaxed);

        let shaped = match row.filters {
            Filters::Shaped(action, _) => vcpu_shaped_filter(region.base, action),
            _ => Vec::new(),
        };
        let allow_all = [ins(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW)];
        let (prog, copies) = match row.filters {
            Filters::None => (None, 0),
            Filters::AllowAll => (
                Some(SockFprog {
                    len: 1,
                    filter: allow_all.as_ptr(),
                }),
                1,
            ),
            Filters::Shaped(_, n) => (
                Some(SockFprog {
                    len: shaped.len() as u16,
                    filter: shaped.as_ptr(),
                }),
                n,
            ),
        };
        let alt = [region.base + ALT_OFF, 0, ALT_SIZE];
        let act = [
            region.entry(
                // SAFETY: linker symbol.
                unsafe { &__rvisor_ts_handler },
            ),
            SA_SIGINFO | SA_ONSTACK | SA_RESTORER | SA_RESTART,
            // SAFETY: linker symbol.
            region.entry(unsafe { &__rvisor_ts_restorer }),
            u64::MAX,
        ];
        let mask = GUEST_BLOCKED_SIGMASK;
        let sigreturn_only = row.handler_mode == 2;
        // SAFETY: linker symbols.
        let entry = region.entry(unsafe {
            if sigreturn_only {
                &__rvisor_ts_sr_capture
            } else {
                &__rvisor_ts_kloop
            }
        });

        let mut child = fork_child(|| {
            if sys(SYS_SIGALTSTACK, [alt.as_ptr() as u64, 0, 0, 0, 0, 0]) != 0 {
                exit_now(101);
            }
            if sys(SYS_RT_SIGACTION, [SIGSYS, act.as_ptr() as u64, 0, 8, 0, 0]) != 0 {
                exit_now(102);
            }
            if sys(SYS_RT_SIGPROCMASK, [2, &raw const mask as u64, 0, 8, 0, 0]) != 0 {
                exit_now(103);
            }
            if let Some(ref p) = prog {
                if sys(SYS_PRCTL, [PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0, 0]) != 0 {
                    exit_now(104);
                }
                for _ in 0..copies {
                    if sys(
                        SYS_SECCOMP,
                        [
                            SECCOMP_SET_MODE_FILTER,
                            0,
                            p as *const SockFprog as u64,
                            0,
                            0,
                            0,
                        ],
                    ) != 0
                    {
                        exit_now(105);
                    }
                }
            }
            jump(entry)
        });
        let status = child.wait();
        assert_eq!(status, 0, "{}: child exit status {status:#x}", row.label);
        assert_eq!(
            region.u64(D_DONE).load(Ordering::Relaxed),
            1,
            "{}: child did not finish",
            row.label
        );
        let traps = region.u64(D_TRAPS).load(Ordering::Relaxed);
        let expect_traps = matches!(row.filters, Filters::Shaped(SECCOMP_RET_TRAP, _));
        let all = if sigreturn_only {
            1
        } else {
            KERNEL_ITERS * (BATCHES as u64 + 1)
        };
        assert_eq!(
            traps,
            if expect_traps { all } else { 0 },
            "{}: SIGSYS count",
            row.label
        );

        let ns_per_tick = 1e9 / cntfrq() as f64;
        let per_iter: Vec<f64> = region.ticks()[1..=BATCHES]
            .iter()
            .map(|&t| t as f64 * ns_per_tick / KERNEL_ITERS as f64)
            .collect();
        let n = region.u64(D_NREC).load(Ordering::Relaxed) as usize;
        let records = (0..n)
            .map(|i| {
                (
                    region.u32(D_FRAME + 8 * i).load(Ordering::Relaxed),
                    region.u32(D_FRAME + 8 * i + 4).load(Ordering::Relaxed),
                )
            })
            .collect();
        (summarize(per_iter), records)
    }

    fn futex(word: &AtomicU32, op: u64, val: u32, timeout_ns: u64) {
        let ts = [timeout_ns / 1_000_000_000, timeout_ns % 1_000_000_000];
        let tp = if op == FUTEX_WAIT {
            ts.as_ptr() as u64
        } else {
            0
        };
        sys(
            SYS_FUTEX,
            [
                word as *const AtomicU32 as u64,
                op,
                u64::from(val),
                tp,
                0,
                0,
            ],
        );
    }

    /// The warden side of the hand-off: same order and memory operations as
    /// `wait_for_state_inner`, `read_exit_state`, `write_resume_cmd` and `signal_cmd_to_stub`.
    struct Warden<'a> {
        region: &'a Region,
        spin_ticks: u64,
    }

    impl Warden<'_> {
        fn wait_exit(&self, child: &mut Child) {
            let state = self.region.u32(D_STATE);
            if state.load(Ordering::Acquire) == STATE_STUB_EXIT {
                return;
            }
            if self.spin_ticks != 0 {
                let t0 = cntvct();
                loop {
                    for _ in 0..16 {
                        core::hint::spin_loop();
                        if state.load(Ordering::Acquire) == STATE_STUB_EXIT {
                            return;
                        }
                    }
                    if cntvct().wrapping_sub(t0) >= self.spin_ticks {
                        break;
                    }
                }
            }
            let sleeping = self.region.u32(D_WARDEN_SLEEPING);
            let deadline = Instant::now() + WAIT_TIMEOUT;
            loop {
                if state.load(Ordering::Acquire) == STATE_STUB_EXIT {
                    return;
                }
                sleeping.store(1, Ordering::SeqCst);
                let s = state.load(Ordering::SeqCst);
                if s == STATE_STUB_EXIT {
                    sleeping.store(0, Ordering::Release);
                    return;
                }
                futex(state, FUTEX_WAIT, s, 50_000_000);
                sleeping.store(0, Ordering::Release);
                assert!(child.try_wait().is_none(), "hand-off child died");
                assert!(Instant::now() < deadline, "hand-off wait timed out");
            }
        }

        fn resume(&self, cmd: u32, x0: u64) {
            let regs = self.region.data().wrapping_add(D_REGS) as *mut [u64; REGS_WORDS];
            // SAFETY: the stub published STUB_EXIT (Acquire) after writing the register area and
            // waits for STATE_WARDEN_CMD before touching it again.
            unsafe {
                let mut r = core::ptr::read_volatile(regs);
                let _sig =
                    core::ptr::read_volatile(self.region.data().add(D_SIG) as *const [u64; 3]);
                r[0] = x0;
                core::ptr::write_volatile(regs, r);
                core::ptr::write_volatile(self.region.data().add(D_CMD) as *mut u32, cmd);
            }
            let state = self.region.u32(D_STATE);
            state.store(STATE_WARDEN_CMD, Ordering::SeqCst);
            if self.region.u32(D_STUB_SLEEPING).load(Ordering::SeqCst) != 0 {
                futex(state, FUTEX_WAKE, 1, 0);
            }
        }
    }

    fn run_handoff_row(
        region: &Region,
        entry: u64,
        patched: bool,
        spin_ns: u64,
        iters: u64,
    ) -> Summary {
        region.reset();
        let spin_ticks = spin_ns * cntfrq() / 1_000_000_000;
        region
            .u64(D_SPIN_TICKS)
            .store(spin_ticks, Ordering::Relaxed);
        let mut child = fork_child(|| jump(entry));
        let w = Warden { region, spin_ticks };
        let mut per_iter = Vec::with_capacity(BATCHES);
        for b in 0..=BATCHES {
            let t0 = Instant::now();
            for _ in 0..iters {
                w.wait_exit(&mut child);
                w.resume(CMD_RESUME, 1234);
            }
            let dt = t0.elapsed().as_nanos() as f64;
            if b > 0 {
                per_iter.push(dt / iters as f64);
            }
        }
        w.wait_exit(&mut child);
        w.resume(CMD_EXIT, 0);
        let status = child.wait();
        assert_eq!(status, 0, "hand-off child exit status {status:#x}");
        if patched {
            let r = region.data().wrapping_add(D_REGS) as *const u64;
            // SAFETY: the child has exited; the register area is plain shared memory.
            let x8 = unsafe { core::ptr::read_volatile(r.add(8)) };
            assert_eq!(x8, SYS_GETPID, "patched site saved x8 = {x8}");
        }
        summarize(per_iter)
    }

    const GETPID_LOOP: [u32; 3] = [0xD280_1588, 0xD400_0001, 0x17FF_FFFE];

    fn run_platform_row(
        host: &LinuxHost,
        platform: &dyn Platform,
        vcpu_id: u32,
        iters: u64,
    ) -> Summary {
        let code = host.alloc_backing(4096).expect("alloc code backing");
        // SAFETY: `code.base` points to 4096 freshly allocated writable bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                GETPID_LOOP.as_ptr(),
                code.base as *mut u32,
                GETPID_LOOP.len(),
            );
        }
        let space = platform.new_address_space().expect("new_address_space");
        let code_va = 0x40_0000u64;
        platform
            .map(
                space,
                GuestRange::new(code_va, 4096),
                MapSource::Extents(ExtentRun {
                    region: code.id,
                    offset: 0,
                    len: 4096,
                }),
                Prot::READ.union(Prot::EXEC),
            )
            .expect("map guest code");
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(vcpu_id),
                cpu_features: Default::default(),
            })
            .expect("new_vcpu");
        let mut regs = Arm64::init_user_regs(code_va, 0x50_0000);
        let mut per_iter = Vec::with_capacity(BATCHES);
        for b in 0..=BATCHES {
            let t0 = Instant::now();
            for _ in 0..iters {
                let exit = platform.run(vcpu, space, &mut regs).expect("run");
                assert_eq!(exit, Exit::Syscall);
                regs.pt.x[0] = 1234;
            }
            let dt = t0.elapsed().as_nanos() as f64;
            if b > 0 {
                per_iter.push(dt / iters as f64);
            }
        }
        platform.destroy_vcpu(vcpu).expect("destroy_vcpu");
        platform
            .destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(code.id).expect("release code");
        summarize(per_iter)
    }

    fn auxv(key: u64) -> u64 {
        let bytes = std::fs::read("/proc/self/auxv").unwrap_or_default();
        bytes
            .as_chunks::<16>()
            .0
            .iter()
            .map(|c| {
                (
                    u64::from_le_bytes(c[..8].try_into().unwrap()),
                    u64::from_le_bytes(c[8..].try_into().unwrap()),
                )
            })
            .find(|&(k, _)| k == key)
            .map_or(0, |(_, v)| v)
    }

    fn status_field(name: &str) -> String {
        std::fs::read_to_string("/proc/self/status")
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix(name).map(|v| v.trim().to_string()))
            .unwrap_or_else(|| "?".into())
    }

    fn cpuinfo_field(name: &str) -> String {
        std::fs::read_to_string("/proc/cpuinfo")
            .unwrap_or_default()
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                (k.trim() == name).then(|| v.trim().to_string())
            })
            .unwrap_or_else(|| "?".into())
    }

    fn record_name(magic: u32) -> &'static str {
        match magic {
            0 => "end",
            0x4650_8001 => "fpsimd",
            0x4553_5201 => "esr",
            0x5356_4501 => "sve",
            0x5450_4902 => "tpidr2",
            0x5A41_4D55 => "za",
            0x5A54_5201 => "zt",
            0x4650_4D52 => "fpmr",
            0x5045_4F50 => "poe",
            0x4743_5300 => "gcs",
            0x4558_5401 => "extra",
            _ => "?",
        }
    }

    fn print_records(label: &str, records: &[(u32, u32)]) {
        let parts: Vec<String> = records
            .iter()
            .map(|&(m, s)| format!("{}({m:#010x})={s}", record_name(m)))
            .collect();
        let total: u32 = records.iter().map(|&(_, s)| s).sum();
        println!(
            "sigframe records, {label}: {} | sum {total} bytes",
            parts.join(" ")
        );
    }

    pub fn run() {
        let hwcap = auxv(AT_HWCAP);
        let hwcap2 = auxv(AT_HWCAP2);
        let sve = hwcap & HWCAP_SVE != 0;
        let lse = hwcap & HWCAP_ATOMICS != 0;
        println!(
            "=== arm64 trap split (SYS_getpid; each row: median, min and max of {BATCHES} batch means) ==="
        );
        println!(
            "host: kernel {} | CPU implementer {} part {} | {} CPUs online | CNTFRQ_EL0 {} Hz | vm.mmap_min_addr {}",
            std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .unwrap_or_default()
                .trim(),
            cpuinfo_field("CPU implementer"),
            cpuinfo_field("CPU part"),
            std::thread::available_parallelism().map_or(0, |n| n.get()),
            cntfrq(),
            std::fs::read_to_string("/proc/sys/vm/mmap_min_addr")
                .unwrap_or_default()
                .trim(),
        );
        println!(
            "host: hwcap sve={} sme={} lse={} | this process Seccomp={} Seccomp_filters={} (outer filters stack under every row)",
            sve,
            hwcap2 & HWCAP2_SME != 0,
            lse,
            status_field("Seccomp:"),
            status_field("Seccomp_filters:"),
        );

        let region = Region::new();
        let mut rows = vec![
            KernelRow {
                label: "K0 native svc",
                filters: Filters::None,
                handler_mode: 0,
                fp_mode: 0,
            },
            KernelRow {
                label: "K1 native svc + 1-insn ALLOW filter",
                filters: Filters::AllowAll,
                handler_mode: 0,
                fp_mode: 0,
            },
            KernelRow {
                label: "K2 native svc + vCPU-shaped filter (ALLOW)",
                filters: Filters::Shaped(SECCOMP_RET_ALLOW, 1),
                handler_mode: 0,
                fp_mode: 0,
            },
            KernelRow {
                label: "K2x2 native svc + 2 vCPU-shaped filters (ALLOW)",
                filters: Filters::Shaped(SECCOMP_RET_ALLOW, 2),
                handler_mode: 0,
                fp_mode: 0,
            },
            KernelRow {
                label: "K3 SIGSYS + rt_sigreturn, empty handler",
                filters: Filters::Shaped(SECCOMP_RET_TRAP, 1),
                handler_mode: 0,
                fp_mode: 0,
            },
            KernelRow {
                label: "K4 SIGSYS + rt_sigreturn, stub handler work, no hand-off",
                filters: Filters::Shaped(SECCOMP_RET_TRAP, 1),
                handler_mode: 1,
                fp_mode: 0,
            },
            KernelRow {
                label: "K5 rt_sigreturn alone (captured SIGSYS frame, same filter)",
                filters: Filters::Shaped(SECCOMP_RET_TRAP, 1),
                handler_mode: 2,
                fp_mode: 0,
            },
            KernelRow {
                label: "K0n native svc, guest writes v0-v31",
                filters: Filters::None,
                handler_mode: 0,
                fp_mode: 1,
            },
            KernelRow {
                label: "K3n SIGSYS empty handler, guest writes v0-v31",
                filters: Filters::Shaped(SECCOMP_RET_TRAP, 1),
                handler_mode: 0,
                fp_mode: 1,
            },
        ];
        if sve {
            rows.push(KernelRow {
                label: "K0s native svc, guest writes z0-z31",
                filters: Filters::None,
                handler_mode: 0,
                fp_mode: 2,
            });
            rows.push(KernelRow {
                label: "K3s SIGSYS empty handler, guest writes z0-z31",
                filters: Filters::Shaped(SECCOMP_RET_TRAP, 1),
                handler_mode: 0,
                fp_mode: 2,
            });
        }
        let mut med = std::collections::HashMap::new();
        println!();
        println!(
            "--- kernel part (one child process, filter and handler as the real stub's vCPU thread) ---"
        );
        for row in &rows {
            let (s, records) = run_kernel_row(&region, row);
            print_row(row.label, &s, KERNEL_ITERS);
            if !records.is_empty() {
                print_records(row.label.split(' ').next().unwrap_or(""), &records);
            }
            med.insert(
                row.label.split(' ').next().unwrap_or("").to_string(),
                s.median,
            );
        }
        if !sve {
            println!("K0s/K3s (SVE register writes) skipped: no SVE on this CPU");
        }

        println!();
        println!("--- hand-off alone and patched-site prototype (two processes, no signal) ---");
        // SAFETY: linker symbols.
        let (hs, pg) = unsafe {
            (
                region.entry(&__rvisor_ts_hs_loop),
                region.entry(&__rvisor_ts_pg_loop),
            )
        };
        let spin_ns = SeccompTrapConfig::DEFAULT_SPIN_NS;
        let mut handoff = vec![
            ("H1 hand-off, spin_ns=50us", hs, false, spin_ns, SPIN_ITERS),
            ("H2 hand-off, spin_ns=0", hs, false, 0, FUTEX_ITERS),
        ];
        if lse {
            handoff.push((
                "P1 patched-site prototype, spin_ns=50us",
                pg,
                true,
                spin_ns,
                SPIN_ITERS,
            ));
            handoff.push((
                "P2 patched-site prototype, spin_ns=0",
                pg,
                true,
                0,
                FUTEX_ITERS,
            ));
        }
        for (label, entry, patched, spin, iters) in handoff {
            let s = run_handoff_row(&region, entry, patched, spin, iters);
            print_row(label, &s, iters);
            med.insert(label.split(' ').next().unwrap_or("").to_string(), s.median);
        }
        if !lse {
            println!("P1/P2 skipped: the prototype trampoline needs LSE atomics (swpal)");
        }
        drop(region);

        println!();
        println!("--- whole: SeccompTrapPlatform::run, guest `mov x8, #172; svc #0; b` ---");
        let host = LinuxHost::new();
        let spin = SeccompTrapPlatform::new().expect("SeccompTrapPlatform default");
        let s = run_platform_row(&host, &spin, 1, SPIN_ITERS);
        print_row("F1 SeccompTrapPlatform, spin_ns=50us", &s, SPIN_ITERS);
        med.insert("F1".into(), s.median);
        let futex_p = SeccompTrapPlatform::with_config(SeccompTrapConfig::pure_futex())
            .expect("SeccompTrapPlatform pure_futex");
        let s = run_platform_row(&host, &futex_p, 2, FUTEX_ITERS);
        print_row("F2 SeccompTrapPlatform, spin_ns=0", &s, FUTEX_ITERS);
        med.insert("F2".into(), s.median);

        let m = |k: &str| med.get(k).copied().unwrap_or(f64::NAN);
        println!();
        println!("--- derived from the medians above (ns) ---");
        println!(
            "vCPU-shaped filter on a native svc (K2 - K0)              {:9.1}",
            m("K2") - m("K0")
        );
        println!(
            "second vCPU-shaped filter (K2x2 - K2)                     {:9.1}",
            m("K2x2") - m("K2")
        );
        println!(
            "kernel trap part: SIGSYS delivery + rt_sigreturn (K3)     {:9.1}",
            m("K3")
        );
        println!(
            "  beyond a filtered native svc (K3 - K2)                  {:9.1}",
            m("K3") - m("K2")
        );
        println!(
            "  rt_sigreturn half (K5)                                  {:9.1}",
            m("K5")
        );
        println!(
            "  trap + SIGSYS delivery half (K3 - K5)                   {:9.1}",
            m("K3") - m("K5")
        );
        println!(
            "  live NEON state effect ((K3n - K0n) - (K3 - K0))        {:9.1}",
            (m("K3n") - m("K0n")) - (m("K3") - m("K0"))
        );
        if sve {
            println!(
                "  live SVE state effect ((K3s - K0s) - (K3 - K0))         {:9.1}",
                (m("K3s") - m("K0s")) - (m("K3") - m("K0"))
            );
        }
        println!(
            "stub handler register work (K4 - K3)                      {:9.1}",
            m("K4") - m("K3")
        );
        println!(
            "hand-off, spin (H1)                                       {:9.1}",
            m("H1")
        );
        println!(
            "parts, spin (K4 + H1)                                     {:9.1}",
            m("K4") + m("H1")
        );
        println!(
            "whole, spin (F1)                                          {:9.1}",
            m("F1")
        );
        println!(
            "unaccounted, spin (F1 - K4 - H1)                          {:9.1}",
            m("F1") - m("K4") - m("H1")
        );
        println!(
            "parts, futex (K4 + H2)                                    {:9.1}",
            m("K4") + m("H2")
        );
        println!(
            "whole, futex (F2)                                         {:9.1}",
            m("F2")
        );
        println!(
            "unaccounted, futex (F2 - K4 - H2)                         {:9.1}",
            m("F2") - m("K4") - m("H2")
        );
        if lse {
            println!(
                "patched prototype, spin (P1)                              {:9.1}",
                m("P1")
            );
            println!(
                "ceiling saving at the platform layer, spin (F1 - P1)      {:9.1}",
                m("F1") - m("P1")
            );
        }
    }
}
