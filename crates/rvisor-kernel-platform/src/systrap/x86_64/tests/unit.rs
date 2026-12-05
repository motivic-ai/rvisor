//! Core x86-64 `systrap` unit tests: FP handoff, RPC decoding, kick draining,
//! BPF policy verification, sealed code memfd, sharded map, chunked MM RPCs,
//! and address-space teardown.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_core::{
    Access, Exit, ExtentRun, GuestRange, MapSource, Platform, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};

use super::super::super::SeccompTrapConfig;
use super::super::super::common::{
    BPF_JMP_JEQ_K, BPF_JMP_JGE_K, BPF_LD_W_ABS, BPF_RET_K, CMD_MUNMAP, FUTEX_POLL_NS,
    MAX_MM_RANGE_RPC_LEN, MSG_PEEK_DONTWAIT, SECCOMP_DATA_ARCH, SECCOMP_DATA_ARGS0_HI,
    SECCOMP_DATA_ARGS0_LO, SECCOMP_DATA_ARGS3_HI, SECCOMP_DATA_ARGS3_LO, SECCOMP_DATA_ARGS4_HI,
    SECCOMP_DATA_ARGS4_LO, SECCOMP_DATA_IP_HI, SECCOMP_DATA_IP_LO, SECCOMP_DATA_NR,
    SECCOMP_RET_ALLOW, SECCOMP_RET_KILL_PROCESS, SECCOMP_RET_TRAP, ShardedMap, SockFilter,
    decode_rpc_i64, decode_stub_dead_error,
};
use super::super::abi::{
    AUDIT_ARCH_X86_64, CLONE_THREAD_FLAGS, KICK_SIG, MM_ALLOWED_SYSCALLS, PR_SET_SECCOMP,
    STUB_BASE_STEP_SHIFT, STUB_CODE_SIZE, STUB_REPLY_FD, STUB_RESERVED_START, STUB_SOCK_FD,
    SYS_RECVFROM_NR, VCPU_CLONE_FLAGS, host_xsave, mm_range_pieces, stub_code_memfd,
    stub_section_offsets,
};
use super::super::bpf::build_vcpu_bpf;
use super::super::platform::{FP_HANDOFF_HOOK, SeccompTrapPlatform, sharded_map_values};
use super::super::stub::MAX_DYING_STUBS;
use super::{
    assert_pid_fully_reaped, eval_bpf, eval_stack, guest_vma_lines, is_our_child, patched_mm_bpf,
    patched_standalone_vcpu_bpf, wait_for_pool_ready,
};
use crate::host::BackingRegistry;
use crate::sys;
use crate::sys::{F_SEAL_GROW, F_SEAL_SEAL, F_SEAL_SHRINK, F_SEAL_WRITE};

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
            .thread
            .fp_dirty_from_guest
            .store(true, Ordering::Release);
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

    let mut regs = <rvisor_kernel_arch::x86_64::X86_64 as rvisor_kernel_arch::Arch>::init_user_regs(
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
        0u32, 3, 9, 10, 11, 15, 18, 39, 47, 56, 59, 128, 130, 131, 157, 158, 186, 200, 202, 205,
        231, 257, 292,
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
                        SECCOMP_DATA_ARGS0_LO => arg0,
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
    let fl =
        sys::decode_ret(unsafe { sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GETFL, 0) })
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
                        SECCOMP_DATA_ARGS0_LO => a0 as u32,
                        SECCOMP_DATA_ARGS0_HI => (a0 >> 32) as u32,
                        SECCOMP_DATA_ARGS3_LO => a3 as u32,
                        SECCOMP_DATA_ARGS3_HI => (a3 >> 32) as u32,
                        SECCOMP_DATA_ARGS4_LO => a4 as u32,
                        SECCOMP_DATA_ARGS4_HI => (a4 >> 32) as u32,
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
    let mut snap: Vec<u64> = sharded_map_values(&map).into_iter().map(|v| *v).collect();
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

#[test]
fn a_range_is_cut_into_back_to_back_pieces_of_bounded_length() {
    const MAX: u64 = MAX_MM_RANGE_RPC_LEN;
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
        SOLID_LEN.div_ceil(MAX_MM_RANGE_RPC_LEN)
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
        SPARSE_LEN / MAX_MM_RANGE_RPC_LEN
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
        .alloc_backing(MAX_MM_RANGE_RPC_LEN as usize)
        .expect("alloc backing");
    let space = plat.new_address_space().expect("new_address_space");
    let pid = plat.stub_pid(space).expect("stub_pid");
    plat.map(
        space,
        GuestRange::new(BASE, MAX_MM_RANGE_RPC_LEN),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: MAX_MM_RANGE_RPC_LEN,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map one piece");

    // Nothing is mapped at `HOLE`: the first piece fails and the stub is as it was.
    assert!(
        plat.protect(
            space,
            GuestRange::new(HOLE, 2 * MAX_MM_RANGE_RPC_LEN),
            Prot::READ
        )
        .is_err()
    );
    assert!(guest_vma_lines(pid, BASE + MAX_MM_RANGE_RPC_LEN).is_some());
    plat.protect(
        space,
        GuestRange::new(BASE, MAX_MM_RANGE_RPC_LEN),
        Prot::READ,
    )
    .expect("the stub still answers after a failed first piece");

    // The first piece is mapped and the second is not: the range is applied in part.
    assert!(
        plat.protect(
            space,
            GuestRange::new(BASE, 2 * MAX_MM_RANGE_RPC_LEN),
            Prot::READ.union(Prot::WRITE)
        )
        .is_err()
    );
    assert_eq!(
        guest_vma_lines(pid, BASE + MAX_MM_RANGE_RPC_LEN),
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
        .alloc_backing(MAX_MM_RANGE_RPC_LEN as usize)
        .expect("alloc backing");
    let one_page = |space: SpaceId| plat.protect(space, GuestRange::new(BASE, 4096), Prot::READ);
    let gone: Result<(), PlatformError> = Err(PlatformError::Backend(Errno::ESRCH.raw()));
    // Without the note that the stub is gone, each request waits out one 50 ms poll.
    let budget = Duration::from_nanos(FUTEX_POLL_NS as u64 * LATER as u64 / 2);

    // Ended by the platform: a range applied in part.
    let space = plat.new_address_space().expect("new_address_space");
    plat.map(
        space,
        GuestRange::new(BASE, MAX_MM_RANGE_RPC_LEN),
        MapSource::Extents(ExtentRun {
            region: backing.id,
            offset: 0,
            len: MAX_MM_RANGE_RPC_LEN,
        }),
        Prot::READ.union(Prot::WRITE),
    )
    .expect("map one piece");
    one_page(space).expect("the stub answers");
    assert!(
        plat.protect(
            space,
            GuestRange::new(BASE, 2 * MAX_MM_RANGE_RPC_LEN),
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
