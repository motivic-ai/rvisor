//! Position-independent x86-64 stub machine code and relocated stub template.

use core::arch::global_asm;
use std::sync::OnceLock;

use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_core::PlatformError;

use crate::sys::{
    self, MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE, PROT_EXEC, PROT_NONE, PROT_READ,
    PROT_WRITE, errno_to_platform_error,
};

use super::{
    EEXIST, EINVAL, ENOMEM, STUB_CODE_LEN, STUB_PROBE_STEP, STUB_REGION_SIZE,
    STUB_SCRATCH_AND_STACK_LEN, STUB_SCRATCH_OFF, STUB_VCPU_STACK_PAGE_OFF, TASK_SIZE_MAX,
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
    pub(super) fn __rvisor_ptrace_spawner_loop() -> !;
}

// ---- Process-wide relocated stub template inside X86_64_LAYOUT.stub_reserved ----

#[derive(Copy, Clone, Debug)]
pub(super) struct StubTemplate {
    pub(super) base: u64,
    pub(super) thread_exit_addr: u64,
}

static STUB_TEMPLATE: OnceLock<Result<StubTemplate, i32>> = OnceLock::new();

pub(super) fn stub_template() -> Result<StubTemplate, PlatformError> {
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
            (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE) as usize
        } else {
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize
        };
        // SAFETY: Anonymous `PROT_NONE` reservation at `hint` without clobbering
        // existing mappings (`MAP_FIXED_NOREPLACE`, or non-fixed hint fallback).
        let rc = unsafe {
            sys::mmap(
                hint as usize,
                STUB_REGION_SIZE,
                PROT_NONE as usize,
                flags,
                -1,
                0,
            )
        };
        match rc {
            Ok(addr) if addr as u64 == hint => {
                mapped_base = Some(hint);
                break;
            }
            Ok(addr) => {
                // Non-fixed mmap picked a different address; unmap and keep probing.
                // SAFETY: `addr` was returned by our own `mmap` above.
                let _ = unsafe { sys::munmap(addr, STUB_REGION_SIZE) };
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
        let _ = unsafe { sys::munmap(base as usize, STUB_REGION_SIZE) };
        Err(err)
    };

    // Map page 0 RW temporarily, copy stub code, then lock to RX (W^X).
    // SAFETY: `[base, base + STUB_CODE_LEN)` belongs to our reservation above.
    if let Err(e) = unsafe {
        sys::mprotect(
            base as usize,
            STUB_CODE_LEN,
            (PROT_READ | PROT_WRITE) as usize,
        )
    } {
        return cleanup(e);
    }
    // SAFETY: `start_ptr` holds `stub_len <= STUB_CODE_LEN` valid bytes and
    // `base` is non-overlapping writable memory just protected RW above.
    unsafe {
        core::ptr::copy_nonoverlapping(start_ptr, base as *mut u8, stub_len);
    }
    // SAFETY: `[base, base + STUB_CODE_LEN)` belongs to our reservation above.
    if let Err(e) = unsafe {
        sys::mprotect(
            base as usize,
            STUB_CODE_LEN,
            (PROT_READ | PROT_EXEC) as usize,
        )
    } {
        return cleanup(e);
    }

    // Protect scratch page + mm-control stack RW (leaving guard pages PROT_NONE).
    // SAFETY: `[base + 0x2000, base + 0x6000)` lies inside our 32 KiB reservation.
    if let Err(e) = unsafe {
        sys::mprotect(
            (base as usize) + STUB_SCRATCH_OFF,
            STUB_SCRATCH_AND_STACK_LEN,
            (PROT_READ | PROT_WRITE) as usize,
        )
    } {
        return cleanup(e);
    }
    // Protect vCPU bootstrap stack page RW.
    // SAFETY: `[base + 0x7000, base + 0x8000)` lies inside our 32 KiB reservation.
    if let Err(e) = unsafe {
        sys::mprotect(
            (base as usize) + STUB_VCPU_STACK_PAGE_OFF,
            STUB_CODE_LEN,
            (PROT_READ | PROT_WRITE) as usize,
        )
    } {
        return cleanup(e);
    }

    Ok(StubTemplate {
        base,
        thread_exit_addr: base + thread_exit_off as u64,
    })
}
