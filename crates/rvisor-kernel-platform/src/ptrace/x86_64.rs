//! Linux x86-64 `ptrace` [`Platform`] backend.
//!
//! # Design
//!
//! Each guest [`SpaceId`] owns one isolated stub process whose entire virtual
//! address space lives strictly inside [`X86_64_LAYOUT.stub_reserved`]
//! (`[0x0000_7f00_0000_0000, 0x0000_8000_0000_0000)`). All lower user mappings
//! (`< 0x0000_7f00_0000_0000`) and all upper mappings outside the stub's 32 KiB
//! region are unmapped on startup before the stub signals readiness.
//!
//! Inside each stub process:
//! - The thread-group leader runs a tiny position-independent machine-code loop
//!   (never traced) serving synchronous `mmap` / `mprotect` / `munmap` /
//!   `spawn_vcpu` RPCs over an `AF_UNIX` `SOCK_SEQPACKET` socketpair using
//!   `SCM_RIGHTS` for backing file-descriptor passing. Because memory operations
//!   run synchronously on this dedicated control thread, they work from any
//!   warden thread without disturbing any vCPU's live registers or FP/SSE state,
//!   and `protect` / `unmap` return only once the kernel has updated the stub's
//!   page tables and flushed TLBs across all CPUs.
//! - Each [`VcpuId`] binds lazily to a cloned thread inside its target stub
//!   process (`CLONE_VM | CLONE_THREAD | CLONE_SIGHAND | CLONE_FS | CLONE_FILES`),
//!   attached by the vCPU's owning OS thread via `PTRACE_SEIZE` (with
//!   `PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL`) and stopped cleanly at an
//!   `int3` in userspace without ever inducing a process-wide `SIGSTOP`
//!   group-stop.
//! - [`Platform::run`] drives the vCPU directly from its owning OS thread
//!   (`vcpu_thread_movable = false`) using `PTRACE_SETREGS` / `PTRACE_SYSEMU` /
//!   `wait4` / `PTRACE_GETREGS`, transferring only general registers (216-byte
//!   [`UserRegs`] including `fs_base` and `gs_base`) and never touching FP/SSE
//!   state on the trap hot path (Issue #20).

use core::arch::{asm, global_asm};
use core::cell::Cell;
use core::ffi::{c_int, c_void};
use core::mem::offset_of;
use core::sync::atomic::{
    AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;

use rvisor_kernel_abi::signal::{
    SEGV_ACCERR, SEGV_MAPERR, SIG_SETMASK, SIGCHLD, SIGKILL, SIGSEGV, SIGSTOP, SIGTRAP, SIGUSR1,
    SigInfo,
};
use rvisor_kernel_arch::x86_64::{
    CANONICAL_USER_MAX, PAGE_SIZE, USER_CS, USER_DS, UserRegs, X86_64_LAYOUT, eflags, regset,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use crate::host::BackingRegistry;
use crate::sys;
use crate::xsave::HostXsave;

use super::{prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range};

// ---- Linux x86-64 syscall numbers ----
const SYS_MMAP: usize = 9;
const SYS_MPROTECT: usize = 10;
const SYS_MUNMAP: usize = 11;
const SYS_GETPID: usize = 39;
const SYS_SENDTO: usize = 44;
const SYS_SENDMSG: usize = 46;
const SYS_RECVMSG: usize = 47;
const SYS_SOCKETPAIR: usize = 53;
const SYS_CLONE: usize = 56;
const SYS_WAIT4: usize = 61;
const SYS_KILL: usize = 62;
const SYS_PTRACE: usize = 101;
const SYS_GETTID: usize = 186;
const SYS_FUTEX: usize = 202;
const SYS_SCHED_SETAFFINITY: usize = 203;
const SYS_SCHED_GETAFFINITY: usize = 204;
const SYS_TGKILL: usize = 234;

const FUTEX_WAIT_PRIVATE: usize = 128;
const FUTEX_WAKE_PRIVATE: usize = 129;

const CLONE_SPAWNER_FLAGS: usize = sys::CLONE_VM
    | sys::CLONE_FS
    | sys::CLONE_FILES
    | sys::CLONE_SIGHAND
    | sys::CLONE_THREAD
    | sys::CLONE_SETTLS;
const SPAWNER_STACK_SIZE: usize = 16 * 1024;

// ---- Linux errno constants ----
const ESRCH: i32 = 3;
const EINTR: i32 = 4;
const EIO: i32 = 5;
const ECHILD: i32 = 10;
const ENOMEM: i32 = 12;
const EEXIST: i32 = 17;
const EINVAL: i32 = 22;

// ---- Linux socket / mmap / wait / ptrace constants ----
const AF_UNIX: usize = 1;
const SOCK_SEQPACKET: usize = 5;
const SOCK_CLOEXEC: usize = 0x8_0000;
const SOL_SOCKET: c_int = 1;
const SCM_RIGHTS: c_int = 1;
const MSG_NOSIGNAL: usize = 0x4000;

const PROT_NONE: usize = 0x0;
const PROT_READ: usize = 0x1;
const PROT_WRITE: usize = 0x2;
const PROT_EXEC: usize = 0x4;

const MAP_PRIVATE: usize = 0x02;
const MAP_ANONYMOUS: usize = 0x20;
const MAP_FIXED_NOREPLACE: usize = 0x10_0000;

const PTRACE_CONT: usize = 7;
const PTRACE_GETREGS: usize = 12;
const PTRACE_SETREGS: usize = 13;
const PTRACE_SYSEMU: usize = 31;
const PTRACE_SYSEMU_SINGLESTEP: usize = 32;
const PTRACE_GETSIGINFO: usize = 0x4202;
const PTRACE_GETREGSET: usize = 0x4204;
const PTRACE_SETREGSET: usize = 0x4205;
const PTRACE_SEIZE: usize = 0x4206;

const PTRACE_O_TRACESYSGOOD: usize = 0x1;
const PTRACE_O_EXITKILL: usize = 0x10_0000;
const PTRACE_SYSCALL_STOP: i32 = SIGTRAP | 0x80;

const WNOHANG: usize = 0x0000_0001;
const WALL: usize = 0x4000_0000;

/// 47-bit x86-64 Linux `TASK_SIZE_MAX` (`(1 << 47) - PAGE_SIZE`).
const TASK_SIZE_MAX: u64 = CANONICAL_USER_MAX - PAGE_SIZE;

// ---- Stub memory layout inside X86_64_LAYOUT.stub_reserved ----
// [0x0000..0x1000) RX  : Stub machine code
// [0x1000..0x2000) --- : Guard page
// [0x2000..0x3000) RW  : IPC scratch buffers
// [0x3000..0x6000) RW  : MM-control thread stack (top = 0x6000)
// [0x6000..0x7000) --- : Guard page
// [0x7000..0x8000) RW  : vCPU bootstrap stack (top = 0x7ff0)
const STUB_REGION_SIZE: usize = 0x8000;
const STUB_PROBE_STEP: u64 = 0x1_0000;
const STUB_CODE_LEN: usize = 0x1000;
const STUB_SCRATCH_OFF: usize = 0x2000;
const STUB_SCRATCH_AND_STACK_LEN: usize = 0x4000;
const STUB_VCPU_STACK_PAGE_OFF: usize = 0x7000;
const STUB_VCPU_STACK_TOP_OFF: u64 = 0x7ff0;

// ---- Stub RPC opcodes ----
const OP_MMAP: u64 = 1;
const OP_MPROTECT: u64 = 2;
const OP_MUNMAP: u64 = 3;
const OP_SPAWN_VCPU: u64 = 4;

/// `NT_X86_XSTATE`: the whole standard-format XSAVE area.
const NT_X86_XSTATE: usize = 0x202;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct StubReq {
    op: u64,
    addr: u64,
    len: u64,
    prot: u64,
    flags: u64,
    offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct StubResp {
    result: i64,
    extra: u64,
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

#[repr(C)]
struct CmsgFd {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
    fd: c_int,
    _pad: c_int,
}

const CMSG_LEN_FD: usize = 20;
const CMSG_SPACE_FD: usize = 24;

const _: () = {
    assert!(core::mem::size_of::<StubReq>() == 48);
    assert!(core::mem::size_of::<StubResp>() == 16);
    assert!(core::mem::size_of::<IoVec>() == 16);
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(offset_of!(MsgHdr, msg_iov) == 16);
    assert!(offset_of!(MsgHdr, msg_iovlen) == 24);
    assert!(offset_of!(MsgHdr, msg_control) == 32);
    assert!(offset_of!(MsgHdr, msg_controllen) == 40);
    assert!(offset_of!(MsgHdr, msg_flags) == 48);
    assert!(core::mem::size_of::<CmsgFd>() == CMSG_SPACE_FD);
    assert!(offset_of!(CmsgFd, cmsg_len) == 0);
    assert!(offset_of!(CmsgFd, cmsg_level) == 8);
    assert!(offset_of!(CmsgFd, cmsg_type) == 12);
    assert!(offset_of!(CmsgFd, fd) == 16);
    assert!(core::mem::size_of::<UserRegs>() == UserRegs::SIZE);
    assert!(core::mem::size_of::<SigInfo>() == SigInfo::SIZE);
};

// Position-independent x86-64 stub machine code copied into a single RX page
// inside `X86_64_LAYOUT.stub_reserved`.
//
// Entry convention for `__rvisor_ptrace_stub_start`:
//   r12 = warden_pid
//   r13 = child_sock_fd
//   r14 = stub_base (inside stub_reserved)
//   r15 = parent_sock_fd (fallback close if close_range unavailable)
//   rsp = stub_base + 0x6000
//
// Scratch page layout at `[r14 + 0x2000 .. r14 + 0x3000)`:
//   +0x2000 (48B): StubReq { op, addr, len, prot, flags, offset }
//   +0x2040 (16B): StubResp { result, extra }
//   +0x2060 (16B): req_iov
//   +0x2070 (16B): resp_iov
//   +0x2080 (56B): req_msg (msghdr)
//   +0x20c0 (56B): resp_msg (msghdr)
//   +0x2100 (24B): cmsg_buf (cmsghdr + i32 fd)
//   +0x2200 ( 1B): vcpu_dummy_byte
//   +0x2210 ( 8B): zero sigset_t
//   +0x2220 (16B): struct rlimit (close_range fallback)
global_asm!(
    r#"
    .pushsection .text.rvisor_ptrace_stub,"ax",@progbits
    .p2align 4
    .globl __rvisor_ptrace_stub_start
    .hidden __rvisor_ptrace_stub_start
__rvisor_ptrace_stub_start:
    // 1. PR_SET_PDEATHSIG(SIGKILL)
    mov eax, 157
    mov edi, 1
    mov esi, 9
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    syscall
    test rax, rax
    jnz .Lstub_die

    // 2. Verify parent did not exit before PR_SET_PDEATHSIG took effect.
    mov eax, 110
    syscall
    cmp rax, r12
    jne .Lstub_die

    // 3. Best-effort setsid() to isolate from parent's job-control signals.
    mov eax, 112
    syscall

    // 4. Best-effort PR_SET_PTRACER(warden_pid) for Yama ptrace_scope=1.
    mov eax, 157
    mov edi, 0x59616d61
    mov rsi, r12
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    syscall

    // 5. Unmask all signals so ptrace sees every guest trap and kick signal.
    mov qword ptr [r14 + 0x2210], 0
    mov eax, 14
    mov edi, 2
    lea rsi, [r14 + 0x2210]
    xor edx, edx
    mov r10d, 8
    syscall
    test rax, rax
    jnz .Lstub_die

    // 6. Move control socket to fd 0 and close all other inherited fds.
    test r13, r13
    jz .Lstub_fd0_ready
    mov eax, 33
    mov rdi, r13
    xor esi, esi
    syscall
    test rax, rax
    js .Lstub_die
.Lstub_fd0_ready:
    mov eax, 436
    mov edi, 1
    mov esi, 0xffffffff
    xor edx, edx
    syscall
    test rax, rax
    jz .Lstub_fds_closed
    // Fallback for kernels < 5.9 or restricted seccomp without close_range:
    // query getrlimit(RLIMIT_NOFILE = 7, &rlim) into [r14 + 0x2220], clamp to
    // 65536 (defaulting to 65536 on error), and close all fds in 1..limit
    // (skipping STUB_SOCK_FD = 0) plus parent_sock/child_sock if >= limit.
    mov eax, 97
    mov edi, 7
    lea rsi, [r14 + 0x2220]
    syscall
    mov ebx, 65536
    test rax, rax
    jnz .Lstub_close_high_socks
    mov rax, qword ptr [r14 + 0x2220]
    cmp rax, 65536
    jae .Lstub_close_high_socks
    mov rbx, rax
.Lstub_close_high_socks:
    test r15, r15
    jz .Lstub_check_old_child
    cmp r15, rbx
    jb .Lstub_check_old_child
    mov eax, 3
    mov rdi, r15
    syscall
.Lstub_check_old_child:
    test r13, r13
    jz .Lstub_close_loop_start
    cmp r13, rbx
    jb .Lstub_close_loop_start
    mov eax, 3
    mov rdi, r13
    syscall
.Lstub_close_loop_start:
    mov ebp, 1
.Lstub_close_loop:
    cmp rbp, rbx
    jae .Lstub_fds_closed
    mov eax, 3
    mov rdi, rbp
    syscall
    inc rbp
    jmp .Lstub_close_loop
.Lstub_fds_closed:

    // 7. Unmap ALL lower memory [0, stub_base) (strictly clears < 0x7f00_0000_0000).
    mov eax, 11
    xor edi, edi
    mov rsi, r14
    syscall
    test rax, rax
    jnz .Lstub_die

    // 8. Unmap all upper memory [stub_base + 0x8000, TASK_SIZE_MAX).
    lea rdi, [r14 + 0x8000]
    mov rsi, 0x00007ffffffff000
    sub rsi, rdi
    jbe .Lstub_unmap_done
    mov eax, 11
    syscall
    test rax, rax
    jnz .Lstub_die
.Lstub_unmap_done:

    // 9. Initialize static iovec / resp_msg templates on the zeroed scratch page.
    lea rax, [r14 + 0x2000]
    mov qword ptr [r14 + 0x2060], rax
    mov qword ptr [r14 + 0x2068], 48
    lea rax, [r14 + 0x2040]
    mov qword ptr [r14 + 0x2070], rax
    mov qword ptr [r14 + 0x2078], 16
    lea rax, [r14 + 0x2070]
    mov qword ptr [r14 + 0x20c0 + 16], rax
    mov qword ptr [r14 + 0x20c0 + 24], 1

    // Send ready notification (result = 0, extra = 0) and enter command loop.
    xor eax, eax
    jmp .Lstub_reply

.Lstub_loop:
    // Re-initialize req_msg and cmsg_buf for recvmsg.
    mov qword ptr [r14 + 0x2080], 0
    mov qword ptr [r14 + 0x2080 + 8], 0
    lea rax, [r14 + 0x2060]
    mov qword ptr [r14 + 0x2080 + 16], rax
    mov qword ptr [r14 + 0x2080 + 24], 1
    lea rax, [r14 + 0x2100]
    mov qword ptr [r14 + 0x2080 + 32], rax
    mov qword ptr [r14 + 0x2080 + 40], 24
    mov qword ptr [r14 + 0x2080 + 48], 0
    mov qword ptr [r14 + 0x2100], 0
    mov qword ptr [r14 + 0x2108], 0
    mov qword ptr [r14 + 0x2110], 0

    // recvmsg(0, &req_msg, MSG_CMSG_CLOEXEC)
    mov eax, 47
    xor edi, edi
    lea rsi, [r14 + 0x2080]
    mov edx, 0x40000000
    syscall
    cmp rax, -4
    je .Lstub_loop
    test rax, rax
    jle .Lstub_exit_ok
    cmp rax, 48
    jl .Lstub_die

    // Extract optional SCM_RIGHTS fd into r12 (-1 if absent).
    mov r12, -1
    cmp qword ptr [r14 + 0x2080 + 40], 20
    jb .Lstub_no_fd
    cmp qword ptr [r14 + 0x2100], 20
    jb .Lstub_no_fd
    cmp dword ptr [r14 + 0x2108], 1
    jne .Lstub_no_fd
    cmp dword ptr [r14 + 0x210c], 1
    jne .Lstub_no_fd
    movsxd r12, dword ptr [r14 + 0x2110]
.Lstub_no_fd:
    // If MSG_CTRUNC (0x8) was set (e.g. stub hit RLIMIT_NOFILE), close any
    // stray fd and return -EMFILE (-24) instead of -EINVAL.
    test dword ptr [r14 + 0x2080 + 48], 8
    jz .Lstub_dispatch
    test r12, r12
    js .Lstub_emfile
    mov eax, 3
    mov rdi, r12
    syscall
.Lstub_emfile:
    mov rax, -24
    jmp .Lstub_reply

.Lstub_dispatch:
    mov rax, qword ptr [r14 + 0x2000]
    cmp rax, 1
    je .Lstub_op_mmap
    cmp rax, 2
    je .Lstub_op_mprotect
    cmp rax, 3
    je .Lstub_op_munmap
    cmp rax, 4
    je .Lstub_op_spawn_vcpu

    // Unknown op: close any stray received fd and return -EINVAL.
    test r12, r12
    js .Lstub_einval
    mov eax, 3
    mov rdi, r12
    syscall
.Lstub_einval:
    mov rax, -22
    jmp .Lstub_reply

.Lstub_op_mmap:
    test r12, r12
    js .Lstub_einval
    mov eax, 9
    mov rdi, qword ptr [r14 + 0x2008]
    mov rsi, qword ptr [r14 + 0x2010]
    mov rdx, qword ptr [r14 + 0x2018]
    mov r10, qword ptr [r14 + 0x2020]
    mov r8, r12
    mov r9, qword ptr [r14 + 0x2028]
    syscall
    mov r13, rax
    mov eax, 3
    mov rdi, r12
    syscall
    mov rax, r13
    jmp .Lstub_reply

.Lstub_op_mprotect:
    mov eax, 10
    mov rdi, qword ptr [r14 + 0x2008]
    mov rsi, qword ptr [r14 + 0x2010]
    mov rdx, qword ptr [r14 + 0x2018]
    syscall
    jmp .Lstub_reply

.Lstub_op_munmap:
    mov eax, 11
    mov rdi, qword ptr [r14 + 0x2008]
    mov rsi, qword ptr [r14 + 0x2010]
    syscall
    jmp .Lstub_reply

.Lstub_op_spawn_vcpu:
    test r12, r12
    js .Lstub_einval
    lea r13, [r14 + 0x2200]
    mov eax, 56
    mov edi, 0x10f00
    lea rsi, [r14 + 0x7ff0]
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    syscall
    test rax, rax
    jz __rvisor_ptrace_stub_vcpu_entry
    jg .Lstub_reply
    // clone failed: close wake_fd so it is not leaked.
    mov r13, rax
    mov eax, 3
    mov rdi, r12
    syscall
    mov rax, r13
    jmp .Lstub_reply

.Lstub_reply:
    mov qword ptr [r14 + 0x2040], rax
    mov qword ptr [r14 + 0x2048], 0
.Lstub_send_retry:
    mov eax, 46
    xor edi, edi
    lea rsi, [r14 + 0x20c0]
    mov edx, 0x4000
    syscall
    cmp rax, -4
    je .Lstub_send_retry
    test rax, rax
    js .Lstub_exit_ok
    jmp .Lstub_loop

    .globl __rvisor_ptrace_stub_vcpu_entry
    .hidden __rvisor_ptrace_stub_vcpu_entry
__rvisor_ptrace_stub_vcpu_entry:
    // Newly cloned vCPU thread: r12 = wake_fd, r13 = dummy_byte_addr.
    // Block cleanly in read(wake_fd, dummy, 1) until tracer attaches via
    // PTRACE_SEIZE and writes 1 byte.
.Lvcpu_read_retry:
    xor eax, eax
    mov rdi, r12
    mov rsi, r13
    mov edx, 1
    syscall
    cmp rax, -4
    je .Lvcpu_read_retry
    mov r15, rax
    mov eax, 3
    mov rdi, r12
    syscall
    cmp r15, 1
    jne __rvisor_ptrace_stub_thread_exit
.Lvcpu_trap:
    int3
    jmp .Lvcpu_trap

    .globl __rvisor_ptrace_stub_thread_exit
    .hidden __rvisor_ptrace_stub_thread_exit
__rvisor_ptrace_stub_thread_exit:
    // Exit ONLY this single vCPU thread (SYS_exit = 60, not exit_group).
    mov eax, 60
    xor edi, edi
    syscall
    ud2

.Lstub_exit_ok:
    mov eax, 231
    xor edi, edi
    syscall
    ud2

.Lstub_die:
    mov eax, 231
    mov edi, 1
    syscall
    ud2

    .globl __rvisor_ptrace_stub_end
    .hidden __rvisor_ptrace_stub_end
__rvisor_ptrace_stub_end:
    .popsection

    // Dedicated process-lifetime stub spawner loop running on a raw-cloned
    // thread (created via SYS_clone(CLONE_VM | CLONE_THREAD | ...), never via
    // pthread_create). Because Linux clears `current->rseq` and
    // `current->robust_list` on CLONE_VM, stubs forked by this thread never
    // inherit glibc's TLS `rseq` registration (which would otherwise SIGSEGV
    // when the stub unmaps lower memory), and PR_SET_PDEATHSIG stays tied to
    // the warden process lifetime rather than a short-lived caller thread.
    //
    // Entered with r15 = &SpawnRequest.
    .pushsection .text,"ax",@progbits
    .p2align 4
    .globl __rvisor_ptrace_spawner_loop
    .hidden __rvisor_ptrace_spawner_loop
__rvisor_ptrace_spawner_loop:
.Lspawner_wait:
    mov eax, dword ptr [r15]
    cmp eax, 1
    je .Lspawner_clone
    mov eax, 202
    mov rdi, r15
    mov esi, 128
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    xor r9d, r9d
    syscall
    jmp .Lspawner_wait

.Lspawner_clone:
    mov rbp, r15
    movsxd r12, dword ptr [rbp + 8]
    movsxd r13, dword ptr [rbp + 12]
    mov r14, qword ptr [rbp + 16]
    movsxd r15, dword ptr [rbp + 24]

    mov eax, 56
    mov edi, 17
    xor esi, esi
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    syscall
    test rax, rax
    jnz .Lspawner_parent

    // Child stub process: switch immediately to relocated stack and code in stub_reserved.
    lea rsp, [r14 + 0x6000]
    jmp r14

.Lspawner_parent:
    mov r15, rbp
    mov qword ptr [r15 + 32], rax
    mov dword ptr [r15], 0
    mov eax, 202
    mov rdi, r15
    mov esi, 129
    mov edx, 1
    xor r10d, r10d
    xor r8d, r8d
    xor r9d, r9d
    syscall
    jmp .Lspawner_wait
    .popsection
"#
);

unsafe extern "C" {
    static __rvisor_ptrace_stub_start: u8;
    static __rvisor_ptrace_stub_thread_exit: u8;
    static __rvisor_ptrace_stub_end: u8;
    fn __rvisor_ptrace_spawner_loop() -> !;
}

// ---- Raw Linux x86-64 syscall helpers ----

#[inline(always)]
unsafe fn raw_syscall0(nr: usize) -> isize {
    let ret: isize;
    // SAFETY: Caller guarantees syscall number and side effects are valid.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
unsafe fn raw_syscall2(nr: usize, a1: usize, a2: usize) -> isize {
    let ret: isize;
    // SAFETY: Caller guarantees syscall number and arguments are valid.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
unsafe fn raw_syscall3(nr: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: isize;
    // SAFETY: Caller guarantees syscall number and arguments are valid.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
unsafe fn raw_syscall4(nr: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let ret: isize;
    // SAFETY: Caller guarantees syscall number and arguments are valid.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
unsafe fn raw_syscall6(
    nr: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> isize {
    let ret: isize;
    // SAFETY: Caller guarantees syscall number and arguments are valid.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

#[inline]
fn check_syscall(ret: isize) -> Result<usize, i32> {
    if (-4095..0).contains(&ret) {
        Err((-ret) as i32)
    } else {
        Ok(ret as usize)
    }
}

#[inline]
fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        ENOMEM => PlatformError::OutOfMemory,
        EINVAL => PlatformError::InvalidArgument,
        other => PlatformError::Backend(other),
    }
}

#[inline]
fn current_pid() -> i32 {
    // SAFETY: `getpid(2)` has no arguments or memory effects.
    unsafe { raw_syscall0(SYS_GETPID) as i32 }
}

thread_local! {
    static CACHED_TID: Cell<i32> = const { Cell::new(0) };
}

/// Fast OS thread ID lookup cached per thread.
///
/// Safe because our `clone` child jumps directly into the relocated stub and
/// never returns to Rust code or touches parent thread-local storage.
#[inline]
fn current_tid() -> i32 {
    CACHED_TID.with(|cell| {
        let tid = cell.get();
        if tid != 0 {
            tid
        } else {
            // SAFETY: `gettid(2)` has no arguments or memory effects.
            let fresh = unsafe { raw_syscall0(SYS_GETTID) as i32 };
            cell.set(fresh);
            fresh
        }
    })
}

const MAX_CPUS: usize = 1024;
type CpuMask = [u64; MAX_CPUS / 64];

fn get_affinity_mask(tid: i32) -> Option<CpuMask> {
    let mut mask: CpuMask = [0u64; MAX_CPUS / 64];
    // SAFETY: `mask` is a valid writable 128-byte Linux `cpu_set_t` buffer.
    check_syscall(unsafe {
        raw_syscall3(
            SYS_SCHED_GETAFFINITY,
            tid as usize,
            core::mem::size_of::<CpuMask>(),
            mask.as_mut_ptr() as usize,
        )
    })
    .ok()
    .map(|_| mask)
}

fn set_affinity_mask(tid: i32, mask: &CpuMask) -> bool {
    // SAFETY: `mask` is a valid 128-byte Linux `cpu_set_t` buffer.
    check_syscall(unsafe {
        raw_syscall3(
            SYS_SCHED_SETAFFINITY,
            tid as usize,
            core::mem::size_of_val(mask),
            mask.as_ptr() as usize,
        )
    })
    .is_ok()
}

fn count_cpus_in_mask(mask: &CpuMask) -> usize {
    mask.iter().map(|w| w.count_ones() as usize).sum()
}

fn pick_nth_cpu_in_mask(mask: &CpuMask, slot: usize) -> Option<u32> {
    let count = count_cpus_in_mask(mask);
    if count == 0 {
        return None;
    }
    let mut rem = slot % count;
    for (word_idx, &word) in mask.iter().enumerate() {
        let ones = word.count_ones() as usize;
        if rem < ones {
            let mut w = word;
            for _ in 0..rem {
                w &= w - 1;
            }
            return Some((word_idx * 64 + w.trailing_zeros() as usize) as u32);
        }
        rem -= ones;
    }
    None
}

/// Best-effort single-CPU affinity hint for a thread so tracer, traced vCPU,
/// and stub MM thread co-schedule on the same core without cross-CPU wakeup
/// IPIs or cross-CCD socketpair RPCs.
///
/// Returns `true` only when `sched_setaffinity(2)` succeeds.
fn pin_tid_to_cpu(tid: i32, cpu: u32) -> bool {
    let idx = cpu as usize;
    if idx >= MAX_CPUS {
        return false;
    }
    let mut mask: CpuMask = [0u64; MAX_CPUS / 64];
    mask[idx / 64] = 1u64 << (idx % 64);
    set_affinity_mask(tid, &mask)
}

struct ThreadPinState {
    orig_mask: CpuMask,
    pinned_cpu: u32,
    refs: usize,
}

static TRACER_PINS: OnceLock<Mutex<HashMap<i32, ThreadPinState>>> = OnceLock::new();
static COSCHED_RR: AtomicUsize = AtomicUsize::new(0);

struct ThreadPinExitGuard {
    tid: Cell<i32>,
}

impl Drop for ThreadPinExitGuard {
    fn drop(&mut self) {
        let tid = self.tid.get();
        if tid != 0
            && let Some(map) = TRACER_PINS.get()
        {
            let mut guard = map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(&tid);
        }
    }
}

thread_local! {
    static THREAD_PIN_EXIT: ThreadPinExitGuard = const { ThreadPinExitGuard { tid: Cell::new(0) } };
}

/// Ref-counted, restore-on-drop CPU pin for a tracer thread (`owner_tid`).
///
/// Acquired lazily on first vCPU attach (never in `new_address_space` or
/// `new_vcpu`) so child threads spawned after space creation inherit the
/// caller's original affinity mask, and restored when the last vCPU owned by
/// `owner_tid` is dropped.
struct TracerCpuPin {
    owner_tid: i32,
    cpu: u32,
    restore_on_drop: bool,
}

impl TracerCpuPin {
    /// Acquire a co-scheduling CPU pin for `owner_tid` (must be called on
    /// `owner_tid` itself).
    fn acquire(owner_tid: i32) -> Option<Self> {
        if THREAD_PIN_EXIT.try_with(|g| g.tid.set(owner_tid)).is_err() {
            return None;
        }
        let map = TRACER_PINS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&owner_tid) {
            entry.refs += 1;
            return Some(Self {
                owner_tid,
                cpu: entry.pinned_cpu,
                restore_on_drop: true,
            });
        }
        let orig_mask = get_affinity_mask(0)?;
        let count = count_cpus_in_mask(&orig_mask);
        if count == 0 {
            return None;
        }
        if count == 1 {
            let cpu = pick_nth_cpu_in_mask(&orig_mask, 0)?;
            return Some(Self {
                owner_tid: 0,
                cpu,
                restore_on_drop: false,
            });
        }
        let slot = COSCHED_RR.fetch_add(1, Ordering::Relaxed);
        let cpu = pick_nth_cpu_in_mask(&orig_mask, slot)?;
        if !pin_tid_to_cpu(0, cpu) {
            return None;
        }
        guard.insert(
            owner_tid,
            ThreadPinState {
                orig_mask,
                pinned_cpu: cpu,
                refs: 1,
            },
        );
        Some(Self {
            owner_tid,
            cpu,
            restore_on_drop: true,
        })
    }
}

impl Drop for TracerCpuPin {
    fn drop(&mut self) {
        if !self.restore_on_drop {
            return;
        }
        let Some(map) = TRACER_PINS.get() else {
            return;
        };
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&self.owner_tid) {
            entry.refs -= 1;
            if entry.refs == 0
                && let Some(state) = guard.remove(&self.owner_tid)
            {
                // SAFETY: `gettid(2)` has no arguments or memory effects.
                let caller_tid = unsafe { raw_syscall0(SYS_GETTID) as i32 };
                let target_tid = if caller_tid == self.owner_tid {
                    0
                } else {
                    self.owner_tid
                };
                // Hold `TRACER_PINS` across `sched_setaffinity` so a concurrently
                // exiting `owner_tid` blocks in `THREAD_PIN_EXIT::drop` before
                // reaching `SYS_exit`, preventing TID reuse.
                let _ = set_affinity_mask(target_tid, &state.orig_mask);
            }
        }
    }
}

/// Raw `ptrace(2)` syscall wrapper.
///
/// # Safety
/// Caller must uphold the `ptrace(2)` ABI contract for `req`, `pid`, `addr`, and `data`.
#[inline(always)]
unsafe fn ptrace_raw(req: usize, pid: i32, addr: usize, data: usize) -> Result<usize, i32> {
    check_syscall(unsafe { raw_syscall4(SYS_PTRACE, req, pid as usize, addr, data) })
}

#[inline(always)]
fn wait4_raw(pid: i32, status: &mut i32, options: usize) -> Result<i32, i32> {
    // SAFETY: `status` is a valid writable `i32` for the duration of `wait4`.
    let rc = unsafe {
        raw_syscall4(
            SYS_WAIT4,
            pid as isize as usize,
            core::ptr::from_mut(status) as usize,
            options,
            0,
        )
    };
    check_syscall(rc).map(|v| v as i32)
}

#[inline(always)]
fn wifstopped(status: i32) -> bool {
    (status & 0xff) == 0x7f
}

#[inline(always)]
fn wstopsig(status: i32) -> i32 {
    (status >> 8) & 0xff
}

#[inline(always)]
fn ptrace_event(status: i32) -> i32 {
    (status >> 16) & 0xffff
}

#[inline(always)]
fn wifexited(status: i32) -> bool {
    (status & 0x7f) == 0
}

#[inline(always)]
fn wifsignaled(status: i32) -> bool {
    let term = (status & 0x7f) as i8;
    term != 0 && term != 0x7f
}

fn create_socketpair() -> Result<(OwnedFd, OwnedFd), i32> {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element `i32` array for `socketpair(2)`.
    check_syscall(unsafe {
        raw_syscall4(
            SYS_SOCKETPAIR,
            AF_UNIX,
            SOCK_SEQPACKET | SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr() as usize,
        )
    })?;
    // SAFETY: `socketpair` succeeded and returned two fresh owned descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

fn send_stub_req(sock: RawFd, req: &StubReq, fd: Option<RawFd>) -> Result<(), i32> {
    let mut iov = IoVec {
        iov_base: core::ptr::from_ref(req) as *mut c_void,
        iov_len: core::mem::size_of::<StubReq>(),
    };
    let mut cmsg = CmsgFd {
        cmsg_len: CMSG_LEN_FD,
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
        fd: fd.unwrap_or(-1),
        _pad: 0,
    };
    let (msg_control, msg_controllen) = if fd.is_some() {
        (
            core::ptr::from_mut(&mut cmsg).cast::<c_void>(),
            CMSG_SPACE_FD,
        )
    } else {
        (core::ptr::null_mut(), 0)
    };
    let msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control,
        msg_controllen,
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock` is a valid socket fd and `msg` points to valid `iov` and `cmsg`.
        let rc = check_syscall(unsafe {
            raw_syscall3(
                SYS_SENDMSG,
                sock as usize,
                core::ptr::from_ref(&msg) as usize,
                MSG_NOSIGNAL,
            )
        });
        match rc {
            Ok(n) if n == core::mem::size_of::<StubReq>() => return Ok(()),
            Ok(_) => return Err(EIO),
            Err(EINTR) => continue,
            Err(e) => return Err(e),
        }
    }
}

fn recv_stub_resp(sock: RawFd) -> Result<StubResp, i32> {
    let mut resp = StubResp::default();
    let mut iov = IoVec {
        iov_base: core::ptr::from_mut(&mut resp).cast::<c_void>(),
        iov_len: core::mem::size_of::<StubResp>(),
    };
    let mut msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control: core::ptr::null_mut(),
        msg_controllen: 0,
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock` is a valid socket fd and `msg` points to a writable `StubResp`.
        let rc = check_syscall(unsafe {
            raw_syscall3(
                SYS_RECVMSG,
                sock as usize,
                core::ptr::from_mut(&mut msg) as usize,
                0,
            )
        });
        match rc {
            Ok(n) if n == core::mem::size_of::<StubResp>() => return Ok(resp),
            Ok(_) => return Err(EIO),
            Err(EINTR) => continue,
            Err(e) => return Err(e),
        }
    }
}

// ---- Process-wide relocated stub template inside X86_64_LAYOUT.stub_reserved ----

#[derive(Copy, Clone, Debug)]
struct StubTemplate {
    base: u64,
    thread_exit_addr: u64,
}

static STUB_TEMPLATE: OnceLock<Result<StubTemplate, i32>> = OnceLock::new();

fn stub_template() -> Result<StubTemplate, PlatformError> {
    let res = *STUB_TEMPLATE.get_or_init(init_stub_template);
    res.map_err(errno_to_platform_error)
}

fn init_stub_template() -> Result<StubTemplate, i32> {
    let start_ptr = &raw const __rvisor_ptrace_stub_start;
    let thread_exit_ptr = &raw const __rvisor_ptrace_stub_thread_exit;
    let end_ptr = &raw const __rvisor_ptrace_stub_end;
    let stub_len = (end_ptr as usize)
        .checked_sub(start_ptr as usize)
        .ok_or(EINVAL)?;
    let thread_exit_off = (thread_exit_ptr as usize)
        .checked_sub(start_ptr as usize)
        .ok_or(EINVAL)?;
    if stub_len == 0 || stub_len > STUB_CODE_LEN || thread_exit_off >= stub_len {
        return Err(EINVAL);
    }

    let min_addr = X86_64_LAYOUT.stub_reserved.start;
    let max_start = X86_64_LAYOUT
        .stub_reserved
        .end
        .min(TASK_SIZE_MAX)
        .saturating_sub(STUB_REGION_SIZE as u64);

    let mut hint = min_addr;
    let mut mapped_base: Option<u64> = None;
    let mut use_noreplace = true;

    while hint <= max_start {
        let flags = if use_noreplace {
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE
        } else {
            MAP_PRIVATE | MAP_ANONYMOUS
        };
        // SAFETY: Anonymous `PROT_NONE` reservation at `hint` without clobbering
        // existing mappings (`MAP_FIXED_NOREPLACE`, or non-fixed hint fallback).
        let rc = check_syscall(unsafe {
            raw_syscall6(
                SYS_MMAP,
                hint as usize,
                STUB_REGION_SIZE,
                PROT_NONE,
                flags,
                usize::MAX,
                0,
            )
        });
        match rc {
            Ok(addr) if addr as u64 == hint => {
                mapped_base = Some(hint);
                break;
            }
            Ok(addr) => {
                // Non-fixed mmap picked a different address; unmap and keep probing.
                // SAFETY: `addr` was returned by our own `mmap` above.
                let _ = unsafe { raw_syscall2(SYS_MUNMAP, addr, STUB_REGION_SIZE) };
            }
            Err(EEXIST) => {}
            Err(EINVAL) if use_noreplace => {
                // Kernel predating MAP_FIXED_NOREPLACE (Linux < 4.17); retry with plain hint.
                use_noreplace = false;
                continue;
            }
            Err(e) => return Err(e),
        }
        hint = hint.saturating_add(STUB_PROBE_STEP);
    }

    let base = mapped_base.ok_or(ENOMEM)?;
    let cleanup = |err: i32| -> Result<StubTemplate, i32> {
        // SAFETY: `base` was just reserved above and is unmapped on failure.
        let _ = unsafe { raw_syscall2(SYS_MUNMAP, base as usize, STUB_REGION_SIZE) };
        Err(err)
    };

    // Map page 0 RW temporarily, copy stub code, then lock to RX (W^X).
    // SAFETY: `[base, base + STUB_CODE_LEN)` belongs to our reservation above.
    if let Err(e) = check_syscall(unsafe {
        raw_syscall3(
            SYS_MPROTECT,
            base as usize,
            STUB_CODE_LEN,
            PROT_READ | PROT_WRITE,
        )
    }) {
        return cleanup(e);
    }
    // SAFETY: `start_ptr` holds `stub_len <= STUB_CODE_LEN` valid bytes and
    // `base` is non-overlapping writable memory just protected RW above.
    unsafe {
        core::ptr::copy_nonoverlapping(start_ptr, base as *mut u8, stub_len);
    }
    // SAFETY: `[base, base + STUB_CODE_LEN)` belongs to our reservation above.
    if let Err(e) = check_syscall(unsafe {
        raw_syscall3(
            SYS_MPROTECT,
            base as usize,
            STUB_CODE_LEN,
            PROT_READ | PROT_EXEC,
        )
    }) {
        return cleanup(e);
    }

    // Protect scratch page + mm-control stack RW (leaving guard pages PROT_NONE).
    // SAFETY: `[base + 0x2000, base + 0x6000)` lies inside our 32 KiB reservation.
    if let Err(e) = check_syscall(unsafe {
        raw_syscall3(
            SYS_MPROTECT,
            (base as usize) + STUB_SCRATCH_OFF,
            STUB_SCRATCH_AND_STACK_LEN,
            PROT_READ | PROT_WRITE,
        )
    }) {
        return cleanup(e);
    }
    // Protect vCPU bootstrap stack page RW.
    // SAFETY: `[base + 0x7000, base + 0x8000)` lies inside our 32 KiB reservation.
    if let Err(e) = check_syscall(unsafe {
        raw_syscall3(
            SYS_MPROTECT,
            (base as usize) + STUB_VCPU_STACK_PAGE_OFF,
            STUB_CODE_LEN,
            PROT_READ | PROT_WRITE,
        )
    }) {
        return cleanup(e);
    }

    Ok(StubTemplate {
        base,
        thread_exit_addr: base + thread_exit_off as u64,
    })
}

/// Shared request block synchronized between callers and the raw-cloned
/// process-lifetime stub spawner thread.
///
/// Every field read or written across the futex handshake is atomic so callers
/// only ever hold `&SpawnRequest` (eliminating `&mut` aliasing UB across
/// concurrent spawner-thread accesses and requiring no `unsafe impl Sync`).
#[repr(C)]
struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    state: AtomicU32,
    _pad0: u32,
    warden_pid: AtomicI32,
    child_sock: AtomicI32,
    stub_base: AtomicU64,
    parent_sock: AtomicI32,
    _pad1: u32,
    result: AtomicIsize,
}

const _: () = {
    assert!(core::mem::size_of::<AtomicU32>() == 4);
    assert!(core::mem::size_of::<AtomicI32>() == 4);
    assert!(core::mem::size_of::<AtomicU64>() == 8);
    assert!(core::mem::size_of::<AtomicIsize>() == 8);
    assert!(offset_of!(SpawnRequest, state) == 0);
    assert!(offset_of!(SpawnRequest, warden_pid) == 8);
    assert!(offset_of!(SpawnRequest, child_sock) == 12);
    assert!(offset_of!(SpawnRequest, stub_base) == 16);
    assert!(offset_of!(SpawnRequest, parent_sock) == 24);
    assert!(offset_of!(SpawnRequest, result) == 32);
    assert!(core::mem::size_of::<SpawnRequest>() == 40);
};

struct StubSpawner {
    lock: Mutex<()>,
    req: SpawnRequest,
}

static STUB_SPAWNER: OnceLock<Result<&'static StubSpawner, i32>> = OnceLock::new();

fn stub_spawner() -> Result<&'static StubSpawner, i32> {
    *STUB_SPAWNER.get_or_init(init_stub_spawner)
}

fn init_stub_spawner() -> Result<&'static StubSpawner, i32> {
    // Allocate a dedicated stack for the raw-cloned spawner thread.
    // SAFETY: Private anonymous stack mapping owned for the lifetime of the process.
    let stack_base = check_syscall(unsafe {
        raw_syscall6(
            SYS_MMAP,
            0,
            SPAWNER_STACK_SIZE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            usize::MAX,
            0,
        )
    })?;
    let stack_top = (stack_base + SPAWNER_STACK_SIZE) & !0xf;

    let server_ptr = Box::into_raw(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: SpawnRequest {
            state: AtomicU32::new(0),
            _pad0: 0,
            warden_pid: AtomicI32::new(0),
            child_sock: AtomicI32::new(-1),
            stub_base: AtomicU64::new(0),
            parent_sock: AtomicI32::new(-1),
            _pad1: 0,
            result: AtomicIsize::new(0),
        },
    }));

    // Block all maskable signals across `SYS_clone` so the permanent raw spawner
    // thread starts with every signal masked (preventing host signal handlers from
    // ever running on its stack with `fs_base == 0`), then restore `old_mask` in
    // the parent immediately afterward. Stub children unmask all signals on entry.
    let all_masked = !0u64;
    let mut old_mask = 0u64;
    if let Err(err) = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)) {
        // SAFETY: Spawner thread was never started; reclaim both allocations.
        unsafe {
            let _ = raw_syscall2(SYS_MUNMAP, stack_base, SPAWNER_STACK_SIZE);
            drop(Box::from_raw(server_ptr));
        }
        return Err(err);
    }

    // SAFETY: `server_ptr` is live and properly aligned.
    let req_ptr = unsafe { core::ptr::addr_of!((*server_ptr).req) } as usize;
    let entry_ptr = __rvisor_ptrace_spawner_loop as *const () as usize;
    let mut tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `tls (r8) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq = NULL`, `robust_list = NULL`, `fs_base = 0` (never aliasing a dying
    //   caller's TLS), and all maskable signals blocked.
    // - In the child thread (`rax == 0`), `rsp` is already `stack_top` and
    //   control jumps straight to `__rvisor_ptrace_spawner_loop` with `r15 = req_ptr`.
    // - In the parent (`rax != 0`), control jumps to `2:` without clobbering state.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "jmp r14",
            "2:",
            inlateout("rax") SYS_CLONE as isize => tid,
            in("rdi") CLONE_SPAWNER_FLAGS,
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

    let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);

    if let Err(err) = check_syscall(tid) {
        // SAFETY: `stack_base` and `server_ptr` were allocated above and no spawner thread started.
        unsafe {
            let _ = raw_syscall2(SYS_MUNMAP, stack_base, SPAWNER_STACK_SIZE);
            drop(Box::from_raw(server_ptr));
        }
        return Err(err);
    }

    // SAFETY: Spawner thread is live for the lifetime of the process; leak `server_ptr` as `'static`.
    Ok(unsafe { &*server_ptr })
}

/// Spawn a fresh isolated stub process via the process-lifetime `rseq`-free
/// raw-cloned spawner thread.
fn spawn_stub_process(
    template: StubTemplate,
    warden_pid: i32,
    child_sock: RawFd,
    parent_sock: RawFd,
) -> Result<i32, i32> {
    let spawner = stub_spawner()?;
    let _guard = spawner
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let req = &spawner.req;
    req.warden_pid.store(warden_pid, Ordering::Relaxed);
    req.child_sock.store(child_sock, Ordering::Relaxed);
    req.stub_base.store(template.base, Ordering::Relaxed);
    req.parent_sock.store(parent_sock, Ordering::Relaxed);
    req.result.store(0, Ordering::Relaxed);

    let state_ptr = core::ptr::from_ref(&req.state) as usize;
    req.state.store(1, Ordering::Release);
    // SAFETY: `state_ptr` points to a valid process-lifetime `AtomicU32`.
    let _ = unsafe { raw_syscall6(SYS_FUTEX, state_ptr, FUTEX_WAKE_PRIVATE, 1, 0, 0, 0) };

    while req.state.load(Ordering::Acquire) == 1 {
        // SAFETY: `state_ptr` points to a valid process-lifetime `AtomicU32`.
        let _ = unsafe { raw_syscall6(SYS_FUTEX, state_ptr, FUTEX_WAIT_PRIVATE, 1, 0, 0, 0) };
    }

    check_syscall(req.result.load(Ordering::Acquire)).map(|p| p as i32)
}

/// Kill `tgid` with `SIGKILL` and synchronously reap `tid` with `wait4(__WALL)`.
///
/// For non-leader threads (`tid != tgid`), uses `WALL | WNOHANG` polling with
/// short backoff after `SIGKILL` rather than an unbounded blocking `wait4`: on
/// Linux, if the OS thread that `PTRACE_SEIZE`d `tid` exits concurrently,
/// `exit_ptrace()` unlinks and auto-reaps `tid` without waking another thread
/// sleeping in `wait4(tid, __WALL)` on `signal->wait_chldexit` while sibling
/// tracees remain unreaped. Polling observes `ECHILD` promptly and never wedges.
fn kill_and_reap_tid(tgid: i32, tid: i32) {
    let non_leader = tid != tgid;
    let options = if non_leader { WALL | WNOHANG } else { WALL };
    let mut spins: u32 = 0;
    loop {
        let mut status: i32 = 0;
        match wait4_raw(tid, &mut status, options) {
            Ok(0) => {
                // `tid` is still tearing down from `SIGKILL` (only possible with `WNOHANG`).
                // Reinforce `SIGKILL` on the first `Ok(0)` as well so a caller racing
                // between `alive.swap(false)` and `Space::destroy()`'s `SIGKILL` never waits.
                if spins == 0 || spins.is_multiple_of(64) {
                    // SAFETY: Reinforcing `SIGKILL` to our own stub `tgid`.
                    let _ = unsafe { raw_syscall2(SYS_KILL, tgid as usize, SIGKILL as usize) };
                }
                if spins < 16 {
                    std::thread::yield_now();
                } else {
                    let us = (50u64 << (spins.saturating_sub(16) / 16).min(5)).min(1_000);
                    std::thread::sleep(std::time::Duration::from_micros(us));
                }
                spins = spins.saturating_add(1);
            }
            Ok(_) => {
                if wifexited(status) || wifsignaled(status) {
                    return;
                }
                // Pending ptrace stop before SIGKILL took effect: reinforce SIGKILL.
                // SAFETY: Sending `SIGKILL` to our own stub `tgid`.
                let _ = unsafe { raw_syscall2(SYS_KILL, tgid as usize, SIGKILL as usize) };
            }
            Err(EINTR) => continue,
            Err(ECHILD) => return,
            Err(_) => return,
        }
    }
}

/// Guard ensuring a newly forked stub is killed and reaped if startup fails.
struct InitStubGuard {
    pid: i32,
    armed: bool,
}

impl InitStubGuard {
    fn new(pid: i32) -> Self {
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InitStubGuard {
    fn drop(&mut self) {
        if self.armed && self.pid > 0 {
            // SAFETY: Killing our own uninitialized stub child.
            let _ = unsafe { raw_syscall2(SYS_KILL, self.pid as usize, SIGKILL as usize) };
            kill_and_reap_tid(self.pid, self.pid);
        }
    }
}

/// A freshly spawned, ready-to-use stub process that has not yet been bound to
/// a [`SpaceId`].
struct PooledStub {
    tgid: i32,
    parent_sock: Option<OwnedFd>,
}

impl PooledStub {
    fn into_parts(mut self) -> (i32, OwnedFd) {
        let tgid = self.tgid;
        self.tgid = 0;
        let parent_sock = self
            .parent_sock
            .take()
            .expect("PooledStub parent_sock already taken");
        (tgid, parent_sock)
    }
}

impl Drop for PooledStub {
    fn drop(&mut self) {
        let tgid = self.tgid;
        if tgid > 0 {
            self.tgid = 0;
            // SAFETY: `tgid` is our own live, not-yet-reaped pooled stub child PID.
            let _ = unsafe { raw_syscall2(SYS_KILL, tgid as usize, SIGKILL as usize) };
            // Close the control socket before waiting so EOF is delivered alongside SIGKILL.
            self.parent_sock = None;
            kill_and_reap_tid(tgid, tgid);
        }
    }
}

fn spawn_raw_stub(template: StubTemplate) -> Result<PooledStub, PlatformError> {
    let (parent_sock, child_sock) = create_socketpair().map_err(errno_to_platform_error)?;
    let warden_pid = current_pid();
    let stub_pid = spawn_stub_process(
        template,
        warden_pid,
        child_sock.as_raw_fd(),
        parent_sock.as_raw_fd(),
    )
    .map_err(errno_to_platform_error)?;

    // Close parent's copy of child_sock immediately so EOF detects stub exit.
    drop(child_sock);
    let mut guard = InitStubGuard::new(stub_pid);

    // Wait for the stub's ready notification (confirms PDEATHSIG + munmap done).
    let ready = recv_stub_resp(parent_sock.as_raw_fd()).map_err(errno_to_platform_error)?;
    if ready.result != 0 {
        return Err(errno_to_platform_error((-ready.result) as i32));
    }

    guard.disarm();
    Ok(PooledStub {
        tgid: stub_pid,
        parent_sock: Some(parent_sock),
    })
}

/// Initial and maximum backoff when the pool refill thread hits a spawn error.
const REFILL_BACKOFF_INITIAL: Duration = Duration::from_millis(10);
const REFILL_BACKOFF_MAX: Duration = Duration::from_secs(1);

fn env_stub_pool_size() -> Option<usize> {
    static ENV: OnceLock<Option<usize>> = OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("RVISOR_PTRACE_STUB_POOL")
            .ok()?
            .trim()
            .parse::<usize>()
            .ok()
            .map(|n| n.min(PtracePlatform::MAX_STUB_POOL_SIZE))
    })
}

struct StubPoolState {
    ready: VecDeque<PooledStub>,
    shutdown: bool,
    last_failed: bool,
    take_gen: u64,
}

struct StubPoolShared {
    /// Leaf lock: never held across `spawn_raw_stub`, `PooledStub::drop`, or any
    /// other platform/space lock.
    state: Mutex<StubPoolState>,
    cv: Condvar,
    target: usize,
    template: StubTemplate,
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
    fn new(target: usize, template: StubTemplate) -> Option<Self> {
        let target = target.min(PtracePlatform::MAX_STUB_POOL_SIZE);
        if target == 0 {
            return None;
        }
        let shared = Arc::new(StubPoolShared {
            state: Mutex::new(StubPoolState {
                ready: VecDeque::with_capacity(target),
                shutdown: false,
                last_failed: false,
                take_gen: 0,
            }),
            cv: Condvar::new(),
            target,
            template,
        });
        let bg = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("rvisor-ptrace-pool".into())
            .spawn(move || refill_loop(bg))
            .ok()?;
        Some(Self {
            shared,
            refill_thread: Some(handle),
        })
    }

    /// Take one ready stub without ever waiting for a refill.
    fn take(&self) -> Option<PooledStub> {
        let mut st = self.shared.lock();
        st.take_gen = st.take_gen.wrapping_add(1);
        st.last_failed = false;
        let stub = st.ready.pop_front();
        let should_wake = !st.shutdown && st.ready.len() < self.shared.target;
        drop(st);
        if should_wake {
            self.shared.cv.notify_one();
        }
        stub
    }

    fn pooled_pids(&self) -> Vec<i32> {
        self.shared.lock().ready.iter().map(|s| s.tgid).collect()
    }

    #[cfg(test)]
    fn target(&self) -> usize {
        self.shared.target
    }
}

impl Drop for StubPool {
    fn drop(&mut self) {
        let drained: Vec<PooledStub> = {
            let mut st = self.shared.lock();
            st.shutdown = true;
            st.ready.drain(..).collect()
        };
        self.shared.cv.notify_all();
        drop(drained);
        if let Some(handle) = self.refill_thread.take() {
            let _ = handle.join();
        }
        let leftover: Vec<PooledStub> = self.shared.lock().ready.drain(..).collect();
        drop(leftover);
    }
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
        let spawned = spawn_raw_stub(shared.template);

        let mut st = shared.lock();
        match spawned {
            Ok(stub) => {
                backoff = REFILL_BACKOFF_INITIAL;
                st.last_failed = false;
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

// ---- Address space (one isolated stub process) ----

struct Space {
    id: SpaceId,
    tgid: i32,
    template: StubTemplate,
    alive: AtomicBool,
    /// Set to `true` under `reap_lock.write()` only AFTER every registered
    /// `vcpu_tid` and `tgid` have been reaped.
    reaped: AtomicBool,
    /// CPU to which the stub MM control thread (`tgid`) has been pinned once,
    /// or `u32::MAX` if not yet pinned.
    mm_pinned_cpu: AtomicU32,
    /// Serializes RPCs over the control socketpair.
    ctrl: Mutex<Option<OwnedFd>>,
    /// All live traced vCPU thread IDs inside this stub process.
    vcpu_tids: Mutex<Vec<i32>>,
    /// Held for read around cross-thread `tgkill` in `kick()`, `PTRACE_SEIZE`,
    /// and tracer-side vCPU reaping, and for write during `destroy()` before
    /// reaping `vcpu_tids` and `tgid`, preventing both PID-reuse races and
    /// tracer threads exiting (`exit_ptrace`) while `destroy()` waits on them.
    reap_lock: RwLock<()>,
}

impl Space {
    fn from_pooled(id: SpaceId, template: StubTemplate, stub: PooledStub) -> Arc<Self> {
        let (tgid, parent_sock) = stub.into_parts();
        Arc::new(Self {
            id,
            tgid,
            template,
            alive: AtomicBool::new(true),
            reaped: AtomicBool::new(false),
            mm_pinned_cpu: AtomicU32::new(u32::MAX),
            ctrl: Mutex::new(Some(parent_sock)),
            vcpu_tids: Mutex::new(Vec::new()),
            reap_lock: RwLock::new(()),
        })
    }

    fn spawn(id: SpaceId, template: StubTemplate) -> Result<Arc<Self>, PlatformError> {
        Ok(Self::from_pooled(id, template, spawn_raw_stub(template)?))
    }

    fn rpc(&self, req: &StubReq, fd: Option<RawFd>) -> Result<i64, PlatformError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        let guard = self
            .ctrl
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(ref sock) = *guard else {
            return Err(PlatformError::InvalidArgument);
        };
        send_stub_req(sock.as_raw_fd(), req, fd).map_err(errno_to_platform_error)?;
        let resp = recv_stub_resp(sock.as_raw_fd()).map_err(errno_to_platform_error)?;
        Ok(resp.result)
    }

    /// Spawn a new vCPU execution thread inside this stub process, seize it
    /// from the calling OS thread (`PTRACE_SEIZE`), optionally co-pin the new
    /// vCPU thread and (once) the stub MM thread to `pin_cpu`, wake it cleanly
    /// out of its bootstrap `read()`, and wait until it traps at `int3` in
    /// userspace.
    fn spawn_vcpu_thread(&self, pin_cpu: Option<u32>) -> Result<i32, PlatformError> {
        let (wake_rfd, wake_wfd) = create_socketpair().map_err(errno_to_platform_error)?;

        let req = StubReq {
            op: OP_SPAWN_VCPU,
            ..StubReq::default()
        };
        let res = self.rpc(&req, Some(wake_rfd.as_raw_fd()))?;
        // Parent no longer needs the read end; the stub owns its received copy.
        drop(wake_rfd);

        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        let vcpu_tid = i32::try_from(res).map_err(|_| PlatformError::Backend(EIO))?;

        // Hold `reap_lock.read()` across the `alive` check, `PTRACE_SEIZE`,
        // one-time affinity co-pinning, and `vcpu_tids.push(vcpu_tid)` (matching
        // `destroy()`'s `reap_lock` -> `vcpu_tids` lock order). This prevents
        // both PID-reuse races and `destroy()` draining `vcpu_tids` before
        // seeing a newly seized thread.
        {
            let _reap_read = self
                .reap_lock
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.alive.load(Ordering::Acquire) {
                drop(wake_wfd);
                return Err(PlatformError::InvalidArgument);
            }
            // Attach via PTRACE_SEIZE (no SIGSTOP group-stop!) from the calling OS thread.
            // SAFETY: `vcpu_tid` is a live thread inside our stub process (guarded by
            // `reap_lock` and `self.alive == true`).
            if let Err(err) = unsafe {
                ptrace_raw(
                    PTRACE_SEIZE,
                    vcpu_tid,
                    0,
                    PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL,
                )
            } {
                // Dropping `wake_wfd` without sending causes the stub thread's
                // `read()` to observe EOF and exit cleanly via `SYS_exit(0)`.
                drop(wake_wfd);
                return Err(errno_to_platform_error(err));
            }

            if let Some(cpu) = pin_cpu {
                let _ = pin_tid_to_cpu(vcpu_tid, cpu);
                if self
                    .mm_pinned_cpu
                    .compare_exchange(u32::MAX, cpu, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    let _ = pin_tid_to_cpu(self.tgid, cpu);
                }
            }

            let mut tids = self
                .vcpu_tids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tids.push(vcpu_tid);
        }

        // Send 1 wake byte with `MSG_NOSIGNAL` (never raising `SIGPIPE` even if
        // `SIGPIPE = SIG_DFL`) so the thread finishes `read()`, closes `wake_fd`,
        // and executes `int3` cleanly in userspace.
        let wake_byte = 1u8;
        let write_res = loop {
            // SAFETY: `wake_wfd` is a valid connected AF_UNIX socket and `wake_byte` is 1 byte.
            let rc = check_syscall(unsafe {
                raw_syscall6(
                    SYS_SENDTO,
                    wake_wfd.as_raw_fd() as usize,
                    core::ptr::from_ref(&wake_byte) as usize,
                    1,
                    MSG_NOSIGNAL,
                    0,
                    0,
                )
            });
            match rc {
                Ok(1) => break Ok(()),
                Ok(_) => break Err(EIO),
                Err(EINTR) => continue,
                Err(e) => break Err(e),
            }
        };
        drop(wake_wfd);
        if let Err(err) = write_res {
            // Closing `wake_wfd` wakes the child's `read()` with EOF -> `SYS_exit(0)`,
            // or concurrent `Space::destroy()` sent `SIGKILL`. Reap cleanly (or defer
            // to `destroy()` if `!alive`) so no unreaped ptraced zombie can deadlock `tgid`.
            self.reap_exiting_vcpu_tid(vcpu_tid);
            return Err(errno_to_platform_error(err));
        }

        // Wait for the clean userspace `int3` (`SIGTRAP`, ptrace_event == 0).
        loop {
            let mut status: i32 = 0;
            match wait4_raw(vcpu_tid, &mut status, WALL) {
                Ok(_) => {
                    if wifstopped(status) {
                        let sig = wstopsig(status);
                        let ev = ptrace_event(status);
                        if sig == SIGTRAP && ev == 0 {
                            return Ok(vcpu_tid);
                        }
                        // Suppress any stray startup signal and continue to `int3`.
                        // SAFETY: `vcpu_tid` is stopped and seized by this thread.
                        if let Err(err) = unsafe { ptrace_raw(PTRACE_CONT, vcpu_tid, 0, 0) } {
                            if err == ESRCH {
                                self.reap_exiting_vcpu_tid(vcpu_tid);
                            }
                            return Err(errno_to_platform_error(err));
                        }
                    } else {
                        // Thread terminated and was just reaped by this `wait4`.
                        self.remove_vcpu_tid(vcpu_tid);
                        return Err(PlatformError::Backend(ESRCH));
                    }
                }
                Err(EINTR) => continue,
                Err(err) => {
                    if err == ECHILD {
                        self.remove_vcpu_tid(vcpu_tid);
                    }
                    return Err(errno_to_platform_error(err));
                }
            }
        }
    }

    /// Reap an already-exiting traced vCPU thread while holding `reap_lock.read()`,
    /// removing `tid` from `vcpu_tids` ONLY once confirmed reaped (`wifexited`,
    /// `wifsignaled`, or `ECHILD`).
    ///
    /// If `self.reaped` is already `true`, `Space::destroy()` has already finished
    /// reaping every `vcpu_tid` and `tgid`, so we return immediately without
    /// touching a possibly recycled TID. If `!self.alive` while `!self.reaped`,
    /// `Space::destroy()` has sent `SIGKILL` and is waiting on `reap_lock.write()`:
    /// reap our own tracee here BEFORE releasing `reap_lock.read()` so our OS
    /// thread never exits into `exit_ptrace()` while `Space::destroy()` waits on `tid`.
    fn reap_exiting_vcpu_tid(&self, tid: i32) {
        let _reap_read = self
            .reap_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.reaped.load(Ordering::Acquire) {
            return;
        }
        if !self.alive.load(Ordering::Acquire) {
            kill_and_reap_tid(self.tgid, tid);
            self.remove_vcpu_tid(tid);
            return;
        }
        self.reap_exiting_vcpu_tid_locked(tid);
    }

    /// Reap an already-exiting traced vCPU thread with `self.reap_lock.read()` held.
    fn reap_exiting_vcpu_tid_locked(&self, tid: i32) {
        let mut reaped = false;
        loop {
            let mut status: i32 = 0;
            match wait4_raw(tid, &mut status, WALL) {
                Ok(_) => {
                    if wifexited(status) || wifsignaled(status) {
                        reaped = true;
                        break;
                    }
                    if wifstopped(status) {
                        // Suppress any racing signal (e.g. kick SIGUSR1) and continue to exit.
                        // If `PTRACE_CONT` fails with `ESRCH`, a concurrent `SIGKILL` killed
                        // `tid`: keep looping on `wait4` until confirmed reaped!
                        // SAFETY: `tid` is our seized vCPU thread stopped in ptrace-stop.
                        if let Err(err) = unsafe { ptrace_raw(PTRACE_CONT, tid, 0, 0) }
                            && err != ESRCH
                        {
                            break;
                        }
                    }
                }
                Err(EINTR) => continue,
                Err(ECHILD) => {
                    reaped = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if reaped {
            self.remove_vcpu_tid(tid);
        }
    }

    fn remove_vcpu_tid(&self, tid: i32) {
        let mut tids = self
            .vcpu_tids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = tids.iter().position(|&t| t == tid) {
            tids.swap_remove(pos);
        }
    }

    /// Terminate the stub process (`SIGKILL`), reap every traced vCPU thread,
    /// and reap the thread-group leader so zero zombies remain.
    fn destroy(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        // Kill the entire stub process immediately BEFORE acquiring `self.ctrl.lock()`,
        // so any concurrent thread blocked in `Space::rpc()` -> `recv_stub_resp()`
        // wakes immediately with EOF rather than blocking `destroy()`.
        // SAFETY: `self.tgid` is our own live (not-yet-reaped) stub child PID.
        let _ = unsafe { raw_syscall2(SYS_KILL, self.tgid as usize, SIGKILL as usize) };

        // Close the control socket.
        {
            let mut ctrl = self
                .ctrl
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ctrl = None;
        }

        // Wait for any concurrent `kick()` `tgkill`, `spawn_vcpu_thread()` seize/register,
        // or `exit_and_reap_vcpu_thread()` reap to finish before draining `vcpu_tids`
        // and reaping `self.tgid` (Linux will not recycle `self.tgid` until `wait4` reaps it).
        let _reap_guard = self
            .reap_lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let tids = {
            let mut guard = self
                .vcpu_tids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core::mem::take(&mut *guard)
        };
        for tid in tids {
            kill_and_reap_tid(self.tgid, tid);
        }
        kill_and_reap_tid(self.tgid, self.tgid);
        self.reaped.store(true, Ordering::Release);
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        self.destroy();
    }
}

// ---- vCPU state & lock-free kick latch ----

struct KickState {
    /// Latched kick request not yet consumed by `run()`.
    pending: AtomicBool,
    /// Packed `(stub_tgid << 32) | vcpu_tid` while `run()` is actively waiting
    /// on guest execution, or `0` otherwise.
    running_target: AtomicU64,
    /// Active space for `reap_lock` synchronization during cross-thread `tgkill`.
    active_space: RwLock<Option<Arc<Space>>>,
}

impl KickState {
    fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            running_target: AtomicU64::new(0),
            active_space: RwLock::new(None),
        }
    }

    fn set_active_space(&self, space: Option<Arc<Space>>) {
        let mut guard = self
            .active_space
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = space;
    }

    fn kick(&self) {
        self.pending.store(true, Ordering::SeqCst);
        let target = self.running_target.load(Ordering::SeqCst);
        if target == 0 {
            return;
        }
        let tgid = (target >> 32) as i32;
        let tid = (target & 0xffff_ffff) as i32;
        let space_opt = {
            let guard = self
                .active_space
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        if let Some(space) = space_opt {
            let _reap_read = space
                .reap_lock
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if space.alive.load(Ordering::Acquire) && space.tgid == tgid {
                // SAFETY: `reap_lock` read guard prevents `tgid` from being reaped/recycled.
                let _ = unsafe {
                    raw_syscall3(SYS_TGKILL, tgid as usize, tid as usize, SIGUSR1 as usize)
                };
            }
        }
    }
}

struct AttachedThread {
    space: Arc<Space>,
    tid: i32,
}

struct VcpuInner {
    attached: Option<AttachedThread>,
    /// Lazy, restore-on-drop CPU pin for this vCPU's owning tracer thread.
    tracer_pin: Option<TracerCpuPin>,
    /// Cached FP image (`HostXsave::size` bytes) used before first attach or across
    /// address-space switches.
    cached_fp: Vec<u8>,
    /// True if `cached_fp` must be loaded into the stub thread before the next run.
    fp_pending_load: bool,
}

struct Vcpu {
    owner_tid: i32,
    kick: Arc<KickState>,
    inner: Mutex<VcpuInner>,
}

// ---- ptrace register / FP / siginfo helpers ----

#[inline(always)]
fn ptrace_getregs(tid: i32, regs: &mut UserRegs) -> Result<(), PlatformError> {
    // SAFETY: `regs` is a valid writable `UserRegs` matching Linux `user_regs_struct`.
    unsafe { ptrace_raw(PTRACE_GETREGS, tid, 0, core::ptr::from_mut(regs) as usize) }
        .map(|_| ())
        .map_err(errno_to_platform_error)
}

#[inline(always)]
fn ptrace_setregs(tid: i32, regs: &UserRegs) -> Result<(), PlatformError> {
    // SAFETY: `regs` is a valid readable `UserRegs` matching Linux `user_regs_struct`.
    unsafe { ptrace_raw(PTRACE_SETREGS, tid, 0, core::ptr::from_ref(regs) as usize) }
        .map(|_| ())
        .map_err(errno_to_platform_error)
}

/// `PTRACE_GETREGSET` / `PTRACE_SETREGSET` of the thread's FP regset over all of `buf`:
/// `NT_X86_XSTATE`, or `NT_PRFPREG` on a host without `XSAVE`.
fn ptrace_fp_regset(request: usize, tid: i32, buf: &mut [u8]) -> Result<(), PlatformError> {
    if fp_regset_io(request, tid, buf)? != buf.len() {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(())
}

/// `PTRACE_GETREGSET` / `PTRACE_SETREGSET` over `buf`; the length the kernel used.
fn fp_regset_io(request: usize, tid: i32, buf: &mut [u8]) -> Result<usize, PlatformError> {
    let nt = if HostXsave::get().has_header() {
        NT_X86_XSTATE
    } else {
        regset::NT_PRFPREG
    };
    let mut iov = IoVec {
        iov_base: buf.as_mut_ptr().cast::<c_void>(),
        iov_len: buf.len(),
    };
    // SAFETY: `iov` describes `buf`, valid for reads and writes of `buf.len()` bytes.
    unsafe { ptrace_raw(request, tid, nt, core::ptr::from_mut(&mut iov) as usize) }
        .map_err(errno_to_platform_error)?;
    Ok(iov.iov_len)
}

/// The FP regset's size. `PTRACE_SETREGSET` of `NT_X86_XSTATE` wants exactly the kernel's
/// `fpu_user_cfg.max_size`, which the first `PTRACE_GETREGSET` into a large buffer reports.
fn fp_regset_len(h: &HostXsave, tid: i32) -> Result<usize, PlatformError> {
    static LEN: OnceLock<usize> = OnceLock::new();
    if !h.has_header() {
        return Ok(h.size);
    }
    if let Some(&len) = LEN.get() {
        return Ok(len);
    }
    let len = fp_regset_io(PTRACE_GETREGSET, tid, &mut vec![0u8; 64 * 1024])?;
    if len < h.size {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(*LEN.get_or_init(|| len))
}

/// Read the thread's FP state into `out[..size]` as a `crate::xsave` image.
fn ptrace_get_fp(tid: i32, out: &mut [u8]) -> Result<(), PlatformError> {
    let h = HostXsave::get();
    let mut raw = vec![0u8; fp_regset_len(h, tid)?];
    ptrace_fp_regset(PTRACE_GETREGSET, tid, &mut raw)?;
    h.filter(&raw, h.user_mask, out);
    Ok(())
}

/// Load `image` into the thread. Components a guest may not load keep the thread's values.
fn ptrace_set_fp(tid: i32, image: &[u8]) -> Result<(), PlatformError> {
    let h = HostXsave::get();
    let mut raw = vec![0u8; fp_regset_len(h, tid)?];
    h.filter(image, h.guest_mask, &mut raw);
    if h.user_mask != h.guest_mask {
        let mut host = vec![0u8; raw.len()];
        ptrace_fp_regset(PTRACE_GETREGSET, tid, &mut host)?;
        h.keep_host_components(&host, &mut raw);
    }
    ptrace_fp_regset(PTRACE_SETREGSET, tid, &mut raw)
}

fn ptrace_getsiginfo(tid: i32) -> Result<SigInfo, PlatformError> {
    let mut info = SigInfo::default();
    // SAFETY: `info` is a valid writable 128-byte Linux `siginfo_t`.
    unsafe {
        ptrace_raw(
            PTRACE_GETSIGINFO,
            tid,
            0,
            core::ptr::from_mut(&mut info) as usize,
        )
    }
    .map_err(errno_to_platform_error)?;
    Ok(info)
}

/// Gracefully terminate and reap a single traced vCPU thread via `SYS_exit(0)`
/// without disturbing the owning stub process or any sibling vCPU threads.
fn exit_and_reap_vcpu_thread(attached: AttachedThread) {
    let _reap_read = attached
        .space
        .reap_lock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if attached.space.reaped.load(Ordering::Acquire) {
        // `Space::destroy()` has already killed and reaped all registered
        // `vcpu_tids` and `tgid`; do not call `wait4` on a possibly recycled TID.
        return;
    }
    if !attached.space.alive.load(Ordering::Acquire) {
        // `Space::destroy()` already sent `SIGKILL` to `tgid` and is waiting on
        // `reap_lock.write()`. Reap our own tracee before releasing `reap_lock.read()`
        // so this tracer OS thread cannot exit into `exit_ptrace()` while
        // `Space::destroy()` is waiting on `attached.tid`.
        kill_and_reap_tid(attached.space.tgid, attached.tid);
        attached.space.remove_vcpu_tid(attached.tid);
        return;
    }

    let exit_regs = UserRegs {
        rip: attached.space.template.thread_exit_addr,
        rsp: attached.space.template.base + STUB_VCPU_STACK_TOP_OFF,
        cs: USER_CS,
        ss: USER_DS,
        eflags: eflags::DEFAULT_USER_EFLAGS,
        orig_rax: u64::MAX,
        ..UserRegs::default()
    };

    // If `ptrace_setregs` or `PTRACE_CONT` returns `ESRCH`, a concurrent
    // `SIGKILL` killed `attached.tid`: still loop on `wait4` until confirmed
    // reaped, and ONLY remove `attached.tid` from `vcpu_tids` once reaped.
    let should_reap = match ptrace_setregs(attached.tid, &exit_regs) {
        Ok(()) => {
            // SAFETY: `attached.tid` is stopped and seized by the calling thread.
            match unsafe { ptrace_raw(PTRACE_CONT, attached.tid, 0, 0) } {
                Ok(_) | Err(ESRCH) => true,
                Err(_) => false,
            }
        }
        Err(PlatformError::Backend(ESRCH)) => true,
        Err(_) => false,
    };

    if should_reap {
        attached.space.reap_exiting_vcpu_tid_locked(attached.tid);
    } else if !attached.space.alive.load(Ordering::Acquire) {
        kill_and_reap_tid(attached.space.tgid, attached.tid);
        attached.space.remove_vcpu_tid(attached.tid);
    }
}

/// Sanitize guest `UserRegs` before `PTRACE_SETREGS` so segment selectors,
/// `eflags`, and `orig_rax` are valid for 64-bit user-mode `PTRACE_SYSEMU`.
#[inline(always)]
fn prepare_sysemu_regs(regs: &UserRegs) -> UserRegs {
    let mut out = *regs;
    out.cs = USER_CS;
    out.ss = USER_DS;
    out.ds = 0;
    out.es = 0;
    out.fs = 0;
    out.gs = 0;
    out.eflags =
        (regs.eflags & (eflags::PTRACE_MUTABLE_MASK | eflags::ID)) | eflags::DEFAULT_USER_EFLAGS;
    // Prevent Linux syscall-restart logic from ever firing on resume.
    out.orig_rax = u64::MAX;
    out
}

// ---- Public PtracePlatform ----

/// Linux x86-64 `ptrace` implementation of [`rvisor_kernel_core::Platform`].
///
/// Each [`VcpuId`] is pinned to the OS thread that created it
/// (`caps().vcpu_thread_movable == false`); calling `run`, `get_fp_state`,
/// `set_fp_state`, or `destroy_vcpu` from any other OS thread returns
/// `Err(PlatformError::InvalidArgument)`. [`Platform::kick`], [`Platform::map`],
/// [`Platform::protect`], [`Platform::unmap`], [`Platform::new_address_space`],
/// and [`Platform::destroy_address_space`] are safe to call from any thread.
pub struct PtracePlatform {
    registry: Arc<BackingRegistry>,
    template: StubTemplate,
    next_space_id: AtomicU64,
    next_vcpu_id: AtomicU32,
    spaces: RwLock<HashMap<u64, Arc<Space>>>,
    vcpus: RwLock<HashMap<u32, Arc<Vcpu>>>,
    stub_pool: Option<StubPool>,
}

impl PtracePlatform {
    /// Maximum number of pre-booted stubs kept in the ptrace stub pool.
    pub const MAX_STUB_POOL_SIZE: usize = 8;

    /// Default number of pre-booted stubs kept in the ptrace stub pool.
    pub const DEFAULT_STUB_POOL_SIZE: usize = 1;

    /// Create a new Linux x86-64 [`PtracePlatform`] wired to the global [`BackingRegistry`].
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new Linux x86-64 [`PtracePlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_stub_pool_size(
            registry,
            env_stub_pool_size().unwrap_or(Self::DEFAULT_STUB_POOL_SIZE),
        )
    }

    /// Create a new Linux x86-64 [`PtracePlatform`] using a specific [`BackingRegistry`]
    /// and explicit stub pool target size (`0` disables the pool and spawns no refill thread;
    /// values above [`Self::MAX_STUB_POOL_SIZE`] are capped).
    pub fn with_registry_and_stub_pool_size(
        registry: Arc<BackingRegistry>,
        stub_pool_size: usize,
    ) -> Result<Self, PlatformError> {
        // `ptrace` maps guest pages directly into host stub `mmap`s, so 4 KiB
        // `X86_64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != X86_64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        let template = stub_template()?;
        let _ = stub_spawner().map_err(errno_to_platform_error)?;
        let stub_pool = StubPool::new(stub_pool_size, template);
        Ok(Self {
            registry,
            template,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            stub_pool,
        })
    }

    /// Return the OS PIDs of stubs currently sitting ready in the stub pool.
    #[doc(hidden)]
    pub fn debug_pooled_stub_pids(&self) -> Vec<i32> {
        self.stub_pool
            .as_ref()
            .map(StubPool::pooled_pids)
            .unwrap_or_default()
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the host PID of the isolated stub process backing `space`, if live.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        let spaces = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces
            .get(&space.0)
            .filter(|s| s.alive.load(Ordering::Acquire))
            .map(|s| s.tgid)
    }

    /// Return the number of live stub address spaces currently owned by this platform.
    pub fn live_stub_count(&self) -> usize {
        let spaces = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces.len()
    }

    fn lookup_space(&self, space: SpaceId) -> Result<Arc<Space>, PlatformError> {
        let spaces = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sp = spaces
            .get(&space.0)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        if !sp.alive.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(sp)
    }

    fn lookup_vcpu(&self, vcpu: VcpuId) -> Result<Arc<Vcpu>, PlatformError> {
        let vcpus = self
            .vcpus
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vcpus
            .get(&vcpu.0)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn ensure_vcpu_attached<'a>(
        &self,
        vcpu: &Vcpu,
        inner: &'a mut VcpuInner,
        space: SpaceId,
    ) -> Result<&'a mut AttachedThread, PlatformError> {
        // Fast path: already attached to the exact requested live address space.
        let same_live = inner
            .attached
            .as_ref()
            .is_some_and(|a| a.space.id == space && a.space.alive.load(Ordering::Acquire));

        if !same_live {
            let target_space = self.lookup_space(space)?;
            if inner.tracer_pin.is_none() {
                inner.tracer_pin = TracerCpuPin::acquire(vcpu.owner_tid);
            }
            let pin_cpu = inner.tracer_pin.as_ref().map(|p| p.cpu);
            if let Some(old) = inner.attached.take() {
                // Preserve live FP state when migrating an existing vCPU across spaces.
                if old.space.alive.load(Ordering::Acquire)
                    && !inner.fp_pending_load
                    && ptrace_get_fp(old.tid, &mut inner.cached_fp).is_ok()
                {
                    inner.fp_pending_load = true;
                }
                vcpu.kick.set_active_space(None);
                exit_and_reap_vcpu_thread(old);
            }

            let new_tid = target_space.spawn_vcpu_thread(pin_cpu)?;
            vcpu.kick.set_active_space(Some(Arc::clone(&target_space)));
            inner.attached = Some(AttachedThread {
                space: target_space,
                tid: new_tid,
            });
            // Always load the cached/default image once into a freshly spawned stub thread.
            inner.fp_pending_load = true;
        }

        let attached = inner
            .attached
            .as_mut()
            .ok_or(PlatformError::InvalidArgument)?;

        if inner.fp_pending_load {
            ptrace_set_fp(attached.tid, &inner.cached_fp)?;
            inner.fp_pending_load = false;
        }

        Ok(attached)
    }
}

impl Drop for PtracePlatform {
    fn drop(&mut self) {
        let spaces: Vec<Arc<Space>> = {
            let mut guard = self
                .spaces
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, s)| s).collect()
        };
        for sp in spaces {
            sp.destroy();
        }
        drop(self.stub_pool.take());
        let mut vcpus = self
            .vcpus
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vcpus.clear();
    }
}

impl Platform for PtracePlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: true,
            vcpu_thread_movable: false,
            fp_state: HostXsave::get().layout(),
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let raw_id = self.next_space_id.fetch_add(1, Ordering::Relaxed);
        if raw_id == 0 || raw_id == u64::MAX {
            return Err(PlatformError::OutOfMemory);
        }
        let id = SpaceId(raw_id);
        let space = if let Some(stub) = self.stub_pool.as_ref().and_then(StubPool::take) {
            Space::from_pooled(id, self.template, stub)
        } else {
            Space::spawn(id, self.template)?
        };
        let mut spaces = self
            .spaces
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces.insert(raw_id, space);
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = {
            let mut spaces = self
                .spaces
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            spaces.remove(&space.0)
        };
        let Some(sp) = removed else {
            return Err(PlatformError::InvalidArgument);
        };
        sp.destroy();
        Ok(())
    }

    fn new_vcpu(&self, _cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let raw_id = self.next_vcpu_id.fetch_add(1, Ordering::Relaxed);
        if raw_id == 0 || raw_id == u32::MAX {
            return Err(PlatformError::OutOfMemory);
        }
        let vcpu = Arc::new(Vcpu {
            owner_tid: current_tid(),
            kick: Arc::new(KickState::new()),
            inner: Mutex::new(VcpuInner {
                attached: None,
                tracer_pin: None,
                cached_fp: HostXsave::get().init_image(),
                fp_pending_load: true,
            }),
        });
        let mut vcpus = self
            .vcpus
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vcpus.insert(raw_id, vcpu);
        Ok(VcpuId(raw_id))
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let caller = current_tid();
        let entry = {
            let vcpus = self
                .vcpus
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(v) = vcpus.get(&vcpu.0) else {
                return Err(PlatformError::InvalidArgument);
            };
            if v.owner_tid != caller {
                return Err(PlatformError::InvalidArgument);
            }
            Arc::clone(v)
        };

        {
            let mut vcpus = self
                .vcpus
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if vcpus.remove(&vcpu.0).is_none() {
                return Err(PlatformError::InvalidArgument);
            }
        }

        let mut inner = entry
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entry.kick.running_target.store(0, Ordering::SeqCst);
        entry.kick.set_active_space(None);
        if let Some(attached) = inner.attached.take() {
            exit_and_reap_vcpu_thread(attached);
        }
        inner.tracer_pin = None;
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let sp = self.lookup_space(space)?;
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let resolved = match src {
            MapSource::Device(dev) => {
                resolve_device_range(&self.registry, &X86_64_LAYOUT, at, dev)?
            }
            src => resolve_map_source(&self.registry, &X86_64_LAYOUT, at, src)?,
        };

        let req = StubReq {
            op: OP_MMAP,
            addr: at.start,
            len: at.len,
            prot: prot_to_linux(prot) as u64,
            flags: resolved.flags as u64,
            offset: resolved.file_offset,
        };

        // Keep `resolved` (and its `_fd_guard: Option<Arc<OwnedFd>>`) alive across the RPC.
        let res = sp.rpc(&req, Some(resolved.fd))?;
        drop(resolved);

        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        if res as u64 != at.start {
            return Err(PlatformError::Backend(EIO));
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let sp = self.lookup_space(space)?;
        validate_guest_range(&X86_64_LAYOUT, at)?;

        let req = StubReq {
            op: OP_MPROTECT,
            addr: at.start,
            len: at.len,
            prot: prot_to_linux(prot) as u64,
            flags: 0,
            offset: 0,
        };
        let res = sp.rpc(&req, None)?;
        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let sp = self.lookup_space(space)?;
        validate_guest_range(&X86_64_LAYOUT, at)?;

        let req = StubReq {
            op: OP_MUNMAP,
            addr: at.start,
            len: at.len,
            prot: 0,
            flags: 0,
            offset: 0,
        };
        let res = sp.rpc(&req, None)?;
        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        Ok(())
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let v = self.lookup_vcpu(vcpu)?;
        if v.owner_tid != current_tid() {
            return Err(PlatformError::InvalidArgument);
        }

        let mut inner = v
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Validate space and ensure the vCPU is attached (also catches destroyed space).
        let attached = self.ensure_vcpu_attached(&v, &mut inner, space)?;
        let stub_tgid = attached.space.tgid;
        let vcpu_tid = attached.tid;

        // Check for a pre-latched kick before modifying tracee state or entering the stub.
        if v.kick.pending.load(Ordering::Acquire) && v.kick.pending.swap(false, Ordering::SeqCst) {
            return Ok(Exit::Kicked);
        }

        let load_regs = prepare_sysemu_regs(regs);
        ptrace_setregs(vcpu_tid, &load_regs)?;

        // Dekker handshake: publish running_target (SeqCst) then re-check pending.
        let target = ((stub_tgid as u64) << 32) | (vcpu_tid as u32 as u64);
        v.kick.running_target.store(target, Ordering::SeqCst);
        if v.kick.pending.load(Ordering::SeqCst) && v.kick.pending.swap(false, Ordering::SeqCst) {
            v.kick.running_target.store(0, Ordering::Release);
            return Ok(Exit::Kicked);
        }

        let single_step = (load_regs.eflags & eflags::TF) != 0;
        let resume_op = if single_step {
            PTRACE_SYSEMU_SINGLESTEP
        } else {
            PTRACE_SYSEMU
        };

        loop {
            // SAFETY: `vcpu_tid` is stopped and seized by the calling thread.
            if let Err(err) = unsafe { ptrace_raw(resume_op, vcpu_tid, 0, 0) } {
                v.kick.running_target.store(0, Ordering::Release);
                return Err(errno_to_platform_error(err));
            }

            let status = loop {
                let mut st: i32 = 0;
                match wait4_raw(vcpu_tid, &mut st, WALL) {
                    Ok(_) => break st,
                    Err(EINTR) => continue,
                    Err(err) => {
                        v.kick.running_target.store(0, Ordering::Release);
                        if err == ECHILD {
                            v.kick.set_active_space(None);
                            if let Some(dead) = inner.attached.take() {
                                dead.space.remove_vcpu_tid(dead.tid);
                            }
                        }
                        return Err(errno_to_platform_error(err));
                    }
                }
            };

            if !wifstopped(status) {
                v.kick.running_target.store(0, Ordering::Release);
                v.kick.set_active_space(None);
                if let Some(dead) = inner.attached.take() {
                    dead.space.remove_vcpu_tid(dead.tid);
                }
                return Err(PlatformError::Backend(ESRCH));
            }

            let sig = wstopsig(status);
            let ev = ptrace_event(status);

            // Fast path: PTRACE_SYSEMU syscall-enter stop (SIGTRAP | 0x80).
            if sig == PTRACE_SYSCALL_STOP {
                v.kick.running_target.store(0, Ordering::Release);
                ptrace_getregs(vcpu_tid, regs)?;
                // Linux puts -ENOSYS in rax on syscall-enter-stop and preserves
                // the syscall number in orig_rax. Restore rax = orig_rax.
                regs.rax = regs.orig_rax;
                return Ok(Exit::Syscall);
            }

            // Non-guest ptrace events (including `PTRACE_EVENT_STOP` on any stop
            // signal) and non-guest stops (`SIGSTOP`, `SIGCHLD`): suppress and
            // resume without calling `PTRACE_GETSIGINFO` (which returns `EINVAL`
            // on `PTRACE_EVENT_STOP`).
            if ev != 0 || sig == SIGSTOP || sig == SIGCHLD {
                if v.kick.pending.load(Ordering::Acquire)
                    && v.kick.pending.swap(false, Ordering::SeqCst)
                {
                    v.kick.running_target.store(0, Ordering::Release);
                    ptrace_getregs(vcpu_tid, regs)?;
                    return Ok(Exit::Kicked);
                }
                continue;
            }

            // Cross-thread kick signal (SIGUSR1).
            if sig == SIGUSR1 {
                if v.kick.pending.swap(false, Ordering::SeqCst) {
                    v.kick.running_target.store(0, Ordering::Release);
                    ptrace_getregs(vcpu_tid, regs)?;
                    return Ok(Exit::Kicked);
                }
                // Stale SIGUSR1 from an already-consumed kick: suppress and continue.
                continue;
            }

            // Synchronous traps, faults, and signals: capture registers and `siginfo_t`.
            v.kick.running_target.store(0, Ordering::Release);
            ptrace_getregs(vcpu_tid, regs)?;
            let siginfo = ptrace_getsiginfo(vcpu_tid)?;

            // Only address/protection faults (`SIGSEGV` + `SEGV_MAPERR`/`SEGV_ACCERR`) produce
            // `Exit::Fault`. General protection faults (`SIGSEGV` + `SI_KERNEL`) and every
            // `SIGBUS` are `Exit::Signal`, as on systrap: a `BUS_ADRERR` is an access the
            // backing cannot serve (past the end of a device or a shrunk file), never one
            // a fix-up and retry would cure.
            if sig == SIGSEGV && (siginfo.code == SEGV_MAPERR || siginfo.code == SEGV_ACCERR) {
                return Ok(Exit::Fault {
                    addr: siginfo.addr(),
                    access: Access::UNKNOWN,
                });
            }

            return Ok(Exit::Signal(SignalInfo {
                signo: siginfo.signo,
                code: siginfo.code,
                addr: siginfo.addr(),
            }));
        }
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let size = HostXsave::get().size;
        if out.len() < size {
            return Err(PlatformError::InvalidArgument);
        }
        let v = self.lookup_vcpu(vcpu)?;
        if v.owner_tid != current_tid() {
            return Err(PlatformError::InvalidArgument);
        }
        let inner = v
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(ref attached) = inner.attached
            && attached.space.alive.load(Ordering::Acquire)
            && !inner.fp_pending_load
        {
            ptrace_get_fp(attached.tid, out)?;
        } else {
            out[..size].copy_from_slice(&inner.cached_fp);
        }
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let h = HostXsave::get();
        if data.len() < h.size {
            return Err(PlatformError::InvalidArgument);
        }
        let v = self.lookup_vcpu(vcpu)?;
        if v.owner_tid != current_tid() {
            return Err(PlatformError::InvalidArgument);
        }
        let mut inner = v
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        h.filter(data, h.guest_mask, &mut inner.cached_fp);
        inner.fp_pending_load = true;
        if let Some(ref attached) = inner.attached
            && attached.space.alive.load(Ordering::Acquire)
        {
            ptrace_set_fp(attached.tid, &inner.cached_fp)?;
            inner.fp_pending_load = false;
        }
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let v = self.lookup_vcpu(vcpu)?;
        v.kick.kick();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_in_mask(mask: &CpuMask, cpu: u32) -> bool {
        let idx = cpu as usize;
        idx < MAX_CPUS && (mask[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    #[test]
    fn pick_nth_cpu_in_mask_handles_sparse_and_multiword_masks() {
        let empty: CpuMask = [0u64; MAX_CPUS / 64];
        assert_eq!(count_cpus_in_mask(&empty), 0);
        assert_eq!(pick_nth_cpu_in_mask(&empty, 0), None);
        assert_eq!(pick_nth_cpu_in_mask(&empty, 7), None);

        let mut single: CpuMask = [0u64; MAX_CPUS / 64];
        single[0] = 1u64 << 9;
        assert_eq!(count_cpus_in_mask(&single), 1);
        assert_eq!(pick_nth_cpu_in_mask(&single, 0), Some(9));
        assert_eq!(pick_nth_cpu_in_mask(&single, 1), Some(9));
        assert_eq!(pick_nth_cpu_in_mask(&single, 42), Some(9));

        // Sparse multi-word mask with bits 1, 5, 64, and 130 (words 0, 1, 2).
        let mut sparse: CpuMask = [0u64; MAX_CPUS / 64];
        sparse[0] = (1u64 << 1) | (1u64 << 5);
        sparse[1] = 1u64 << 0; // bit 64
        sparse[2] = 1u64 << 2; // bit 130
        assert_eq!(count_cpus_in_mask(&sparse), 4);
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 0), Some(1));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 1), Some(5));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 2), Some(64));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 3), Some(130));
        // Wrap-around when slot >= count.
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 4), Some(1));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 5), Some(5));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 6), Some(64));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 7), Some(130));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 102), Some(64));
    }

    #[test]
    fn tracer_pin_restores_original_mask_on_destroy_vcpu_and_platform_drop() {
        let handle = std::thread::spawn(|| {
            let orig = get_affinity_mask(0).expect("sched_getaffinity(0) must succeed");
            if count_cpus_in_mask(&orig) < 2 {
                // Single-CPU host or pre-pinned taskset: nothing to narrow/restore.
                return;
            }

            let plat = PtracePlatform::new().expect("PtracePlatform::new");
            let space = plat.new_address_space().expect("new_address_space");
            let v1 = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu v1");

            // Invariant A: new_address_space + new_vcpu must NOT mutate caller affinity.
            assert_eq!(
                get_affinity_mask(0).unwrap(),
                orig,
                "new_address_space/new_vcpu must not narrow caller affinity before first run"
            );

            // Test 1: first run pins to 1 CPU in `orig`; destroy_vcpu restores `orig`.
            let mut regs = Regs {
                rip: 0x1000,
                ..Regs::default()
            };
            let exit = plat.run(v1, space, &mut regs).expect("run v1");
            assert!(
                matches!(exit, Exit::Fault { .. }),
                "expected fault, got {exit:?}"
            );

            let pinned = get_affinity_mask(0).unwrap();
            assert_eq!(count_cpus_in_mask(&pinned), 1);
            let pinned_cpu = pick_nth_cpu_in_mask(&pinned, 0).unwrap();
            assert!(cpu_in_mask(&orig, pinned_cpu));

            plat.destroy_vcpu(v1).expect("destroy_vcpu v1");
            assert_eq!(
                get_affinity_mask(0).unwrap(),
                orig,
                "destroy_vcpu must restore original affinity mask"
            );

            // Test 2: two vCPUs on the same thread share one pin; destroying the first
            // keeps the pin active, and dropping PtracePlatform restores `orig`.
            let va = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu va");
            let vb = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu vb");
            assert_eq!(get_affinity_mask(0).unwrap(), orig);

            let mut regs_a = Regs {
                rip: 0x1000,
                ..Regs::default()
            };
            let exit_a = plat.run(va, space, &mut regs_a).expect("run va");
            assert!(matches!(exit_a, Exit::Fault { .. }));
            let pinned_a = get_affinity_mask(0).unwrap();
            assert_eq!(count_cpus_in_mask(&pinned_a), 1);

            let mut regs_b = Regs {
                rip: 0x1000,
                ..Regs::default()
            };
            let exit_b = plat.run(vb, space, &mut regs_b).expect("run vb");
            assert!(matches!(exit_b, Exit::Fault { .. }));
            let pinned_b = get_affinity_mask(0).unwrap();
            assert_eq!(pinned_b, pinned_a);

            plat.destroy_vcpu(va).expect("destroy_vcpu va");
            assert_eq!(
                get_affinity_mask(0).unwrap(),
                pinned_a,
                "mask must remain pinned while second vCPU on same thread is still live"
            );

            // Drop PtracePlatform without calling destroy_vcpu(vb).
            drop(plat);
            assert_eq!(
                get_affinity_mask(0).unwrap(),
                orig,
                "PtracePlatform::drop must restore original affinity mask"
            );
        });
        handle.join().expect("test thread panicked");
    }

    fn wait_for_pool_size(plat: &PtracePlatform, expected: usize) -> Vec<i32> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let pids = plat.debug_pooled_stub_pids();
            if pids.len() == expected {
                return pids;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for pool size {expected}, got {} ({pids:?})",
                pids.len()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_pid_gone(pid: i32) {
        // SAFETY: `kill(pid, 0)` only checks process existence without delivering a signal.
        let rc = check_syscall(unsafe { raw_syscall2(SYS_KILL, pid as usize, 0) });
        assert_eq!(
            rc,
            Err(ESRCH),
            "expected pooled stub pid {pid} to be reaped (ESRCH), got {rc:?}"
        );
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "expected /proc/{pid} to be absent after reap"
        );
    }

    #[test]
    fn stub_pool_serves_prebooted_space_and_refills() {
        use rvisor_kernel_arch::Arch;
        use rvisor_kernel_arch::x86_64::X86_64;
        use rvisor_kernel_core::{ExtentRun, Host};

        let reg = Arc::new(BackingRegistry::new());
        let host = crate::host::LinuxHost::with_registry(Arc::clone(&reg));
        let plat = PtracePlatform::with_registry_and_stub_pool_size(Arc::clone(&reg), 2)
            .expect("PtracePlatform::with_registry_and_stub_pool_size");

        let pooled_before = wait_for_pool_size(&plat, 2);
        assert_eq!(pooled_before.len(), 2);

        let space = plat.new_address_space().expect("new_address_space");
        let space_pid = plat.stub_pid(space).expect("stub_pid");
        assert!(
            pooled_before.contains(&space_pid),
            "expected space pid {space_pid} to come from pool {pooled_before:?}"
        );

        let pooled_after = wait_for_pool_size(&plat, 2);
        assert_eq!(pooled_after.len(), 2);
        assert!(
            !pooled_after.contains(&space_pid),
            "taken space pid {space_pid} must not remain in pool {pooled_after:?}"
        );

        // Execute a minimal `mov eax, 39; syscall` guest snippet inside the pooled space.
        let code_va = 0x40_0000u64;
        let stack_top = 0x7eff_ff00_0000u64;
        let region = host
            .alloc_backing(PAGE_SIZE as usize)
            .expect("alloc_backing");
        let code: &[u8] = &[0xb8, 0x27, 0x00, 0x00, 0x00, 0x0f, 0x05];
        // SAFETY: `region.base` is a fresh writable 4 KiB backing allocation.
        unsafe {
            core::ptr::copy_nonoverlapping(code.as_ptr(), region.base as *mut u8, code.len());
        }
        plat.map(
            space,
            GuestRange::new(code_va, PAGE_SIZE),
            MapSource::Extents(ExtentRun {
                region: region.id,
                offset: 0,
                len: PAGE_SIZE,
            }),
            Prot::READ.union(Prot::EXEC),
        )
        .expect("map code page");

        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
        let mut regs = X86_64::init_user_regs(code_va, stack_top);
        assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
        assert_eq!(regs.rax, SYS_GETPID as u64);

        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
        host.release_region(region.id).expect("release_region");
        drop(plat);
    }

    #[test]
    fn stub_pool_zero_spawns_nothing_and_caps_at_max() {
        let reg = Arc::new(BackingRegistry::new());
        let plat0 = PtracePlatform::with_registry_and_stub_pool_size(Arc::clone(&reg), 0)
            .expect("PtracePlatform pool=0");
        assert!(plat0.stub_pool.is_none());
        assert!(plat0.debug_pooled_stub_pids().is_empty());
        drop(plat0);

        let plat_cap = PtracePlatform::with_registry_and_stub_pool_size(reg, 99)
            .expect("PtracePlatform pool=99");
        let pool = plat_cap.stub_pool.as_ref().expect("pool enabled");
        assert_eq!(pool.target(), PtracePlatform::MAX_STUB_POOL_SIZE);
        assert!(plat_cap.debug_pooled_stub_pids().len() <= PtracePlatform::MAX_STUB_POOL_SIZE);
        drop(plat_cap);
    }

    #[test]
    fn stub_pool_drop_reaps_all_pooled_stubs_without_leaks() {
        let reg = Arc::new(BackingRegistry::new());

        // Case 1: drop immediately after pool fills without taking any space.
        let plat1 = PtracePlatform::with_registry_and_stub_pool_size(Arc::clone(&reg), 2)
            .expect("PtracePlatform pool=2 (case 1)");
        let pids1 = wait_for_pool_size(&plat1, 2);
        drop(plat1);
        for pid in pids1 {
            assert_pid_gone(pid);
        }

        // Case 2: take one pooled stub, wait for refill, then drop platform with
        // both an active space and pooled stubs alive.
        let plat2 = PtracePlatform::with_registry_and_stub_pool_size(reg, 2)
            .expect("PtracePlatform pool=2 (case 2)");
        let initial_pids = wait_for_pool_size(&plat2, 2);
        let space = plat2.new_address_space().expect("new_address_space");
        let active_pid = plat2.stub_pid(space).expect("stub_pid");
        let refilled_pids = wait_for_pool_size(&plat2, 2);
        let mut all_pids = initial_pids;
        all_pids.push(active_pid);
        all_pids.extend(refilled_pids);
        all_pids.sort_unstable();
        all_pids.dedup();
        drop(plat2);
        for pid in all_pids {
            assert_pid_gone(pid);
        }
    }
}
