//! Linux `aarch64` `seccomp-trap` (`systrap`) [`Platform`] backend.
//!
//! Zero `ptrace`, zero external dependencies. Each [`SeccompTrapAddressSpace`]
//! owns an isolated stub process whose mappings live strictly inside
//! [`ARM64_LAYOUT.stub_reserved`](rvisor_kernel_arch::arm64::ARM64_LAYOUT):
//!
//! - Position-independent RX stub code page(s) (probed in `[0x7f00_0000_0000, 0x7f00_0100_0000)`).
//! - Leader thread stack with `PROT_NONE` guard page (`0x7f00_0100_0000`).
//! - Shared-memory (`memfd_create` + `MAP_SHARED`) control header and per-vCPU
//!   slots (`0x7f00_0200_0000`, 4 KiB per slot to eliminate false sharing).
//! - Per-vCPU 64 KiB altstack + bootstrap stack regions with `PROT_NONE` guard
//!   pages (`0x7f00_1000_0000 + slot_idx * 0x10000`).
//!
//! Guest syscalls (`ip < ARM64_LAYOUT.stub_reserved.start`) are trapped via a
//! minimal seccomp-BPF filter (`SECCOMP_RET_TRAP` -> `SIGSYS`), handled inside
//! the stub on the vCPU's `SA_ONSTACK` signal altstack, exchanged with the
//! warden via configurable spin-then-futex shared memory, and resumed via the
//! stub's own `SA_RESTORER` (`mov x8, #139; svc #0` -> `rt_sigreturn`).
//!
//! Guest page faults (`SIGSEGV` / `SIGBUS`) parse `ESR_MAGIC` (`0x4553_5201`)
//! from `ucontext.uc_mcontext.__reserved` to report exact `Access::READ`,
//! `Access::WRITE`, or `Access::EXEC`.

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ,
    PROT_WRITE,
};
use rvisor_kernel_abi::signal::{SIG_SETMASK, SIGBUS, SIGCHLD, SIGKILL, SIGSEGV, SIGSYS, SIGUSR1};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, FpState, GeneralRegs};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, VcpuConfig, VcpuId,
};

use crate::common::{errno_to_platform, flush_icache_range_aarch64};
use crate::host::{BackingRegistry, OwnedFd};
use crate::sys;

use super::{SeccompTrapConfig, prot_to_linux, resolve_map_source, validate_guest_range};

// ============================================================================
// Fixed stub address-space layout inside `ARM64_LAYOUT.stub_reserved`
// ============================================================================

/// Stub code probe window base (`[0x7f00_0000_0000, 0x7f00_0100_0000)` = 16 MiB).
const STUB_CODE_PROBE_START: usize = ARM64_LAYOUT.stub_reserved.start as usize;
const STUB_CODE_PROBE_LIMIT: usize = STUB_CODE_PROBE_START + 0x0100_0000;

/// Stub leader thread stack region (`0x7f00_0100_0000`: 4 KiB guard + 16 KiB RW).
const STUB_LEADER_STACK_BASE: u64 = 0x0000_7F00_0100_0000;
const STUB_LEADER_STACK_MAP_LEN: u64 = 0x5000;

/// Shared-memory mapping base inside the stub process (`0x7f00_0200_0000`).
const STUB_SHM_ADDR: u64 = 0x0000_7F00_0200_0000;

/// Per-vCPU altstack + bootstrap stack base inside the stub process (`0x7f00_1000_0000`).
const STUB_ALTSTACKS_BASE: u64 = 0x0000_7F00_1000_0000;
/// 64 KiB stride per vCPU slot (`1 << 16`):
/// - `+0x0000..+0x1000`: `PROT_NONE` guard
/// - `+0x1000..+0x9000`: 32 KiB RW `SA_ONSTACK` signal altstack
/// - `+0x9000..+0xA000`: `PROT_NONE` guard
/// - `+0xA000..+0xE000`: 16 KiB RW bootstrap stack
/// - `+0xE000..+0x10000`: `PROT_NONE` guard
const VCPU_REGION_STRIDE: u64 = 0x1_0000;

/// Maximum concurrent vCPU slots per `SeccompTrapAddressSpace` (4 x 64-bit bitmap words).
/// Physical memory is faulted lazily per touched slot (only 2 pages for a 1-vCPU sandbox).
const MAX_VCPU_SLOTS: usize = 256;
const SLOT_BITMAP_WORDS: usize = MAX_VCPU_SLOTS / 64;

const SHM_MAGIC: u64 = 0x5256_5359_5354_5250; // "RVSYSTRP"
const SHM_HEADER_SIZE: usize = 4096;
const VCPU_SLOT_SIZE: usize = 4096;
const SHM_TOTAL_SIZE: usize = SHM_HEADER_SIZE + MAX_VCPU_SLOTS * VCPU_SLOT_SIZE;

// Leader command channel states.
const CTRL_BOOTING: u32 = 0;
const CTRL_RESP: u32 = 1;
const CTRL_REQ: u32 = 2;

// Leader commands (mirrored in `global_asm!` stub).
const CMD_MAP: u32 = 1;
const CMD_PROTECT: u32 = 2;
const CMD_UNMAP: u32 = 3;
const CMD_SPAWN_VCPU: u32 = 4;
#[allow(dead_code)]
const CMD_EXIT: u32 = 5;

// Per-vCPU slot states (mirrored in `global_asm!` stub).
#[allow(dead_code)]
const SLOT_UNUSED: u32 = 0;
#[allow(dead_code)]
const SLOT_BOOTING: u32 = 1;
const SLOT_IDLE: u32 = 2;
const SLOT_RESUME: u32 = 3;
const SLOT_EXITED: u32 = 5;
#[allow(dead_code)]
const SLOT_EXIT: u32 = 6;

// Exit kind tags written by stub signal handler.
const EXIT_SYSCALL: u32 = 1;
const EXIT_FAULT: u32 = 2;
const EXIT_SIGNAL: u32 = 3;
const EXIT_KICKED: u32 = 4;

// Linux `si_code` for seccomp-generated `SIGSYS`.
const SYS_SECCOMP: i32 = 1;

// `SECCOMP_RET_DATA` codes delivered in `siginfo.si_errno` for recovering
// guest `x0` values clobbered to `-EINTR` by Linux arm64 `do_signal()`.
const TRAP_DATA_NORMAL: u32 = 0;
const TRAP_DATA_ERESTARTNOHAND_SEXT: u32 = 1; // (-514i64) as u64
const TRAP_DATA_ERESTARTNOHAND_ZEXT: u32 = 2; // 0x0000_0000_FFFF_FDFE
const TRAP_DATA_RESTARTBLOCK_SEXT: u32 = 3; // (-516i64) as u64
const TRAP_DATA_RESTARTBLOCK_ZEXT: u32 = 4; // 0x0000_0000_FFFF_FDFC

// ============================================================================
// Seccomp-BPF filter definitions (uapi/linux/filter.h + uapi/linux/seccomp.h)
// ============================================================================

const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;

const MAX_BPF_INSNS: usize = 64;

/// Linux `struct sock_filter` (8 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

impl SockFilter {
    const fn stmt(code: u16, k: u32) -> Self {
        Self {
            code,
            jt: 0,
            jf: 0,
            k,
        }
    }

    const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Self {
        Self { code, jt, jf, k }
    }
}

/// Minimal allowlist of Linux arm64 syscalls permitted ONLY when
/// `instruction_pointer >= ARM64_LAYOUT.stub_reserved.start` (ordered hottest first).
const STUB_ALLOWED_SYSCALLS: [u32; 16] = [
    sys::SYS_RT_SIGRETURN as u32,
    sys::SYS_FUTEX as u32,
    sys::SYS_MMAP as u32,
    sys::SYS_MPROTECT as u32,
    sys::SYS_MUNMAP as u32,
    sys::SYS_CLONE as u32,
    sys::SYS_TGKILL as u32,
    sys::SYS_EXIT as u32,
    sys::SYS_EXIT_GROUP as u32,
    sys::SYS_GETPID as u32,
    sys::SYS_GETPPID as u32,
    sys::SYS_GETTID as u32,
    sys::SYS_RT_SIGACTION as u32,
    sys::SYS_RT_SIGPROCMASK as u32,
    sys::SYS_SIGALTSTACK as u32,
    sys::SYS_PRCTL as u32,
];

/// Build the arm64 seccomp-BPF program into a fixed-size array, returning
/// `(insns, count)`.
///
/// Semantics:
/// 1. Verify `arch == AUDIT_ARCH_AARCH64`, else `SECCOMP_RET_KILL_PROCESS`.
/// 2. Check `instruction_pointer` high 32 bits (offset 12):
///    - If `ip_hi < 0x0000_7F00` (`ip < ARM64_LAYOUT.stub_reserved.start`), return
///      `SECCOMP_RET_TRAP` (tagging `-514`/`-516` in `SECCOMP_RET_DATA` so the
///      warden recovers exact `x0` even when Linux `do_signal()` rewrites `x0 = -EINTR`).
///    - If `ip_hi >= 0x0000_7F00`, allow ONLY [`STUB_ALLOWED_SYSCALLS`] and kill
///      everything else with `SECCOMP_RET_KILL_PROCESS`.
const fn build_arm64_seccomp_filter() -> ([SockFilter; MAX_BPF_INSNS], u32) {
    let stub_ip_hi = (ARM64_LAYOUT.stub_reserved.start >> 32) as u32;
    const {
        assert!(ARM64_LAYOUT.stub_reserved.start & 0xFFFF_FFFF == 0);
        assert!((ARM64_LAYOUT.stub_reserved.start >> 32) == 0x0000_7F00);
    }

    let mut prog = [SockFilter::stmt(0, 0); MAX_BPF_INSNS];
    let mut i = 0usize;

    // 0: A = seccomp_data.arch (offset 4)
    prog[i] = SockFilter::stmt(BPF_LD_W_ABS, 4);
    i += 1;
    // 1: if arch == AUDIT_ARCH_AARCH64 -> 3, else -> 2
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, AUDIT_ARCH_AARCH64, 1, 0);
    i += 1;
    // 2: bad arch -> KILL_PROCESS
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS);
    i += 1;

    // 3: A = seccomp_data.instruction_pointer high 32 bits (offset 12 on LE)
    prog[i] = SockFilter::stmt(BPF_LD_W_ABS, 12);
    i += 1;
    // 4: if ip_hi >= 0x0000_7F00 -> 20 (stub allowlist), else -> 5 (guest trap)
    prog[i] = SockFilter::jump(BPF_JMP_JGE_K, stub_ip_hi, 15, 0);
    i += 1;

    // --- Guest syscall path (5..=19) ---
    // 5: A = args[0] low 32 bits (offset 16)
    prog[i] = SockFilter::stmt(BPF_LD_W_ABS, 16);
    i += 1;
    // 6: fast path: if args[0]_lo < 0xFFFF_FDFC (-516) -> 19 (TRAP | 0)
    prog[i] = SockFilter::jump(BPF_JMP_JGE_K, (-516i32) as u32, 0, 12);
    i += 1;
    // 7: if args[0]_lo == -514 (0xFFFF_FDFE) -> 8, else -> 13
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, (-514i32) as u32, 0, 5);
    i += 1;
    // 8: A = args[0] high 32 bits (offset 20)
    prog[i] = SockFilter::stmt(BPF_LD_W_ABS, 20);
    i += 1;
    // 9: if hi == 0xFFFF_FFFF -> 10, else -> 11
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, 0xFFFF_FFFF, 0, 1);
    i += 1;
    // 10: TRAP | ERESTARTNOHAND_SEXT
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_TRAP | TRAP_DATA_ERESTARTNOHAND_SEXT);
    i += 1;
    // 11: if hi == 0 -> 12, else -> 19
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, 0, 0, 7);
    i += 1;
    // 12: TRAP | ERESTARTNOHAND_ZEXT
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_TRAP | TRAP_DATA_ERESTARTNOHAND_ZEXT);
    i += 1;
    // 13: if args[0]_lo == -516 (0xFFFF_FDFC) -> 14, else -> 19
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, (-516i32) as u32, 0, 5);
    i += 1;
    // 14: A = args[0] high 32 bits (offset 20)
    prog[i] = SockFilter::stmt(BPF_LD_W_ABS, 20);
    i += 1;
    // 15: if hi == 0xFFFF_FFFF -> 16, else -> 17
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, 0xFFFF_FFFF, 0, 1);
    i += 1;
    // 16: TRAP | RESTARTBLOCK_SEXT
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_TRAP | TRAP_DATA_RESTARTBLOCK_SEXT);
    i += 1;
    // 17: if hi == 0 -> 18, else -> 19
    prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, 0, 0, 1);
    i += 1;
    // 18: TRAP | RESTARTBLOCK_ZEXT
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_TRAP | TRAP_DATA_RESTARTBLOCK_ZEXT);
    i += 1;
    // 19: TRAP | NORMAL
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_TRAP | TRAP_DATA_NORMAL);
    i += 1;

    // --- Stub syscall allowlist path (starts at index 20) ---
    assert!(i == 20);
    // 20: A = seccomp_data.nr (offset 0)
    prog[i] = SockFilter::stmt(BPF_LD_W_ABS, 0);
    i += 1;

    let n = STUB_ALLOWED_SYSCALLS.len();
    let mut k = 0usize;
    while k < n {
        // True jumps over the remaining checks + KILL_PROCESS to ALLOW.
        let jt = (n - k) as u8;
        prog[i] = SockFilter::jump(BPF_JMP_JEQ_K, STUB_ALLOWED_SYSCALLS[k], jt, 0);
        i += 1;
        k += 1;
    }

    // Disallowed syscall from stub address range -> KILL_PROCESS.
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS);
    i += 1;
    // Allowed stub syscall -> ALLOW.
    prog[i] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_ALLOW);
    i += 1;

    assert!(i <= MAX_BPF_INSNS);
    (prog, i as u32)
}

// ============================================================================
// Shared-memory ABI structs (exact offsets mirrored by `global_asm!` below)
// ============================================================================

/// Control header at page 0 of `ShmRegion` (`STUB_SHM_ADDR + 0`, 4096 bytes).
#[repr(C, align(4096))]
struct ShmHeader {
    // Cache line 0 (0..128): boot & immutable config
    magic: u64,
    spin_ticks: u64,
    stub_code_start: u64,
    stub_code_len: u64,
    bpf_len: u32,
    needs_maps_cleanup: AtomicU32,
    stub_init_errno: AtomicU32,
    _pad0: u32,
    _pad_cl0: [u8; 80],

    // Cache line 1 (128..256): leader command channel
    ctrl_state: AtomicU32,
    ctrl_cmd: u32,
    ctrl_warden_sleeping: AtomicU32,
    ctrl_stub_sleeping: AtomicU32,
    ctrl_arg0: u64,
    ctrl_arg1: u64,
    ctrl_arg2: u64,
    ctrl_arg3: u64,
    ctrl_arg4: u64,
    ctrl_arg5: u64,
    ctrl_ret: i64,
    _pad_cl1: [u8; 56],

    // Offset 256..768: seccomp-BPF instructions (up to 64 instructions = 512 bytes)
    bpf_insns: [SockFilter; MAX_BPF_INSNS],

    // Pad header out to full 4 KiB page.
    _pad_page: [u8; SHM_HEADER_SIZE - 256 - MAX_BPF_INSNS * size_of::<SockFilter>()],
}

/// Per-vCPU shared-memory slot (`STUB_SHM_ADDR + 4096 + slot_idx * 4096`, 4096 bytes).
#[repr(C, align(4096))]
struct VcpuSlot {
    // Cache line 0 (0..128): handoff state, kick flag, and trap metadata
    state: AtomicU32,
    exit_kind: u32,
    tid: AtomicU32,
    kick_requested: AtomicU32,
    warden_sleeping: AtomicU32,
    stub_sleeping: AtomicU32,
    signo: i32,
    si_code: i32,
    si_errno: i32,
    _pad0: u32,
    si_addr: u64,
    fault_esr: u64,
    _pad_cl0: [u8; 72],

    // Offset 128..416 (288 bytes): general-purpose regs + TPIDR_EL0 + orig_x0
    general: GeneralRegs,
    // Offset 416..944 (528 bytes, 16-byte aligned): NEON / FP state
    fp: FpState,
    // Pad slot to full 4 KiB page (zero false sharing across vCPUs).
    _pad_page: [u8; VCPU_SLOT_SIZE - 128 - size_of::<GeneralRegs>() - size_of::<FpState>()],
}

/// Complete shared-memory layout mapped `MAP_SHARED` into both warden and stub.
#[repr(C, align(4096))]
struct ShmRegion {
    header: ShmHeader,
    slots: [VcpuSlot; MAX_VCPU_SLOTS],
}

// Compile-time ABI assertions guaranteeing Rust structs match `global_asm!` offsets byte-for-byte.
const _: () = {
    assert!(size_of::<SockFilter>() == 8);
    assert!(size_of::<ShmHeader>() == SHM_HEADER_SIZE);
    assert!(size_of::<VcpuSlot>() == VCPU_SLOT_SIZE);
    assert!(size_of::<ShmRegion>() == SHM_TOTAL_SIZE);

    assert!(offset_of!(ShmHeader, magic) == 0);
    assert!(offset_of!(ShmHeader, spin_ticks) == 8);
    assert!(offset_of!(ShmHeader, stub_code_start) == 16);
    assert!(offset_of!(ShmHeader, stub_code_len) == 24);
    assert!(offset_of!(ShmHeader, bpf_len) == 32);
    assert!(offset_of!(ShmHeader, needs_maps_cleanup) == 36);
    assert!(offset_of!(ShmHeader, stub_init_errno) == 40);
    assert!(offset_of!(ShmHeader, ctrl_state) == 128);
    assert!(offset_of!(ShmHeader, ctrl_cmd) == 132);
    assert!(offset_of!(ShmHeader, ctrl_warden_sleeping) == 136);
    assert!(offset_of!(ShmHeader, ctrl_stub_sleeping) == 140);
    assert!(offset_of!(ShmHeader, ctrl_arg0) == 144);
    assert!(offset_of!(ShmHeader, ctrl_arg1) == 152);
    assert!(offset_of!(ShmHeader, ctrl_arg2) == 160);
    assert!(offset_of!(ShmHeader, ctrl_arg3) == 168);
    assert!(offset_of!(ShmHeader, ctrl_arg4) == 176);
    assert!(offset_of!(ShmHeader, ctrl_arg5) == 184);
    assert!(offset_of!(ShmHeader, ctrl_ret) == 192);
    assert!(offset_of!(ShmHeader, bpf_insns) == 256);

    assert!(offset_of!(VcpuSlot, state) == 0);
    assert!(offset_of!(VcpuSlot, exit_kind) == 4);
    assert!(offset_of!(VcpuSlot, tid) == 8);
    assert!(offset_of!(VcpuSlot, kick_requested) == 12);
    assert!(offset_of!(VcpuSlot, warden_sleeping) == 16);
    assert!(offset_of!(VcpuSlot, stub_sleeping) == 20);
    assert!(offset_of!(VcpuSlot, signo) == 24);
    assert!(offset_of!(VcpuSlot, si_code) == 28);
    assert!(offset_of!(VcpuSlot, si_errno) == 32);
    assert!(offset_of!(VcpuSlot, si_addr) == 40);
    assert!(offset_of!(VcpuSlot, fault_esr) == 48);
    assert!(offset_of!(VcpuSlot, general) == 128);
    assert!(offset_of!(VcpuSlot, fp) == 416);

    assert!(offset_of!(GeneralRegs, pt) == 0);
    assert!(offset_of!(GeneralRegs, tpidr_el0) == 272);
    assert!(offset_of!(GeneralRegs, orig_x0) == 280);
    assert!(offset_of!(FpState, vregs) == 0);
    assert!(offset_of!(FpState, fpsr) == 512);
    assert!(offset_of!(FpState, fpcr) == 516);
    assert!(offset_of!(FpState, _reserved) == 520);

    assert!(offset_of!(ShmRegion, header) == 0);
    assert!(offset_of!(ShmRegion, slots) == 4096);

    // Verify all fixed stub regions lie strictly inside `ARM64_LAYOUT.stub_reserved`
    // and never overlap each other.
    assert!(ARM64_LAYOUT.stub_reserved.contains_range(
        STUB_CODE_PROBE_START as u64,
        (STUB_CODE_PROBE_LIMIT - STUB_CODE_PROBE_START) as u64,
    ));
    assert!(STUB_CODE_PROBE_LIMIT as u64 <= STUB_LEADER_STACK_BASE);
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains_range(STUB_LEADER_STACK_BASE, STUB_LEADER_STACK_MAP_LEN)
    );
    assert!(STUB_LEADER_STACK_BASE + STUB_LEADER_STACK_MAP_LEN <= STUB_SHM_ADDR);
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains_range(STUB_SHM_ADDR, SHM_TOTAL_SIZE as u64)
    );
    assert!(STUB_SHM_ADDR + (SHM_TOTAL_SIZE as u64) <= STUB_ALTSTACKS_BASE);
    assert!(ARM64_LAYOUT.stub_reserved.contains_range(
        STUB_ALTSTACKS_BASE,
        (MAX_VCPU_SLOTS as u64) * VCPU_REGION_STRIDE,
    ));
};

// ============================================================================
// Position-independent AArch64 systrap stub machine code
// ============================================================================
//
// Copied once per warden process into an RX page strictly inside
// `ARM64_LAYOUT.stub_reserved`. Zero external relocations, zero libc calls,
// zero TLS reads; safe after unmapping the entire warden address space.
global_asm!(
    ".pushsection .text.rvisor_systrap_stub, \"ax\", @progbits",
    ".balign 16",
    ".globl __rvisor_systrap_stub_start",
    ".hidden __rvisor_systrap_stub_start",
    ".globl __rvisor_systrap_stub_end",
    ".hidden __rvisor_systrap_stub_end",
    "__rvisor_systrap_stub_start:",
    // ========================================================================
    // Entry point from `clone_to_stub(CLONE_FILES | SIGCHLD)`:
    //   x10 = expected_ppid (warden TGID)
    //   x11 = shm_fd
    //   x12 = shm_size
    //   x13 = stub_code_start
    //   x14 = stub_code_len
    // Runs stackless until `STUB_LEADER_STACK_BASE` is mapped.
    // ========================================================================
    "mov x19, x10", // expected_ppid
    "mov x21, x11", // shm_fd
    "mov x22, x12", // shm_size
    "mov x23, x13", // stub_code_start
    "mov x24, x14", // stub_code_len
    // 1. prctl(PR_SET_PDEATHSIG = 1, SIGKILL = 9, 0, 0, 0)
    "mov x0, #1",
    "mov x1, #9",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167", // SYS_PRCTL
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_fatal_early",
    // 2. Verify parent did not exit before PR_SET_PDEATHSIG took effect.
    "mov x8, #173", // SYS_GETPPID
    "svc #0",
    "cmp x0, x19",
    "b.ne .Lsystrap_parent_dead",
    // 3. Detach from parent session/process group (ignore error).
    "mov x8, #157", // SYS_SETSID
    "svc #0",
    // 4. Unmap everything below `stub_code_start` (`[0, stub_code_start)`).
    "cbz x23, 1f",
    "mov x0, #0",
    "mov x1, x23",
    "mov x8, #215", // SYS_MUNMAP
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_fatal_early",
    "1:",
    // 5. Unmap everything above `stub_code_end` up to 48-bit `TASK_SIZE` (`1 << 48`).
    //    If kernel `TASK_SIZE < (1 << 48)` (`-EINVAL = -22`), record `x25 = 1`
    //    so the warden performs `/proc/<stub_pid>/maps` cleanup via `CMD_UNMAP`.
    "mov x25, #0",
    "add x0, x23, x24",     // upper_start = stub_code_end
    "movz x1, #1, lsl #48", // 0x0001_0000_0000_0000
    "subs x1, x1, x0",      // upper_len
    "b.ls 2f",
    "mov x8, #215", // SYS_MUNMAP
    "svc #0",
    "cmn x0, #4095",
    "b.lo 2f",
    "cmn x0, #22", // -EINVAL?
    "b.ne .Lsystrap_fatal_early",
    "mov x25, #1",
    "2:",
    // 6. Map shared memory `shm_fd` (`x21`, length `x22`) at `STUB_SHM_ADDR` (`0x7f00_0200_0000`).
    "movz x20, #0x0200, lsl #16",
    "movk x20, #0x7F00, lsl #32",
    "mov x0, x20",
    "mov x1, x22",
    "mov x2, #3",    // PROT_READ | PROT_WRITE
    "mov x3, #0x11", // MAP_SHARED | MAP_FIXED
    "mov x4, x21",   // shm_fd
    "mov x5, #0",
    "mov x8, #222", // SYS_MMAP
    "svc #0",
    "cmp x0, x20",
    "b.ne .Lsystrap_fatal_early",
    // Publish `needs_maps_cleanup` (`w25`) in `ShmHeader + 36`.
    "str w25, [x20, #36]",
    // 7. Map stub leader stack at `STUB_LEADER_STACK_BASE` (`0x7f00_0100_0000`, 20 KiB):
    //    `+0x0000..+0x1000` PROT_NONE guard, `+0x1000..+0x5000` RW stack.
    "movz x19, #0x0100, lsl #16",
    "movk x19, #0x7F00, lsl #32",
    "mov x0, x19",
    "mov x1, #0x5000",
    "mov x2, #0",    // PROT_NONE
    "mov x3, #0x32", // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED
    "mov x4, #-1",
    "mov x5, #0",
    "mov x8, #222", // SYS_MMAP
    "svc #0",
    "cmp x0, x19",
    "b.ne .Lsystrap_boot_err",
    "add x0, x19, #0x1000",
    "mov x1, #0x4000",
    "mov x2, #3",   // PROT_READ | PROT_WRITE
    "mov x8, #226", // SYS_MPROTECT
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    "add x0, x19, #0x5000",
    "mov sp, x0",
    // 8. Install `SA_SIGINFO | SA_ONSTACK | SA_RESTORER` signal handlers on leader
    //    (inherited by all vCPU threads via `CLONE_SIGHAND`).
    //    `sa_mask = !0u64` blocks all catchable signals while any handler runs.
    "sub sp, sp, #32",
    "adr x9, .Lsystrap_sighandler",
    "adr x10, .Lsystrap_restorer",
    "mov x11, #-1",
    // 8a. SIGSYS (31) with `SA_SIGINFO | SA_ONSTACK | SA_RESTORER | SA_RESTART` (0x1C00_0004)
    //     so Linux preserves 64-bit `x0` for `-ERESTARTSYS (-512)` and `-ERESTARTNOINTR (-513)`.
    "movz x12, #0x0004",
    "movk x12, #0x1C00, lsl #16",
    "stp x9, x12, [sp, #0]",
    "stp x10, x11, [sp, #16]",
    "mov x0, #31", // SIGSYS
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134", // SYS_RT_SIGACTION
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // 8b. SIGSEGV(11), SIGBUS(7), SIGILL(4), SIGTRAP(5), SIGFPE(8), SIGUSR1(10)
    //     with `SA_SIGINFO | SA_ONSTACK | SA_RESTORER` (0x0C00_0004).
    "movz x12, #0x0004",
    "movk x12, #0x0C00, lsl #16",
    "str x12, [sp, #8]",
    // SIGSEGV (11)
    "mov x0, #11",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // SIGBUS (7)
    "mov x0, #7",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // SIGILL (4)
    "mov x0, #4",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // SIGTRAP (5)
    "mov x0, #5",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // SIGFPE (8)
    "mov x0, #8",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // SIGUSR1 (10)
    "mov x0, #10",
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #134",
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    "add sp, sp, #32",
    // 9. Install seccomp-BPF filter:
    //    prctl(PR_SET_NO_NEW_PRIVS = 38, 1, 0, 0, 0)
    //    prctl(PR_SET_SECCOMP = 22, SECCOMP_MODE_FILTER = 2, &prog, 0, 0)
    "mov x0, #38",
    "mov x1, #1",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167", // SYS_PRCTL
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    "sub sp, sp, #16",
    "ldr w9, [x20, #32]",    // ShmHeader.bpf_len
    "add x10, x20, #256",    // &ShmHeader.bpf_insns[0]
    "stp x9, x10, [sp, #0]", // struct sock_fprog { u16 len; pad[3]; ptr }
    "mov x0, #22",           // PR_SET_SECCOMP
    "mov x1, #2",            // SECCOMP_MODE_FILTER
    "mov x2, sp",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167", // SYS_PRCTL
    "svc #0",
    "add sp, sp, #16",
    "cmn x0, #4095",
    "b.hs .Lsystrap_boot_err",
    // 10. Signal boot complete (`CTRL_BOOTING -> CTRL_RESP`) and wake warden.
    "add x21, x20, #128", // x21 = &ShmHeader.ctrl_state
    "ldr x22, [x20, #8]", // x22 = ShmHeader.spin_ticks
    "mov w9, #1",         // CTRL_RESP
    "stlr w9, [x21]",
    "dmb ish",
    "mov x0, x21",
    "mov x1, #1", // FUTEX_WAKE
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98", // SYS_FUTEX
    "svc #0",
    // ========================================================================
    // Stub leader command loop (`x20 = STUB_SHM_ADDR`, `x21 = &ctrl_state`,
    // `x22 = spin_ticks`).
    // ========================================================================
    ".Lsystrap_leader_loop:",
    // Spin up to `spin_ticks` (`x22`) waiting for `ctrl_state == CTRL_REQ (2)`.
    "ldar w9, [x21]",
    "cmp w9, #2",
    "b.eq .Lsystrap_leader_dispatch",
    "cbz x22, .Lsystrap_leader_sleep",
    "mrs x10, cntvct_el0",
    ".Lsystrap_leader_spin:",
    "yield",
    "ldar w9, [x21]",
    "cmp w9, #2",
    "b.eq .Lsystrap_leader_dispatch",
    "mrs x11, cntvct_el0",
    "sub x11, x11, x10",
    "cmp x11, x22",
    "b.lo .Lsystrap_leader_spin",
    // Dekker sleep: `ctrl_stub_sleeping = 1; dmb ish; recheck ctrl_state`.
    ".Lsystrap_leader_sleep:",
    "mov w12, #1",
    "str w12, [x20, #140]", // ctrl_stub_sleeping = 1
    "dmb ish",
    "ldar w9, [x21]",
    "cmp w9, #2",
    "b.eq .Lsystrap_leader_wake_clear",
    "mov x0, x21",
    "mov x1, #0", // FUTEX_WAIT (shared bucket)
    "mov w2, w9",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98", // SYS_FUTEX
    "svc #0",
    "str wzr, [x20, #140]", // ctrl_stub_sleeping = 0
    "b .Lsystrap_leader_loop",
    ".Lsystrap_leader_wake_clear:",
    "str wzr, [x20, #140]", // ctrl_stub_sleeping = 0
    ".Lsystrap_leader_dispatch:",
    "ldr w9, [x20, #132]", // ctrl_cmd
    "cmp w9, #1",          // CMD_MAP
    "b.eq .Lsystrap_cmd_map",
    "cmp w9, #2", // CMD_PROTECT
    "b.eq .Lsystrap_cmd_protect",
    "cmp w9, #3", // CMD_UNMAP
    "b.eq .Lsystrap_cmd_unmap",
    "cmp w9, #4", // CMD_SPAWN_VCPU
    "b.eq .Lsystrap_cmd_spawn_vcpu",
    "cmp w9, #5", // CMD_EXIT
    "b.eq .Lsystrap_cmd_exit",
    "mov x0, #-22", // -EINVAL
    "b .Lsystrap_leader_reply",
    // --- CMD_MAP ---
    ".Lsystrap_cmd_map:",
    "ldr x0, [x20, #144]",
    "ldr x1, [x20, #152]",
    "ldr x2, [x20, #160]",
    "ldr x3, [x20, #168]",
    "ldr x4, [x20, #176]",
    "ldr x5, [x20, #184]",
    "mov x8, #222", // SYS_MMAP
    "svc #0",
    "b .Lsystrap_leader_reply",
    // --- CMD_PROTECT ---
    ".Lsystrap_cmd_protect:",
    "ldr x0, [x20, #144]",
    "ldr x1, [x20, #152]",
    "ldr x2, [x20, #160]",
    "mov x8, #226", // SYS_MPROTECT
    "svc #0",
    "b .Lsystrap_leader_reply",
    // --- CMD_UNMAP ---
    ".Lsystrap_cmd_unmap:",
    "ldr x0, [x20, #144]",
    "ldr x1, [x20, #152]",
    "mov x8, #215", // SYS_MUNMAP
    "svc #0",
    "b .Lsystrap_leader_reply",
    // --- CMD_EXIT ---
    ".Lsystrap_cmd_exit:",
    "mov x0, #0",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    // --- CMD_SPAWN_VCPU(arg0 = slot_idx) ---
    ".Lsystrap_cmd_spawn_vcpu:",
    "ldr x9, [x20, #144]", // slot_idx
    // x23 = region_base = STUB_ALTSTACKS_BASE + (slot_idx << 16)
    "movz x23, #0x1000, lsl #16",
    "movk x23, #0x7F00, lsl #32",
    "add x23, x23, x9, lsl #16",
    // x24 = slot_ptr = STUB_SHM_ADDR + 4096 + (slot_idx << 12)
    "add x24, x20, #4096",
    "add x24, x24, x9, lsl #12",
    // Map 64 KiB `PROT_NONE` guard container at `region_base`.
    "mov x0, x23",
    "mov x1, #0x10000",
    "mov x2, #0",    // PROT_NONE
    "mov x3, #0x32", // MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED
    "mov x4, #-1",
    "mov x5, #0",
    "mov x8, #222", // SYS_MMAP
    "svc #0",
    "cmp x0, x23",
    "b.ne .Lsystrap_leader_reply",
    // Enable 32 KiB RW signal altstack at `region_base + 0x1000..+0x9000`.
    "add x0, x23, #0x1000",
    "mov x1, #0x8000",
    "mov x2, #3",   // PROT_READ | PROT_WRITE
    "mov x8, #226", // SYS_MPROTECT
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_spawn_fail_unmap",
    // Enable 16 KiB RW bootstrap stack at `region_base + 0xA000..+0xE000`.
    "add x0, x23, #0xA000",
    "mov x1, #0x4000",
    "mov x2, #3",   // PROT_READ | PROT_WRITE
    "mov x8, #226", // SYS_MPROTECT
    "svc #0",
    "cmn x0, #4095",
    "b.hs .Lsystrap_spawn_fail_unmap",
    // Initialize slot state to `SLOT_BOOTING (1)` and zero synchronization flags.
    "str wzr, [x24, #4]",  // exit_kind = 0
    "str wzr, [x24, #8]",  // tid = 0
    "str wzr, [x24, #12]", // kick_requested = 0
    "str wzr, [x24, #16]", // warden_sleeping = 0
    "str wzr, [x24, #20]", // stub_sleeping = 0
    "mov w9, #1",          // SLOT_BOOTING
    "stlr w9, [x24]",
    // Clone vCPU thread sharing mm/files/sighand with `tls = 0` (`rseq == NULL`).
    "movz x0, #0x0F00",          // CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND
    "movk x0, #0x0009, lsl #16", // |CLONE_THREAD|CLONE_SETTLS
    "add x1, x23, #0xE000",      // child bootstrap stack top (16-byte aligned)
    "mov x2, #0",
    "mov x3, #0", // tls = 0
    "mov x4, #0",
    "mov x8, #220", // SYS_CLONE
    "svc #0",
    "cbz x0, .Lsystrap_vcpu_entry",
    "cmn x0, #4095",
    "b.lo .Lsystrap_leader_reply",
    ".Lsystrap_spawn_fail_unmap:",
    "mov x25, x0", // preserve -errno
    "mov x0, x23",
    "mov x1, #0x10000",
    "mov x8, #215", // SYS_MUNMAP
    "svc #0",
    "mov x0, x25",
    // --- Reply & wake warden if sleeping ---
    ".Lsystrap_leader_reply:",
    "str x0, [x20, #192]", // ctrl_ret = x0
    "mov w9, #1",          // CTRL_RESP
    "stlr w9, [x21]",
    "dmb ish",
    "ldr w10, [x20, #136]", // ctrl_warden_sleeping
    "cbz w10, .Lsystrap_leader_loop",
    "mov x0, x21",
    "mov x1, #1", // FUTEX_WAKE (shared bucket)
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98", // SYS_FUTEX
    "svc #0",
    "b .Lsystrap_leader_loop",
    // ========================================================================
    // Newly cloned vCPU thread entry (`x23 = region_base`, `x24 = slot_ptr`,
    // `sp = region_base + 0xE000`, all signals still masked from leader).
    // ========================================================================
    ".Lsystrap_vcpu_entry:",
    // 1. Install 32 KiB `sigaltstack` (`[region_base + 0x1000, +0x9000)`).
    "sub sp, sp, #32",
    "add x9, x23, #0x1000", // ss_sp
    "mov x10, #0",          // ss_flags = 0, _pad = 0
    "mov x11, #0x8000",     // ss_size = 32 KiB
    "stp x9, x10, [sp, #0]",
    "str x11, [sp, #16]",
    "mov x0, sp",
    "mov x1, #0",
    "mov x8, #132", // SYS_SIGALTSTACK
    "svc #0",
    "add sp, sp, #32",
    "cmn x0, #4095",
    "b.hs .Lsystrap_vcpu_fatal",
    // 2. Record `slot.tid = gettid()`.
    "mov x8, #178", // SYS_GETTID
    "svc #0",
    "mov x25, x0", // tid
    "add x9, x24, #8",
    "stlr w25, [x9]", // slot.tid = tid (Release)
    // 3. Unmask all signals (`rt_sigprocmask(SIG_SETMASK, &0, NULL, 8)`).
    "sub sp, sp, #16",
    "str xzr, [sp, #0]",
    "mov x0, #2", // SIG_SETMASK
    "mov x1, sp",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #135", // SYS_RT_SIGPROCMASK
    "svc #0",
    "add sp, sp, #16",
    "cmn x0, #4095",
    "b.hs .Lsystrap_vcpu_fatal",
    // 4. Raise `SIGUSR1` on self to enter the signal handler on the altstack;
    //    the handler transitions `SLOT_BOOTING -> SLOT_IDLE`, waits for the
    //    first `SLOT_RESUME`, populates `ucontext`, and `rt_sigreturn`s into guest!
    "mov x8, #172", // SYS_GETPID
    "svc #0",
    "mov x1, x25",  // tid
    "mov x2, #10",  // SIGUSR1
    "mov x8, #131", // SYS_TGKILL
    "svc #0",
    ".Lsystrap_vcpu_fatal:",
    "mov x0, #91",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    // ========================================================================
    // Unified signal handler (`x0 = signo, x1 = siginfo*, x2 = ucontext*`,
    // `sp` is on this vCPU's 32 KiB `SA_ONSTACK` altstack, `x30 = restorer`).
    // ========================================================================
    ".balign 16",
    ".Lsystrap_sighandler:",
    "stp x29, x30, [sp, #-64]!",
    "stp x19, x20, [sp, #16]",
    "stp x21, x22, [sp, #32]",
    "stp x23, x24, [sp, #48]",
    "mov x23, x0", // signo
    "mov x22, x1", // siginfo*
    "mov x21, x2", // ucontext*
    // Identify this vCPU's `slot_ptr` (`x19`) from `sp` in 4 instructions (zero syscalls!).
    "movz x9, #0x1000, lsl #16",
    "movk x9, #0x7F00, lsl #32", // STUB_ALTSTACKS_BASE
    "mov x10, sp",
    "sub x10, x10, x9",
    "lsr x10, x10, #16", // slot_idx = (sp - STUB_ALTSTACKS_BASE) >> 16
    "movz x20, #0x0200, lsl #16",
    "movk x20, #0x7F00, lsl #32", // x20 = STUB_SHM_ADDR
    "add x19, x20, #4096",
    "add x19, x19, x10, lsl #12", // x19 = slot_ptr
    "ldr x24, [x20, #8]",         // x24 = spin_ticks
    // Check if this is the initial bootstrap `SIGUSR1` (`slot.state == SLOT_BOOTING (1)`).
    "ldar w9, [x19]",
    "cmp w9, #1", // SLOT_BOOTING
    "b.ne .Lsystrap_handle_trap",
    // Bootstrap complete: transition `SLOT_BOOTING -> SLOT_IDLE (2)` and wake warden.
    "mov w9, #2", // SLOT_IDLE
    "stlr w9, [x19]",
    "dmb ish",
    "mov x0, x19",
    "mov x1, #1", // FUTEX_WAKE
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98", // SYS_FUTEX
    "svc #0",
    "b .Lsystrap_wait_resume",
    // --- Guest trap / fault / kick handling ---
    ".Lsystrap_handle_trap:",
    // Check `SIGUSR1 (10)` first: ignore stale/spurious kicks when `kick_requested == 0`.
    "cmp w23, #10", // SIGUSR1
    "b.ne .Lsystrap_not_kick",
    "add x9, x19, #12",
    "ldar w10, [x9]", // slot.kick_requested
    "cbnz w10, .Lsystrap_is_kick",
    // Spurious/stale SIGUSR1 from an earlier run: return directly to guest via `rt_sigreturn`!
    "ldp x23, x24, [sp, #48]",
    "ldp x21, x22, [sp, #32]",
    "ldp x19, x20, [sp, #16]",
    "ldp x29, x30, [sp], #64",
    "ret",
    ".Lsystrap_is_kick:",
    "mov w9, #4", // EXIT_KICKED
    "str w9, [x19, #4]",
    "str xzr, [x19, #48]", // fault_esr = 0
    "b .Lsystrap_save_state",
    ".Lsystrap_not_kick:",
    "cmp w23, #31", // SIGSYS
    "b.ne .Lsystrap_not_sys",
    "mov w9, #1", // EXIT_SYSCALL
    "str w9, [x19, #4]",
    "str xzr, [x19, #48]",
    "b .Lsystrap_save_state",
    ".Lsystrap_not_sys:",
    "cmp w23, #11", // SIGSEGV
    "b.eq .Lsystrap_is_fault",
    "cmp w23, #7", // SIGBUS
    "b.eq .Lsystrap_is_fault",
    // Synchronous trap (`SIGILL`, `SIGTRAP`, `SIGFPE`, etc.).
    "mov w9, #3", // EXIT_SIGNAL
    "str w9, [x19, #4]",
    "str xzr, [x19, #48]",
    "b .Lsystrap_save_state",
    // Fault (`SIGSEGV` / `SIGBUS`): parse `ESR_MAGIC (0x4553_5201)` from
    // `ucontext.uc_mcontext.__reserved` (`ucontext + 464`, 4096 bytes).
    ".Lsystrap_is_fault:",
    "mov w9, #2", // EXIT_FAULT
    "str w9, [x19, #4]",
    "add x10, x21, #464", // reserved_base
    "mov x11, #0",        // off = 0
    "movz w12, #0x5201",
    "movk w12, #0x4553, lsl #16", // ESR_MAGIC
    "mov x15, #0",                // default esr = 0
    ".Lsystrap_esr_loop:",
    "add x13, x11, #8",
    "cmp x13, #4096",
    "b.hi .Lsystrap_esr_done",
    "ldr w13, [x10, x11]", // head.magic
    "add x14, x11, #4",
    "ldr w14, [x10, x14]", // head.size
    "cmp w13, w12",
    "b.ne .Lsystrap_esr_next",
    "cmp w14, #16",
    "b.lo .Lsystrap_esr_done",
    "add x13, x11, #16",
    "cmp x13, #4096",
    "b.hi .Lsystrap_esr_done",
    "add x13, x11, #8",
    "ldr x15, [x10, x13]", // esr_context.esr
    "b .Lsystrap_esr_done",
    ".Lsystrap_esr_next:",
    "cbz w13, .Lsystrap_esr_done",
    "cmp w14, #16",
    "b.lo .Lsystrap_esr_done",
    "tst w14, #15",
    "b.ne .Lsystrap_esr_done",
    "add x11, x11, x14",
    "b .Lsystrap_esr_loop",
    ".Lsystrap_esr_done:",
    "str x15, [x19, #48]", // slot.fault_esr
    // --- Save siginfo + general regs + TPIDR_EL0 + FPSIMD state to `VcpuSlot` ---
    ".Lsystrap_save_state:",
    // siginfo fields: signo(+0), errno(+4), code(+8), addr/call_addr(+16)
    "ldr w9, [x22, #0]",
    "ldr w10, [x22, #4]",
    "ldr w11, [x22, #8]",
    "ldr x12, [x22, #16]",
    "str w9, [x19, #24]",  // slot.signo
    "str w11, [x19, #28]", // slot.si_code
    "str w10, [x19, #32]", // slot.si_errno
    "str x12, [x19, #40]", // slot.si_addr
    // Copy `ucontext + 184..456` (`x[0..31], sp, pc, pstate` = 272 bytes = 17 pairs)
    // into `slot + 128..400`.
    "add x10, x21, #184",
    "add x11, x19, #128",
    "mov x12, #17",
    "1:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne 1b",
    // Save `tpidr_el0` (1 cycle!) into `slot + 400`.
    "mrs x13, tpidr_el0",
    "str x13, [x19, #400]",
    // Walk `ucontext.__reserved` (`ucontext + 464`) for `FPSIMD_MAGIC (0x4650_8001)`
    // (offset 0 on the fast path) and transpose `(head, fpsr, fpcr, vregs)` ->
    // `FpState { vregs, fpsr, fpcr, _reserved: [0, 0] }`.
    "add x10, x21, #464",
    "mov x11, #0",
    "movz w12, #0x8001",
    "movk w12, #0x4650, lsl #16", // FPSIMD_MAGIC
    ".Lsystrap_fp_find:",
    "add x13, x11, #8",
    "cmp x13, #4096",
    "b.hi .Lsystrap_fp_done",
    "ldr w13, [x10, x11]", // head.magic
    "add x14, x11, #4",
    "ldr w14, [x10, x14]", // head.size
    "cmp w13, w12",
    "b.ne .Lsystrap_fp_next",
    "cmp w14, #528",
    "b.ne .Lsystrap_fp_done",
    "add x13, x11, #528",
    "cmp x13, #4096",
    "b.hi .Lsystrap_fp_done",
    // Found `fpsimd_context` at `x10 + x11`.
    "add x10, x10, x11",
    "ldr x13, [x10, #8]",   // (fpsr: u32, fpcr: u32)
    "str x13, [x19, #928]", // slot.fp.{fpsr, fpcr}
    "str xzr, [x19, #936]", // slot.fp._reserved = [0, 0]
    "add x10, x10, #16",    // &fpsimd_context.vregs[0]
    "add x11, x19, #416",   // &slot.fp.vregs[0]
    "mov x12, #32",         // 32 x 128-bit = 512 bytes
    "2:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne 2b",
    "b .Lsystrap_fp_done",
    ".Lsystrap_fp_next:",
    "cbz w13, .Lsystrap_fp_done",
    "cmp w14, #16",
    "b.lo .Lsystrap_fp_done",
    "tst w14, #15",
    "b.ne .Lsystrap_fp_done",
    "add x11, x11, x14",
    "b .Lsystrap_fp_find",
    ".Lsystrap_fp_done:",
    // Publish `SLOT_EXITED (5)` and wake warden ONLY if `warden_sleeping != 0`.
    "mov w9, #5", // SLOT_EXITED
    "stlr w9, [x19]",
    "dmb ish",
    "ldr w10, [x19, #16]", // slot.warden_sleeping
    "cbz w10, .Lsystrap_wait_resume",
    "mov x0, x19",
    "mov x1, #1", // FUTEX_WAKE (shared bucket)
    "mov x2, #1",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98", // SYS_FUTEX
    "svc #0",
    // --- Wait for `SLOT_RESUME (3)` or `SLOT_EXIT (6)` (spin-then-futex) ---
    ".Lsystrap_wait_resume:",
    "ldar w9, [x19]",
    "cmp w9, #3", // SLOT_RESUME
    "b.eq .Lsystrap_restore_and_resume",
    "cmp w9, #6", // SLOT_EXIT
    "b.eq .Lsystrap_vcpu_exit",
    "cbz x24, .Lsystrap_vcpu_sleep",
    "mrs x10, cntvct_el0",
    ".Lsystrap_vcpu_spin:",
    "yield",
    "ldar w9, [x19]",
    "cmp w9, #3",
    "b.eq .Lsystrap_restore_and_resume",
    "cmp w9, #6",
    "b.eq .Lsystrap_vcpu_exit",
    "mrs x11, cntvct_el0",
    "sub x11, x11, x10",
    "cmp x11, x24",
    "b.lo .Lsystrap_vcpu_spin",
    // Dekker sleep: `stub_sleeping = 1; dmb ish; recheck slot.state`.
    ".Lsystrap_vcpu_sleep:",
    "mov w12, #1",
    "str w12, [x19, #20]", // slot.stub_sleeping = 1
    "dmb ish",
    "ldar w9, [x19]",
    "cmp w9, #3",
    "b.eq .Lsystrap_vcpu_wake_clear",
    "cmp w9, #6",
    "b.eq .Lsystrap_vcpu_exit",
    "mov x0, x19",
    "mov x1, #0", // FUTEX_WAIT (shared bucket)
    "mov w2, w9",
    "mov x3, #0",
    "mov x4, #0",
    "mov x5, #0",
    "mov x8, #98", // SYS_FUTEX
    "svc #0",
    "str wzr, [x19, #20]", // slot.stub_sleeping = 0
    "b .Lsystrap_wait_resume",
    ".Lsystrap_vcpu_wake_clear:",
    "str wzr, [x19, #20]",
    // --- Restore updated regs + TPIDR_EL0 + FPSIMD into `ucontext` & return ---
    ".Lsystrap_restore_and_resume:",
    // Copy `slot + 128..400` -> `ucontext + 184..456` (272 bytes = 17 pairs).
    "add x10, x19, #128",
    "add x11, x21, #184",
    "mov x12, #17",
    "3:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne 3b",
    // Restore `tpidr_el0` (1 cycle!).
    "ldr x13, [x19, #400]",
    "msr tpidr_el0, x13",
    // Write `fpsimd_context` + `(0, 0)` end marker at `ucontext + 464` (`__reserved[0]`).
    "add x11, x21, #464",
    "movz w12, #0x8001",
    "movk w12, #0x4650, lsl #16", // FPSIMD_MAGIC
    "mov w13, #528",              // FPSIMD_CONTEXT_SIZE
    "str w12, [x11, #0]",
    "str w13, [x11, #4]",
    "ldr x14, [x19, #928]", // (fpsr: u32, fpcr: u32)
    "str x14, [x11, #8]",
    "add x10, x19, #416", // &slot.fp.vregs[0]
    "add x11, x11, #16",  // &fpsimd_context.vregs[0]
    "mov x12, #32",       // 32 x 128-bit = 512 bytes
    "4:",
    "ldp x13, x14, [x10], #16",
    "stp x13, x14, [x11], #16",
    "subs x12, x12, #1",
    "b.ne 4b",
    // End marker `{ magic: 0, size: 0 }` immediately after `fpsimd_context` (`x11` is at +528).
    "str xzr, [x11, #0]",
    // Epilogue: restore entry `sp` and `x30` (`sa_restorer`) and `ret` into `rt_sigreturn`.
    "ldp x23, x24, [sp, #48]",
    "ldp x21, x22, [sp, #32]",
    "ldp x19, x20, [sp, #16]",
    "ldp x29, x30, [sp], #64",
    "ret",
    // Clean vCPU thread exit on `SLOT_EXIT`.
    ".Lsystrap_vcpu_exit:",
    "mov x0, #0",
    "mov x8, #93", // SYS_EXIT
    "svc #0",
    "brk #1",
    // ========================================================================
    // Dedicated in-stub `SA_RESTORER` (`rt_sigreturn`, independent of host vDSO).
    // ========================================================================
    ".balign 8",
    ".Lsystrap_restorer:",
    "mov x8, #139", // SYS_RT_SIGRETURN
    "svc #0",
    "brk #2",
    // ========================================================================
    // Bootstrap error exits.
    // ========================================================================
    ".Lsystrap_boot_err:",
    "neg x0, x0",
    "str w0, [x20, #40]", // ShmHeader.stub_init_errno
    "mov x8, #94",        // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    ".Lsystrap_fatal_early:",
    "neg x0, x0",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    ".Lsystrap_parent_dead:",
    "mov x0, #1",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    "__rvisor_systrap_stub_end:",
    ".popsection",
);

unsafe extern "C" {
    static __rvisor_systrap_stub_start: u8;
    static __rvisor_systrap_stub_end: u8;
}

// ============================================================================
// Stub RX code page mapping (once per process, strictly inside `stub_reserved`)
// ============================================================================

#[derive(Copy, Clone, Debug)]
struct StubCodePage {
    start: usize,
    len: usize,
}

fn ensure_stub_code_page() -> Result<StubCodePage, PlatformError> {
    static STUB_CODE: OnceLock<Result<StubCodePage, i32>> = OnceLock::new();
    (*STUB_CODE.get_or_init(init_stub_code_page)).map_err(errno_to_platform)
}

fn init_stub_code_page() -> Result<StubCodePage, i32> {
    let page_size = sys::host_page_size().max(ARM64_LAYOUT.page_size as usize);
    let start_sym = (&raw const __rvisor_systrap_stub_start) as usize;
    let end_sym = (&raw const __rvisor_systrap_stub_end) as usize;
    let stub_len = end_sym - start_sym;
    assert!(
        stub_len > 0 && stub_len <= 16 * page_size,
        "systrap stub code ({stub_len} bytes) unexpectedly large"
    );

    let map_len = stub_len.next_multiple_of(page_size);
    let mut cand = STUB_CODE_PROBE_START;
    let mut mapped: Option<usize> = None;
    let mut last_errno = Errno::ENOMEM.raw();

    while cand
        .checked_add(map_len)
        .is_some_and(|e| e <= STUB_CODE_PROBE_LIMIT)
    {
        // SAFETY: `MAP_FIXED_NOREPLACE` fails with `EEXIST` instead of overwriting
        // any existing warden mapping (including `PtracePlatform`'s stub page).
        match unsafe {
            sys::mmap(
                cand,
                map_len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE) as usize,
                -1,
                0,
            )
        } {
            Ok(addr) if addr == cand => {
                mapped = Some(addr);
                break;
            }
            Ok(other) => {
                let _ = unsafe { sys::munmap(other, map_len) };
                last_errno = Errno::EEXIST.raw();
            }
            Err(e) => {
                last_errno = e;
            }
        }
        cand += page_size;
    }

    let stub_addr = mapped.ok_or(last_errno)?;
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains_range(stub_addr as u64, map_len as u64),
        "systrap stub code must live strictly inside ARM64_LAYOUT.stub_reserved"
    );

    // SAFETY: `stub_addr` is a freshly mapped RW anonymous region of `map_len >= stub_len`
    // bytes, and `start_sym..end_sym` is our static PIC stub machine code.
    unsafe {
        core::ptr::copy_nonoverlapping(start_sym as *const u8, stub_addr as *mut u8, stub_len);
        flush_icache_range_aarch64(stub_addr, stub_len);
        if let Err(e) = sys::mprotect(stub_addr, map_len, (PROT_READ | PROT_EXEC) as usize) {
            let _ = sys::munmap(stub_addr, map_len);
            return Err(e);
        }
    }

    Ok(StubCodePage {
        start: stub_addr,
        len: map_len,
    })
}

// ============================================================================
// Process-wide raw spawner thread (`rseq == NULL`, `TPIDR_EL0 == 0`)
// ============================================================================
//
// Just like `PtracePlatform`, spawning stubs from a raw `SYS_CLONE` thread
// (`CLONE_SETTLS(0)`, all signals masked) ensures Linux `rseq_fork()` leaves
// `rseq == NULL` in the spawner AND in every stub process it clones, so the
// stub never faults in `rseq_handle_notify_resume` after unmapping glibc TLS.
//
// Because `SeccompTrapPlatform` uses ZERO `ptrace`, one persistent process-wide
// spawner thread serves all `SeccompTrapAddressSpace` instances cleanly; since
// it never exits before the warden process exits, `PR_SET_PDEATHSIG(SIGKILL)`
// fires if and only if the warden process dies.

const SPAWNER_GUARD_SIZE: usize = ARM64_LAYOUT.page_size as usize;
const SPAWNER_STACK_SIZE: usize = 64 * 1024;
const SPAWNER_MAP_SIZE: usize = SPAWNER_GUARD_SIZE + SPAWNER_STACK_SIZE;

const SPAWNER_IDLE: u32 = 0;
const SPAWNER_REQ: u32 = 1;
const SPAWNER_RESP: u32 = 2;

#[derive(Copy, Clone)]
struct SpawnReq {
    stub: StubCodePage,
    shm_fd: i32,
    shm_size: usize,
}

struct SpawnerShared {
    state: AtomicU32,
    req: UnsafeCell<SpawnReq>,
    resp: UnsafeCell<Result<i32, i32>>,
}

// SAFETY: `req` and `resp` are strictly sequenced by `Acquire`/`Release` on `state`
// and caller-side `call_lock`.
unsafe impl Sync for SpawnerShared {}

struct SpawnerHandle {
    shared: &'static SpawnerShared,
    call_lock: Mutex<()>,
}

/// Raw `clone(2)` spawning a stub process that branches straight to `stub_entry`
/// without touching stack memory or libc.
#[inline(never)]
unsafe fn clone_to_systrap_stub(
    flags: usize,
    stub_entry: usize,
    expected_ppid: usize,
    shm_fd: usize,
    shm_size: usize,
    stub_code_start: usize,
    stub_code_len: usize,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") flags as isize => ret,
            in("x1") 0usize,
            in("x2") 0usize,
            in("x3") 0usize,
            in("x4") 0usize,
            in("x9") stub_entry,
            in("x10") expected_ppid,
            in("x11") shm_fd,
            in("x12") shm_size,
            in("x13") stub_code_start,
            in("x14") stub_code_len,
            options(nostack),
        );
    }
    ret
}

#[inline(never)]
unsafe fn clone_raw_spawner_thread(
    flags: usize,
    stack_top: usize,
    entry: extern "C" fn(*const SpawnerShared) -> !,
    arg: *const SpawnerShared,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            "mov x29, #0",
            "mov x30, #0",
            "mov x0, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") flags as isize => ret,
            in("x1") stack_top,
            in("x2") 0usize,
            in("x3") 0usize, // tls = 0 -> rseq == NULL
            in("x4") 0usize,
            in("x9") entry as usize,
            in("x10") arg as usize,
            options(nostack),
        );
    }
    ret
}

extern "C" fn spawner_thread_entry(shared_ptr: *const SpawnerShared) -> ! {
    // SAFETY: `shared_ptr` is `'static` and lives for the process lifetime.
    let shared = unsafe { &*shared_ptr };
    loop {
        loop {
            let s = shared.state.load(Ordering::Acquire);
            if s == SPAWNER_REQ {
                break;
            }
            sys::futex_wait_private(&shared.state, s);
        }

        // SAFETY: Caller populated `req` before Release-storing `SPAWNER_REQ`.
        let req = unsafe { *shared.req.get() };
        let ppid = sys::getpid() as usize;
        let flags = sys::CLONE_FILES | (SIGCHLD as usize);
        // SAFETY: `req.stub.start` points to our RX stub entry inside `stub_reserved`.
        let raw = unsafe {
            clone_to_systrap_stub(
                flags,
                req.stub.start,
                ppid,
                req.shm_fd as isize as usize,
                req.shm_size,
                req.stub.start,
                req.stub.len,
            )
        };
        let res = sys::decode_ret(raw).map(|p| p as i32);

        // SAFETY: Caller is blocked waiting for `SPAWNER_RESP`.
        unsafe { *shared.resp.get() = res };
        shared.state.store(SPAWNER_RESP, Ordering::Release);
        sys::futex_wake_private(&shared.state, 1);
    }
}

fn global_spawner() -> Result<&'static SpawnerHandle, PlatformError> {
    static SPAWNER: OnceLock<Result<SpawnerHandle, i32>> = OnceLock::new();
    match SPAWNER.get_or_init(init_global_spawner) {
        Ok(h) => Ok(h),
        Err(e) => Err(errno_to_platform(*e)),
    }
}

fn init_global_spawner() -> Result<SpawnerHandle, i32> {
    // SAFETY: `addr == 0` creates a fresh anonymous mapping for guard + stack.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_MAP_SIZE,
            PROT_NONE as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }?;
    // SAFETY: `[stack_base + SPAWNER_GUARD_SIZE, stack_base + SPAWNER_MAP_SIZE)`
    // lies inside the fresh mapping we just allocated.
    if let Err(e) = unsafe {
        sys::mprotect(
            stack_base + SPAWNER_GUARD_SIZE,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
        )
    } {
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_MAP_SIZE) };
        return Err(e);
    }
    let stack_top = (stack_base + SPAWNER_MAP_SIZE) & !15usize;

    let shared: &'static SpawnerShared = Box::leak(Box::new(SpawnerShared {
        state: AtomicU32::new(SPAWNER_IDLE),
        req: UnsafeCell::new(SpawnReq {
            stub: StubCodePage { start: 0, len: 0 },
            shm_fd: -1,
            shm_size: 0,
        }),
        resp: UnsafeCell::new(Err(Errno::EIO.raw())),
    }));

    let flags = sys::CLONE_VM
        | sys::CLONE_FS
        | sys::CLONE_FILES
        | sys::CLONE_SIGHAND
        | sys::CLONE_THREAD
        | sys::CLONE_SETTLS;

    // Mask all signals across `clone` so the raw spawner thread starts with all
    // signals blocked from instruction 0 (never runs host handlers with `TPIDR_EL0 == 0`).
    let all_masked = !0u64;
    let mut old_mask = 0u64;
    sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask))?;

    // SAFETY: `stack_top` is 16-byte aligned top of `SPAWNER_STACK_SIZE`, and
    // `shared` is `'static`.
    let raw = unsafe {
        clone_raw_spawner_thread(flags, stack_top, spawner_thread_entry, shared as *const _)
    };
    let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);

    if let Err(e) = sys::decode_ret(raw) {
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_MAP_SIZE) };
        return Err(e);
    }

    Ok(SpawnerHandle {
        shared,
        call_lock: Mutex::new(()),
    })
}

impl SpawnerHandle {
    fn spawn_stub(&self, stub: StubCodePage, shm_fd: i32, shm_size: usize) -> Result<i32, i32> {
        let _guard = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `call_lock` serializes callers while spawner is idle.
        unsafe {
            *self.shared.req.get() = SpawnReq {
                stub,
                shm_fd,
                shm_size,
            };
        }
        self.shared.state.store(SPAWNER_REQ, Ordering::Release);
        sys::futex_wake_private(&self.shared.state, 1);

        loop {
            let s = self.shared.state.load(Ordering::Acquire);
            if s == SPAWNER_RESP {
                break;
            }
            sys::futex_wait_private(&self.shared.state, s);
        }

        // SAFETY: Spawner wrote `resp` before Release-storing `SPAWNER_RESP`.
        let res = unsafe { *self.shared.resp.get() };
        self.shared.state.store(SPAWNER_IDLE, Ordering::Release);
        res
    }
}

// ============================================================================
// Architectural timer & ESR decoding helpers
// ============================================================================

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
fn spin_ns_to_ticks(spin_ns: u64) -> u64 {
    if spin_ns == 0 {
        return 0;
    }
    let freq = read_cntfrq();
    if freq == 0 {
        return 0;
    }
    let ticks = ((spin_ns as u128) * (freq as u128)) / 1_000_000_000u128;
    u64::try_from(ticks.max(1)).unwrap_or(u64::MAX)
}

/// Decode arm64 `ESR_EL1` (`ESR_MAGIC` signal context) into precise [`Access`].
#[inline]
fn decode_arm64_esr(esr: u64) -> Access {
    let ec = (esr >> 26) & 0x3f;
    match ec {
        // Instruction Abort from a lower Exception level (EL0).
        0x20 => Access::EXEC,
        // Data Abort from a lower Exception level (EL0); bit 6 = WnR.
        0x24 => {
            if ((esr >> 6) & 1) != 0 {
                Access::WRITE
            } else {
                Access::READ
            }
        }
        _ => Access::UNKNOWN,
    }
}

/// Kill `stub_pid` and reap it synchronously until it is completely gone.
fn kill_and_reap_stub(stub_pid: i32) {
    let _ = sys::kill(stub_pid, SIGKILL);
    loop {
        match sys::wait4(stub_pid, sys::__WALL) {
            Ok((pid, status)) if pid == stub_pid => {
                if sys::wifexited(status) || sys::wifsignaled(status) {
                    break;
                }
            }
            Ok(_) => break,
            Err(e) if e == Errno::ECHILD.raw() => break,
            Err(_) => break,
        }
    }
}

// ============================================================================
// Cross-thread Vcpu kick coordination (generation/armed-flag race-free)
// ============================================================================

struct KickInner {
    pending: bool,
    sent_sig: bool,
    /// `(stub_tgid, slot_tid, slot_kick_ptr)` while `Platform::run` is active.
    running: Option<(i32, i32, *const AtomicU32)>,
}

// SAFETY: The raw `*const AtomicU32` inside `running` is only present while
// `Platform::run` holds `&SeccompTrapAddressSpace` and cleared under `inner`
// before `run` returns, so the pointed-to `VcpuSlot::kick_requested` is always valid.
unsafe impl Send for KickInner {}

struct VcpuKickState {
    inner: Mutex<KickInner>,
}

impl VcpuKickState {
    fn new() -> Self {
        Self {
            inner: Mutex::new(KickInner {
                pending: false,
                sent_sig: false,
                running: None,
            }),
        }
    }

    fn request_kick(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = true;
        if let Some((tgid, tid, kick_ptr)) = guard.running {
            // Arm `slot.kick_requested` BEFORE sending `SIGUSR1` so the stub
            // signal handler distinguishes this genuine kick from any stale
            // `SIGUSR1` left over from an earlier run.
            // SAFETY: `running` is only `Some` while `Platform::run` holds `&space`.
            unsafe { (*kick_ptr).store(1, Ordering::Release) };
            if !guard.sent_sig && sys::tgkill(tgid, tid, SIGUSR1).is_ok() {
                guard.sent_sig = true;
            }
        }
    }

    fn take_pending(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        core::mem::replace(&mut guard.pending, false)
    }
}

// ============================================================================
// Shared-memory ownership & lock-free vCPU slot pool
// ============================================================================

struct MappedShm {
    base: *mut ShmRegion,
    _fd: OwnedFd,
}

// SAFETY: `MappedShm` exclusively owns the warden's `MAP_SHARED` mapping until
// `SeccompTrapAddressSpace::drop` kills and reaps the stub process first.
unsafe impl Send for MappedShm {}
unsafe impl Sync for MappedShm {}

impl MappedShm {
    fn new(spin_ticks: u64, stub: StubCodePage) -> Result<(Self, i32), PlatformError> {
        let raw_fd = sys::memfd_create(b"rvisor-systrap-shm\0", sys::MFD_CLOEXEC)
            .map_err(errno_to_platform)?;
        let owned_fd = OwnedFd::new(raw_fd);
        sys::ftruncate(raw_fd, SHM_TOTAL_SIZE as i64).map_err(errno_to_platform)?;

        // SAFETY: `addr == 0` maps a fresh warden-side shared view of `shm_fd`.
        let base_addr = unsafe {
            sys::mmap(
                0,
                SHM_TOTAL_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                raw_fd,
                0,
            )
        }
        .map_err(errno_to_platform)?;

        let base = base_addr as *mut ShmRegion;
        let (bpf_insns, bpf_len) = build_arm64_seccomp_filter();

        // SAFETY: `base` points to `SHM_TOTAL_SIZE` zero-initialized RW bytes;
        // stub has not been spawned yet so we have exclusive mutable access.
        unsafe {
            let hdr = &mut (*base).header;
            hdr.magic = SHM_MAGIC;
            hdr.spin_ticks = spin_ticks;
            hdr.stub_code_start = stub.start as u64;
            hdr.stub_code_len = stub.len as u64;
            hdr.bpf_len = bpf_len;
            hdr.needs_maps_cleanup.store(0, Ordering::Relaxed);
            hdr.stub_init_errno.store(0, Ordering::Relaxed);
            hdr.ctrl_state.store(CTRL_BOOTING, Ordering::Relaxed);
            hdr.ctrl_warden_sleeping.store(0, Ordering::Relaxed);
            hdr.ctrl_stub_sleeping.store(0, Ordering::Relaxed);
            hdr.bpf_insns = bpf_insns;
        }

        Ok((
            Self {
                base,
                _fd: owned_fd,
            },
            raw_fd,
        ))
    }

    #[inline]
    fn header(&self) -> &ShmHeader {
        // SAFETY: Mapping remains live for the lifetime of `MappedShm`.
        unsafe { &(*self.base).header }
    }

    #[inline]
    fn header_ptr(&self) -> *mut ShmHeader {
        // SAFETY: Mapping remains live for the lifetime of `MappedShm`.
        unsafe { &raw mut (*self.base).header }
    }

    #[inline]
    fn slot(&self, idx: usize) -> &VcpuSlot {
        debug_assert!(idx < MAX_VCPU_SLOTS);
        // SAFETY: `idx < MAX_VCPU_SLOTS` and mapping remains live for `&self`.
        unsafe { &(*self.base).slots[idx] }
    }

    #[inline]
    fn slot_ptr(&self, idx: usize) -> *mut VcpuSlot {
        debug_assert!(idx < MAX_VCPU_SLOTS);
        // SAFETY: `idx < MAX_VCPU_SLOTS` and mapping remains live for `&self`.
        unsafe { &raw mut (*self.base).slots[idx] }
    }
}

impl Drop for MappedShm {
    fn drop(&mut self) {
        // SAFETY: `SeccompTrapAddressSpace::drop` has already killed and reaped
        // the stub process before `MappedShm` drops (declared after `stub_pid` cleanup).
        let _ = unsafe { sys::munmap(self.base as usize, SHM_TOTAL_SIZE) };
    }
}

/// Lock-free checkout bitmap for idle stub vCPU threads.
struct SlotPool {
    /// Bit `i` is `1` when slot `i` has a live idle stub vCPU thread ready for checkout.
    idle_mask: [AtomicU64; SLOT_BITMAP_WORDS],
    /// Protected by `alloc_lock`: next slot index to allocate lazily.
    next_alloc: Mutex<usize>,
    /// Cached stub thread TIDs for spawned slots.
    tids: [AtomicU32; MAX_VCPU_SLOTS],
}

impl SlotPool {
    fn new() -> Self {
        Self {
            idle_mask: core::array::from_fn(|_| AtomicU64::new(0)),
            next_alloc: Mutex::new(0),
            tids: core::array::from_fn(|_| AtomicU32::new(0)),
        }
    }

    /// Try to acquire an already-spawned idle slot lock-free (~3 ns).
    #[inline]
    fn try_pop_idle(&self) -> Option<usize> {
        for (w, word) in self.idle_mask.iter().enumerate() {
            let mut cur = word.load(Ordering::Acquire);
            while cur != 0 {
                let bit = cur.trailing_zeros() as usize;
                let next = cur & !(1u64 << bit);
                match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return Some(w * 64 + bit),
                    Err(actual) => cur = actual,
                }
            }
        }
        None
    }

    /// Return a slot to the idle pool lock-free.
    #[inline]
    fn push_idle(&self, idx: usize) {
        let w = idx / 64;
        let bit = idx % 64;
        self.idle_mask[w].fetch_or(1u64 << bit, Ordering::Release);
    }
}

struct SlotCheckout<'a> {
    space: &'a SeccompTrapAddressSpace,
    slot_idx: usize,
    tid: i32,
}

impl Drop for SlotCheckout<'_> {
    fn drop(&mut self) {
        self.space.slots.push_idle(self.slot_idx);
    }
}

// ============================================================================
// Public Platform types
// ============================================================================

/// Arm64 Linux `seccomp-trap` (`systrap`) [`Platform`] backend.
pub struct SeccompTrapPlatform {
    registry: Arc<BackingRegistry>,
    stub: StubCodePage,
    config: SeccompTrapConfig,
    spin_ticks: u64,
    vcpus: Arc<RwLock<HashMap<VcpuId, Arc<VcpuKickState>>>>,
}

impl SeccompTrapPlatform {
    /// Create a new arm64 [`SeccompTrapPlatform`] with the global
    /// [`BackingRegistry`] and default [`SeccompTrapConfig`].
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
        let stub = ensure_stub_code_page()?;
        // Ensure the raw `rseq == NULL` spawner thread is ready upfront.
        let _ = global_spawner()?;
        let spin_ticks = spin_ns_to_ticks(config.spin_ns);
        Ok(Self {
            registry,
            stub,
            config,
            spin_ticks,
            vcpus: Arc::new(RwLock::new(HashMap::new())),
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

    /// Return the fixed virtual address of the stub code page (inside `ARM64_LAYOUT.stub_reserved`).
    pub fn stub_page_addr(&self) -> u64 {
        self.stub.start as u64
    }
}

/// Guest address space backed by an isolated `seccomp-trap` stub process.
pub struct SeccompTrapAddressSpace {
    stub_pid: i32,
    reaped: AtomicBool,
    spin_ticks: u64,
    stub_code: StubCodePage,
    ctrl_lock: Mutex<()>,
    slots: SlotPool,
    // Declared last so `Drop` kills and reaps `stub_pid` BEFORE `MappedShm` unmaps!
    shm: MappedShm,
}

impl SeccompTrapAddressSpace {
    /// Return the host PID of the backing stub process (useful for diagnostics
    /// and verifying zero-zombie cleanup in tests).
    pub fn stub_pid(&self) -> i32 {
        self.stub_pid
    }

    fn spawn(stub: StubCodePage, spin_ticks: u64) -> Result<Self, PlatformError> {
        let (shm, shm_fd) = MappedShm::new(spin_ticks, stub)?;
        let spawner = global_spawner()?;
        let stub_pid = spawner
            .spawn_stub(stub, shm_fd, SHM_TOTAL_SIZE)
            .map_err(errno_to_platform)?;

        let space = Self {
            stub_pid,
            reaped: AtomicBool::new(false),
            spin_ticks,
            stub_code: stub,
            ctrl_lock: Mutex::new(()),
            slots: SlotPool::new(),
            shm,
        };

        // Wait for the stub leader to finish unmapping warden memory, installing
        // signal handlers + seccomp-BPF filter, and signaling `CTRL_RESP`.
        space.wait_stub_boot()?;

        // Fallback for kernels with `TASK_SIZE < 0x0001_0000_0000_0000`: unmap
        // any remaining non-stub VMAs discovered via `/proc/<stub_pid>/maps`.
        if space
            .shm
            .header()
            .needs_maps_cleanup
            .load(Ordering::Acquire)
            != 0
        {
            space.cleanup_remaining_proc_maps()?;
        }

        Ok(space)
    }

    fn wait_stub_boot(&self) -> Result<(), PlatformError> {
        let hdr = self.shm.header();
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 10_000_000, // 10 ms poll interval to detect early stub death
        };
        loop {
            let state = hdr.ctrl_state.load(Ordering::Acquire);
            if state == CTRL_RESP {
                return Ok(());
            }
            let _ = sys::futex_wait_timeout(&hdr.ctrl_state, state, &timeout);
            if hdr.ctrl_state.load(Ordering::Acquire) == CTRL_RESP {
                return Ok(());
            }
            if let Ok((pid, status)) = sys::wait4(self.stub_pid, sys::__WALL | sys::WNOHANG)
                && pid == self.stub_pid
                && (sys::wifexited(status) || sys::wifsignaled(status))
            {
                self.reaped.store(true, Ordering::Release);
                let init_err = hdr.stub_init_errno.load(Ordering::Acquire) as i32;
                let err = if init_err != 0 {
                    init_err
                } else {
                    Errno::EIO.raw()
                };
                return Err(errno_to_platform(err));
            }
        }
    }

    fn cleanup_remaining_proc_maps(&self) -> Result<(), PlatformError> {
        let stub_lo = self.stub_code.start as u64;
        let stub_hi = (self.stub_code.start + self.stub_code.len) as u64;
        let stack_lo = STUB_LEADER_STACK_BASE;
        let stack_hi = STUB_LEADER_STACK_BASE + STUB_LEADER_STACK_MAP_LEN;
        let shm_lo = STUB_SHM_ADDR;
        let shm_hi = STUB_SHM_ADDR + SHM_TOTAL_SIZE as u64;

        let maps = fs::read_to_string(format!("/proc/{}/maps", self.stub_pid))
            .map_err(|_| PlatformError::Backend(Errno::EIO.raw()))?;
        for line in maps.lines() {
            let Some(range) = line.split_whitespace().next() else {
                continue;
            };
            let Some((lo_s, hi_s)) = range.split_once('-') else {
                continue;
            };
            let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo_s, 16), u64::from_str_radix(hi_s, 16))
            else {
                continue;
            };
            if hi <= lo {
                continue;
            }
            let is_stub = (lo == stub_lo && hi == stub_hi)
                || (lo >= stack_lo && hi <= stack_hi)
                || (lo == shm_lo && hi == shm_hi);
            if !is_stub {
                let _ = self.ctrl_call(CMD_UNMAP, [lo, hi - lo, 0, 0, 0, 0])?;
            }
        }
        Ok(())
    }

    /// Issue a synchronous command to the stub leader thread over shared memory.
    fn ctrl_call(&self, cmd: u32, args: [u64; 6]) -> Result<usize, PlatformError> {
        let _guard = self.ctrl_lock.lock().unwrap_or_else(|e| e.into_inner());
        let hdr_ptr = self.shm.header_ptr();
        let hdr = self.shm.header();

        // SAFETY: `ctrl_lock` serializes callers and stub leader is waiting at `CTRL_RESP`.
        unsafe {
            (*hdr_ptr).ctrl_cmd = cmd;
            (*hdr_ptr).ctrl_arg0 = args[0];
            (*hdr_ptr).ctrl_arg1 = args[1];
            (*hdr_ptr).ctrl_arg2 = args[2];
            (*hdr_ptr).ctrl_arg3 = args[3];
            (*hdr_ptr).ctrl_arg4 = args[4];
            (*hdr_ptr).ctrl_arg5 = args[5];
        }

        hdr.ctrl_state.store(CTRL_REQ, Ordering::Release);
        fence(Ordering::SeqCst);
        if hdr.ctrl_stub_sleeping.load(Ordering::Relaxed) != 0 {
            sys::futex_wake(&hdr.ctrl_state, 1);
        }

        self.wait_ctrl_resp()?;

        // SAFETY: Stub leader wrote `ctrl_ret` before Release-storing `CTRL_RESP`.
        let raw_ret = unsafe { (*hdr_ptr).ctrl_ret as isize };
        sys::decode_ret(raw_ret).map_err(errno_to_platform)
    }

    fn wait_ctrl_resp(&self) -> Result<(), PlatformError> {
        let hdr = self.shm.header();
        if hdr.ctrl_state.load(Ordering::Acquire) == CTRL_RESP {
            return Ok(());
        }
        if self.spin_ticks > 0 {
            let t0 = read_cntvct();
            loop {
                core::hint::spin_loop();
                if hdr.ctrl_state.load(Ordering::Acquire) == CTRL_RESP {
                    return Ok(());
                }
                if read_cntvct().wrapping_sub(t0) >= self.spin_ticks {
                    break;
                }
            }
        }

        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000, // 100 ms dead-stub safety check
        };
        loop {
            hdr.ctrl_warden_sleeping.store(1, Ordering::Relaxed);
            fence(Ordering::SeqCst);
            let s = hdr.ctrl_state.load(Ordering::Acquire);
            if s == CTRL_RESP {
                hdr.ctrl_warden_sleeping.store(0, Ordering::Relaxed);
                return Ok(());
            }
            let _ = sys::futex_wait_timeout(&hdr.ctrl_state, s, &timeout);
            hdr.ctrl_warden_sleeping.store(0, Ordering::Relaxed);
            if hdr.ctrl_state.load(Ordering::Acquire) == CTRL_RESP {
                return Ok(());
            }
            if self.check_stub_dead() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
        }
    }

    fn check_stub_dead(&self) -> bool {
        if self.reaped.load(Ordering::Acquire) {
            return true;
        }
        if let Ok((pid, status)) = sys::wait4(self.stub_pid, sys::__WALL | sys::WNOHANG)
            && pid == self.stub_pid
            && (sys::wifexited(status) || sys::wifsignaled(status))
        {
            self.reaped.store(true, Ordering::Release);
            return true;
        }
        false
    }

    fn checkout_slot(&self) -> Result<SlotCheckout<'_>, PlatformError> {
        if let Some(slot_idx) = self.slots.try_pop_idle() {
            let tid = self.slots.tids[slot_idx].load(Ordering::Acquire) as i32;
            return Ok(SlotCheckout {
                space: self,
                slot_idx,
                tid,
            });
        }

        // Cold path: lazily spawn a new stub vCPU thread.
        let slot_idx = {
            let mut next = self
                .slots
                .next_alloc
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *next >= MAX_VCPU_SLOTS {
                return Err(PlatformError::OutOfMemory);
            }
            let idx = *next;
            *next += 1;
            idx
        };

        let tid = self.ctrl_call(CMD_SPAWN_VCPU, [slot_idx as u64, 0, 0, 0, 0, 0])? as i32;
        self.wait_slot_idle(slot_idx)?;
        self.slots.tids[slot_idx].store(tid as u32, Ordering::Release);

        Ok(SlotCheckout {
            space: self,
            slot_idx,
            tid,
        })
    }

    fn wait_slot_idle(&self, slot_idx: usize) -> Result<(), PlatformError> {
        let slot = self.shm.slot(slot_idx);
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 10_000_000, // 10 ms
        };
        loop {
            let s = slot.state.load(Ordering::Acquire);
            if s == SLOT_IDLE {
                return Ok(());
            }
            let _ = sys::futex_wait_timeout(&slot.state, s, &timeout);
            if slot.state.load(Ordering::Acquire) == SLOT_IDLE {
                return Ok(());
            }
            if self.check_stub_dead() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
        }
    }

    fn wait_slot_exited(&self, slot: &VcpuSlot) -> Result<(), PlatformError> {
        if slot.state.load(Ordering::Acquire) == SLOT_EXITED {
            return Ok(());
        }
        if self.spin_ticks > 0 {
            let t0 = read_cntvct();
            loop {
                core::hint::spin_loop();
                if slot.state.load(Ordering::Acquire) == SLOT_EXITED {
                    return Ok(());
                }
                if read_cntvct().wrapping_sub(t0) >= self.spin_ticks {
                    break;
                }
            }
        }

        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 250_000_000, // 250 ms periodic check for dead stub only
        };
        loop {
            slot.warden_sleeping.store(1, Ordering::Relaxed);
            fence(Ordering::SeqCst);
            let s = slot.state.load(Ordering::Acquire);
            if s == SLOT_EXITED {
                slot.warden_sleeping.store(0, Ordering::Relaxed);
                return Ok(());
            }
            let _ = sys::futex_wait_timeout(&slot.state, s, &timeout);
            slot.warden_sleeping.store(0, Ordering::Relaxed);
            if slot.state.load(Ordering::Acquire) == SLOT_EXITED {
                return Ok(());
            }
            if self.check_stub_dead() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
        }
    }
}

impl Drop for SeccompTrapAddressSpace {
    fn drop(&mut self) {
        if !self.reaped.swap(true, Ordering::AcqRel) {
            kill_and_reap_stub(self.stub_pid);
        }
    }
}

/// Virtual CPU handle for [`SeccompTrapPlatform`].
///
/// Freely [`Send`] across arbitrary OS threads and independent of any single
/// [`SeccompTrapAddressSpace`] drop order.
pub struct SeccompTrapVcpu {
    id: VcpuId,
    kick: Arc<VcpuKickState>,
    registry: Arc<RwLock<HashMap<VcpuId, Arc<VcpuKickState>>>>,
}

impl SeccompTrapVcpu {
    /// Return this vCPU's [`VcpuId`].
    pub fn id(&self) -> VcpuId {
        self.id
    }
}

impl Drop for SeccompTrapVcpu {
    fn drop(&mut self) {
        let mut map = self.registry.write().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.id)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.kick))
        {
            map.remove(&self.id);
        }
    }
}

impl Platform for SeccompTrapPlatform {
    type AddressSpace = SeccompTrapAddressSpace;
    type Vcpu = SeccompTrapVcpu;

    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<Self::AddressSpace, PlatformError> {
        SeccompTrapAddressSpace::spawn(self.stub, self.spin_ticks)
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<Self::Vcpu, PlatformError> {
        let mut map = self.vcpus.write().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        let kick = Arc::new(VcpuKickState::new());
        map.insert(cfg.id, Arc::clone(&kick));
        Ok(SeccompTrapVcpu {
            id: cfg.id,
            kick,
            registry: Arc::clone(&self.vcpus),
        })
    }

    fn map(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let resolved = resolve_map_source(&self.registry, &ARM64_LAYOUT, at, src)?;
        let linux_prot = prot_to_linux(prot);
        let mapped = space.ctrl_call(
            CMD_MAP,
            [
                at.start,
                at.len,
                linux_prot as u64,
                resolved.flags as u64,
                resolved.fd as i64 as u64,
                resolved.file_offset,
            ],
        )?;
        // Keep `resolved._fd_guard` alive until `CMD_MAP` has completed.
        drop(resolved);
        if mapped as u64 == at.start {
            Ok(())
        } else {
            Err(PlatformError::InvalidAddress)
        }
    }

    fn protect(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space
            .ctrl_call(
                CMD_PROTECT,
                [at.start, at.len, prot_to_linux(prot) as u64, 0, 0, 0],
            )
            .map(|_| ())
    }

    fn unmap(&self, space: &Self::AddressSpace, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space
            .ctrl_call(CMD_UNMAP, [at.start, at.len, 0, 0, 0, 0])
            .map(|_| ())
    }

    fn run(
        &self,
        vcpu: &mut Self::Vcpu,
        space: &Self::AddressSpace,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        // Fast check for a pre-run latched kick before even checking out a slot.
        if vcpu.kick.take_pending() {
            return Ok(Exit::Kicked);
        }

        let checkout = space.checkout_slot()?;
        let slot_ptr = space.shm.slot_ptr(checkout.slot_idx);
        let slot = space.shm.slot(checkout.slot_idx);

        // Copy guest register state into shared memory while warden owns the slot.
        // SAFETY: `checkout` holds exclusive ownership of `slot_idx`, and the stub
        // thread is parked waiting for `SLOT_RESUME`.
        unsafe {
            (*slot_ptr).general = regs.general;
            (*slot_ptr).fp = regs.fp;
        }

        // Arm kick tracking atomically right before releasing the slot to the stub.
        {
            let mut guard = vcpu.kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.pending {
                guard.pending = false;
                return Ok(Exit::Kicked);
            }
            slot.kick_requested.store(0, Ordering::Release);
            guard.running = Some((
                space.stub_pid,
                checkout.tid,
                &slot.kick_requested as *const _,
            ));
            guard.sent_sig = false;
        }

        // Hand slot to stub vCPU thread and wake it ONLY if it went to sleep.
        slot.state.store(SLOT_RESUME, Ordering::Release);
        fence(Ordering::SeqCst);
        if slot.stub_sleeping.load(Ordering::Relaxed) != 0 {
            sys::futex_wake(&slot.state, 1);
        }

        let wait_res = space.wait_slot_exited(slot);
        if let Err(err) = wait_res {
            let mut guard = vcpu.kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            slot.kick_requested.store(0, Ordering::Release);
            return Err(err);
        }

        // Stub has Release-stored `SLOT_EXITED`; read trap metadata and updated regs.
        // SAFETY: Stub thread is now parked waiting for the next `SLOT_RESUME`.
        let (exit_kind, signo, si_code, si_errno, si_addr, fault_esr, new_general, new_fp) = unsafe {
            (
                (*slot_ptr).exit_kind,
                (*slot_ptr).signo,
                (*slot_ptr).si_code,
                (*slot_ptr).si_errno,
                (*slot_ptr).si_addr,
                (*slot_ptr).fault_esr,
                (*slot_ptr).general,
                (*slot_ptr).fp,
            )
        };

        // Disarm kick tracking atomically. If a concurrent `kick()` arrived after
        // the guest had already trapped on a syscall/fault/signal, keep `pending = true`
        // so the next `Platform::run` returns `Exit::Kicked`, while clearing
        // `slot.kick_requested = 0` so any queued `SIGUSR1` is silently ignored on
        // future runs.
        {
            let mut guard = vcpu.kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            slot.kick_requested.store(0, Ordering::Release);
            if exit_kind == EXIT_KICKED {
                guard.pending = false;
            }
        }

        regs.general = new_general;
        regs.fp = new_fp;
        regs.fp._reserved = [0, 0];

        match exit_kind {
            EXIT_SYSCALL => {
                if signo == SIGSYS && si_code == SYS_SECCOMP {
                    // Always take `si_call_addr` (captured before Linux arm64
                    // `do_signal()` rewinds `pc -= 4` on `-ERESTARTSYS`/`-ERESTARTNOINTR`).
                    regs.general.pt.pc = si_addr;

                    // Recover exact guest `x0` when Linux `do_signal()` overwrote
                    // `-ERESTARTNOHAND (-514)` or `-ERESTART_RESTARTBLOCK (-516)`
                    // with `-EINTR (-4)` prior to building the `SIGSYS` frame.
                    if (regs.general.pt.x[8] as i32) != -1
                        && regs.general.pt.x[0] == (-Errno::EINTR.raw() as i64) as u64
                    {
                        match si_errno as u32 {
                            TRAP_DATA_ERESTARTNOHAND_SEXT => {
                                regs.general.pt.x[0] = (-Errno::ERESTARTNOHAND.raw() as i64) as u64;
                            }
                            TRAP_DATA_ERESTARTNOHAND_ZEXT => {
                                regs.general.pt.x[0] =
                                    ((-Errno::ERESTARTNOHAND.raw()) as u32) as u64;
                            }
                            TRAP_DATA_RESTARTBLOCK_SEXT => {
                                regs.general.pt.x[0] =
                                    (-Errno::ERESTART_RESTARTBLOCK.raw() as i64) as u64;
                            }
                            TRAP_DATA_RESTARTBLOCK_ZEXT => {
                                regs.general.pt.x[0] =
                                    ((-Errno::ERESTART_RESTARTBLOCK.raw()) as u32) as u64;
                            }
                            _ => {}
                        }
                    }

                    regs.save_orig_x0();
                    Ok(Exit::Syscall)
                } else {
                    Ok(Exit::Signal(SignalInfo {
                        signo,
                        code: si_code,
                        addr: si_addr,
                    }))
                }
            }
            EXIT_FAULT => {
                debug_assert!(signo == SIGSEGV || signo == SIGBUS);
                Ok(Exit::Fault {
                    addr: si_addr,
                    access: decode_arm64_esr(fault_esr),
                })
            }
            EXIT_KICKED => Ok(Exit::Kicked),
            EXIT_SIGNAL => Ok(Exit::Signal(SignalInfo {
                signo,
                code: si_code,
                addr: si_addr,
            })),
            _ => Err(PlatformError::Backend(Errno::EIO.raw())),
        }
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let state = {
            let map = self.vcpus.read().unwrap_or_else(|e| e.into_inner());
            map.get(&vcpu)
                .cloned()
                .ok_or(PlatformError::InvalidArgument)?
        };
        state.request_kick();
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tiny classic-BPF evaluator mirroring Linux `seccomp_data` to verify
    /// every jump offset and rule in `build_arm64_seccomp_filter()`.
    fn eval_seccomp_bpf(prog: &[SockFilter], nr: u32, arch: u32, ip: u64, arg0: u64) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_le_bytes());
        data[4..8].copy_from_slice(&arch.to_le_bytes());
        data[8..16].copy_from_slice(&ip.to_le_bytes());
        data[16..24].copy_from_slice(&arg0.to_le_bytes());

        let mut pc = 0usize;
        let mut a = 0u32;
        let mut steps = 0usize;
        loop {
            assert!(steps < 256, "BPF program looped");
            steps += 1;
            let insn = prog[pc];
            match insn.code {
                BPF_LD_W_ABS => {
                    let off = insn.k as usize;
                    a = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
                    pc += 1;
                }
                BPF_JMP_JEQ_K => {
                    pc += 1 + if a == insn.k {
                        insn.jt as usize
                    } else {
                        insn.jf as usize
                    };
                }
                BPF_JMP_JGE_K => {
                    pc += 1 + if a >= insn.k {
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
    fn seccomp_bpf_filter_enforces_arch_ip_allowlist_and_restart_tags() {
        let (prog_arr, len) = build_arm64_seccomp_filter();
        let prog = &prog_arr[..len as usize];

        // 1. Bad architecture is always killed.
        assert_eq!(
            eval_seccomp_bpf(prog, 172, 0xC000_003E, 0x40_0004, 0),
            SECCOMP_RET_KILL_PROCESS
        );

        // 2. Guest addresses (< stub_reserved.start) trap with exact data tags.
        let guest_ip = ARM64_LAYOUT.sigreturn_trampoline_addr + 4;
        assert_eq!(
            eval_seccomp_bpf(prog, 172, AUDIT_ARCH_AARCH64, guest_ip, 0),
            SECCOMP_RET_TRAP | TRAP_DATA_NORMAL
        );
        assert_eq!(
            eval_seccomp_bpf(prog, 172, AUDIT_ARCH_AARCH64, guest_ip, (-512i64) as u64),
            SECCOMP_RET_TRAP | TRAP_DATA_NORMAL
        );
        assert_eq!(
            eval_seccomp_bpf(prog, 172, AUDIT_ARCH_AARCH64, guest_ip, (-514i64) as u64),
            SECCOMP_RET_TRAP | TRAP_DATA_ERESTARTNOHAND_SEXT
        );
        assert_eq!(
            eval_seccomp_bpf(
                prog,
                172,
                AUDIT_ARCH_AARCH64,
                guest_ip,
                0x0000_0000_FFFF_FDFE
            ),
            SECCOMP_RET_TRAP | TRAP_DATA_ERESTARTNOHAND_ZEXT
        );
        assert_eq!(
            eval_seccomp_bpf(prog, 172, AUDIT_ARCH_AARCH64, guest_ip, (-516i64) as u64),
            SECCOMP_RET_TRAP | TRAP_DATA_RESTARTBLOCK_SEXT
        );
        assert_eq!(
            eval_seccomp_bpf(
                prog,
                172,
                AUDIT_ARCH_AARCH64,
                guest_ip,
                0x0000_0000_FFFF_FDFC
            ),
            SECCOMP_RET_TRAP | TRAP_DATA_RESTARTBLOCK_ZEXT
        );
        assert_eq!(
            eval_seccomp_bpf(prog, 172, AUDIT_ARCH_AARCH64, guest_ip, (-4i64) as u64),
            SECCOMP_RET_TRAP | TRAP_DATA_NORMAL
        );

        // 3. Stub addresses (>= stub_reserved.start) allow ONLY the 16 allowlisted syscalls.
        let stub_ip = ARM64_LAYOUT.stub_reserved.start + 0x100;
        for &nr in &STUB_ALLOWED_SYSCALLS {
            assert_eq!(
                eval_seccomp_bpf(prog, nr, AUDIT_ARCH_AARCH64, stub_ip, 0),
                SECCOMP_RET_ALLOW,
                "stub syscall {nr} must be allowed"
            );
        }
        for disallowed in [56u32, 63, 64, 117, 221, 279, 999] {
            assert_eq!(
                eval_seccomp_bpf(prog, disallowed, AUDIT_ARCH_AARCH64, stub_ip, 0),
                SECCOMP_RET_KILL_PROCESS,
                "disallowed stub syscall {disallowed} must be killed"
            );
        }
    }

    #[test]
    fn decode_arm64_esr_classifies_read_write_exec_and_unknown() {
        // Instruction abort from EL0 (EC = 0x20).
        assert_eq!(decode_arm64_esr(0x20u64 << 26), Access::EXEC);
        // Data abort from EL0, read (EC = 0x24, WnR = 0).
        assert_eq!(decode_arm64_esr(0x9200_0007), Access::READ);
        // Data abort from EL0, write (EC = 0x24, WnR = 1).
        assert_eq!(decode_arm64_esr(0x9200_0047), Access::WRITE);
        // Missing / other EC -> UNKNOWN.
        assert_eq!(decode_arm64_esr(0), Access::UNKNOWN);
        assert_eq!(decode_arm64_esr(0x22u64 << 26), Access::UNKNOWN);
    }
}
