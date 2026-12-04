use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_SHARED, PROT_EXEC, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{KernelSigAction, SIGKILL, SIGSET_SIZE, SIGUSR2, SigSet};
use rvisor_kernel_core::{
    Access, Exit, GuestRange, MapSource, Platform, PlatformError, Prot, VcpuConfig, VcpuId,
};

use super::super::super::SeccompTrapConfig;
use super::super::super::common::{
    AbiHasher, BPF_JMP_JEQ_K, BPF_JMP_JGE_K, BPF_LD_W_ABS, BPF_RET_K, F_SEAL_GROW, F_SEAL_SEAL,
    F_SEAL_SHRINK, F_SEAL_WRITE, MAX_MM_RANGE_RPC_LEN, MSG_DONTWAIT, MSG_PEEK_DONTWAIT,
    SECCOMP_DATA_ARCH, SECCOMP_DATA_ARGS0_HI, SECCOMP_DATA_ARGS0_LO, SECCOMP_DATA_ARGS1_HI,
    SECCOMP_DATA_ARGS1_LO, SECCOMP_DATA_ARGS3_HI, SECCOMP_DATA_ARGS3_LO, SECCOMP_DATA_ARGS4_HI,
    SECCOMP_DATA_ARGS4_LO, SECCOMP_DATA_IP_HI, SECCOMP_DATA_IP_LO, SECCOMP_DATA_NR,
    SECCOMP_FILTER_FLAG_NEW_LISTENER, SECCOMP_RET_ALLOW, SECCOMP_RET_KILL_PROCESS,
    SECCOMP_RET_TRAP, SECCOMP_RET_USER_NOTIF, SPIN_MAX_LEVEL, ShardedMap, SockFilter, SpinBackoff,
    decode_rpc_i64, decode_stub_dead_error, eventfd2_cloexec_nonblock, ns_to_timespec, poll_in,
};
use super::super::abi::{
    AUDIT_ARCH_AARCH64, CLONE_VCPU_FLAGS, FD_CACHE_BASE, KICK_SIG, MAX_VCPU_SLOTS,
    MM_ALLOWED_SYSCALLS, STUB_BASE_STEP_SHIFT, STUB_CODE_SIZE, STUB_REPLY_FD, STUB_RESERVED_START,
    STUB_SOCK_FD, TRAP_DATA_NEG_514, TRAP_DATA_NEG_516, TRAP_DATA_ZERO_514, TRAP_DATA_ZERO_516,
    VCPU_ALLOWED_SYSCALLS,
};
use super::super::bpf::{
    build_mm_bpf, build_noclone_bpf, build_vcpu_bpf, decode_arm64_esr, stub_code_memfd,
    stub_section_offsets,
};
use super::super::platform::SeccompTrapPlatform;
use super::super::spawner::NotifWatcher;
use super::{ARM64_GETPID_INSNS, assert_pid_fully_reaped};
use crate::host::BackingRegistry;
use crate::sys;

fn eval_bpf(prog: &[SockFilter], nr: u32, arch: u32, ip: u64, arg0: u64) -> u32 {
    eval_bpf_args(prog, nr, arch, ip, arg0, 0)
}

fn eval_bpf_args(prog: &[SockFilter], nr: u32, arch: u32, ip: u64, arg0: u64, arg1: u64) -> u32 {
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
    let fl =
        sys::decode_ret(unsafe { sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GETFL, 0) })
            .expect("fcntl(F_GETFL)");
    assert_eq!(
        fl & O_ACCMODE,
        sys::O_RDONLY,
        "stub_code_memfd must be O_RDONLY so MAP_SHARED clears VM_MAYWRITE on Linux < 6.13 (#597)"
    );

    // SAFETY: `fd` is the live cached stub-code memfd.
    let fd_flags =
        sys::decode_ret(unsafe { sys::syscall3(sys::SYS_FCNTL, fd as isize as usize, F_GETFD, 0) })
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

    // Release the backing so its cached fd becomes dead: 3 `CMD_MUNMAP` pieces and one
    // `CMD_CLOSE` (the count does not show where in the walk the close ran).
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
fn rpc_mprotect_error_after_the_first_piece_stops_walk_and_ends_the_stub() {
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

    let mm_seq = || {
        stub.mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mm_seq
    };

    // A failure on the first piece leaves the stub alive.
    let before = mm_seq();
    let res = plat.protect(
        space,
        GuestRange::new(BASE + MAX_MM_RANGE_RPC_LEN, TOTAL_LEN),
        Prot::READ,
    );
    assert_eq!(res, Err(PlatformError::OutOfMemory));
    assert_eq!(mm_seq().wrapping_sub(before), 1);
    assert!(!stub.poll_stub_exited());
    plat.protect(space, GuestRange::new(PIECE3_VA, PAGE_SIZE), Prot::READ)
        .expect("the stub still answers after a failed first piece");

    // A failure on the second piece stops the walk and ends the stub.
    let before = mm_seq();
    let res = plat.protect(space, GuestRange::new(BASE, TOTAL_LEN), Prot::READ);
    assert_eq!(res, Err(PlatformError::OutOfMemory));
    assert_eq!(
        mm_seq().wrapping_sub(before),
        2,
        "walk must stop after piece 2 fails and not issue piece 3"
    );
    assert!(stub.poll_stub_exited());
    assert!(
        plat.protect(space, GuestRange::new(PIECE3_VA, PAGE_SIZE), Prot::READ)
            .is_err()
    );

    drop(stub);
    plat.destroy_address_space(space).expect("destroy space");
    drop(plat);
    assert_pid_fully_reaped(pid);
    host.release_region(reg3.id).expect("release reg3");
    host.release_region(reg1.id).expect("release reg1");
}

#[test]
fn poll_in_zero_timeout_returns_true_when_readable_and_false_when_empty() {
    let efd = eventfd2_cloexec_nonblock().expect("eventfd2");
    // Unwritten eventfd is not readable.
    assert!(!poll_in(efd.as_raw_fd(), 0));
    // Write 1 so POLLIN is set, then non-blocking probe must return true.
    let one: u64 = 1;
    sys::write_all(efd.as_raw_fd(), &one.to_ne_bytes()).expect("write eventfd");
    assert!(poll_in(efd.as_raw_fd(), 0));
}

#[test]
fn notif_watcher_fail_and_wake_all_marks_shutdown_and_rejects_new_registrations() {
    let watcher = NotifWatcher::start().expect("start notif watcher");
    let shared = watcher.shared();
    assert!(!shared.shutdown.load(Ordering::Acquire));

    shared.fail_and_wake_all();
    assert!(shared.shutdown.load(Ordering::Acquire));

    // Registering after fatal watcher shutdown must fail closed with EIO rather than
    // silently inserting into a dead epoll loop.
    let efd = Arc::new(eventfd2_cloexec_nonblock().expect("eventfd2"));
    let res = shared.register(efd, std::sync::Weak::new());
    assert_eq!(res, Err(PlatformError::Backend(Errno::EIO.raw())));
}

#[test]
fn spin_backoff_tracks_exponential_skip_cap_hit_reset_and_peer_spins() {
    let b = SpinBackoff::default();
    assert!(b.try_spin(), "fresh SpinBackoff must allow spinning");

    // Exponential backoff on consecutive misses up to SPIN_MAX_LEVEL.
    for level in 1..=SPIN_MAX_LEVEL {
        b.miss();
        let expected_skips = (1u32 << level) - 1;
        for _ in 0..expected_skips {
            assert!(
                !b.try_spin(),
                "level {level} must skip {expected_skips} times"
            );
        }
        assert!(b.try_spin(), "level {level} must spin after skip countdown");
    }

    // Further misses stay capped at SPIN_MAX_LEVEL.
    let max_skips = (1u32 << SPIN_MAX_LEVEL) - 1;
    b.miss();
    for _ in 0..max_skips {
        assert!(
            !b.try_spin(),
            "backoff must stay capped at {max_skips} skips"
        );
    }
    assert!(b.try_spin());

    // `hit` resets the backoff level back to 0.
    b.hit();
    b.miss();
    assert!(!b.try_spin(), "first miss after hit must skip exactly once");
    assert!(b.try_spin());

    // `done` + `peer_spins`: turnaround within window, boundary, wrapping, and skip suppression.
    b.done(1_000);
    assert!(b.peer_spins(1_000, 100));
    assert!(b.peer_spins(1_099, 100));
    assert!(!b.peer_spins(1_100, 100));
    assert!(!b.peer_spins(2_000, 100));

    // Wrapping u64 counter subtraction.
    b.done(u64::MAX - 10);
    assert!(b.peer_spins(5, 17)); // 5.wrapping_sub(u64::MAX - 10) == 16 < 17
    assert!(!b.peer_spins(5, 16));

    // `skip != 0` suppresses `peer_spins` even when turnaround is within `spin_ticks`.
    // `level` is currently 1 (from the miss above), so this `miss` advances to level 2 (skip = 3).
    b.done(500);
    b.miss();
    for _ in 0..3 {
        assert!(!b.peer_spins(501, 100));
        assert!(!b.try_spin());
    }
    assert!(b.peer_spins(501, 100));
}

#[test]
fn ns_to_timespec_handles_zero_subsecond_multisecond_and_u64_max() {
    assert_eq!(ns_to_timespec(0), (0, 0));
    assert_eq!(ns_to_timespec(1), (0, 1));
    assert_eq!(ns_to_timespec(999_999_999), (0, 999_999_999));
    assert_eq!(ns_to_timespec(1_000_000_000), (1, 0));
    assert_eq!(ns_to_timespec(2_500_000_123), (2, 500_000_123));

    let (sec, nsec) = ns_to_timespec(u64::MAX);
    assert_eq!(sec, (u64::MAX / 1_000_000_000) as i64);
    assert_eq!(nsec, (u64::MAX % 1_000_000_000) as i64);
    assert!(sec >= 0);
    assert!((0..1_000_000_000).contains(&nsec));
}

#[test]
fn abi_hasher_update_u32_and_u64_match_le_bytes() {
    let mut h_typed = AbiHasher::new();
    h_typed.update(b"hdr");
    h_typed.update_u32(0x1234_5678);
    h_typed.update_u64(0x0123_4567_89ab_cdef);
    let d_typed = h_typed.finalize();

    let mut h_bytes = AbiHasher::new();
    h_bytes.update(b"hdr");
    h_bytes.update(&0x1234_5678u32.to_le_bytes());
    h_bytes.update(&0x0123_4567_89ab_cdefu64.to_le_bytes());
    let d_bytes = h_bytes.finalize();

    assert_eq!(d_typed, d_bytes);

    let mut h_diff = AbiHasher::new();
    h_diff.update(b"hdr");
    h_diff.update_u32(0x1234_5679);
    h_diff.update_u64(0x0123_4567_89ab_cdef);
    assert_ne!(d_typed, h_diff.finalize());
}

#[test]
fn poll_in_positive_timeout_expires_and_retries_past_eintr() {
    use core::ffi::c_int;
    use core::sync::atomic::AtomicU32;
    use std::time::Duration;

    static SIGUSR2_HITS: AtomicU32 = AtomicU32::new(0);

    extern "C" fn sigusr2_noop(_sig: c_int) {
        SIGUSR2_HITS.fetch_add(1, Ordering::Relaxed);
    }

    struct SigUsr2Guard {
        old: KernelSigAction,
    }

    impl Drop for SigUsr2Guard {
        fn drop(&mut self) {
            // SAFETY: Restores the exact `KernelSigAction` saved when installing our handler.
            let _ = unsafe {
                sys::syscall4(
                    sys::SYS_RT_SIGACTION,
                    SIGUSR2 as usize,
                    (&raw const self.old) as usize,
                    0,
                    SIGSET_SIZE,
                )
            };
        }
    }

    let efd = eventfd2_cloexec_nonblock().expect("eventfd2");
    // 1. Positive timeout on an unreadable eventfd expires and returns false.
    assert!(!poll_in(efd.as_raw_fd(), 5_000_000));

    // 2. Install a temporary no-op SIGUSR2 handler without SA_RESTART so `ppoll`
    //    returns EINTR, and verify `poll_in` retries and observes the subsequent write.
    //    (SIGUSR1 is owned by `kvm::arm64::machine::ensure_kick_signal_handler`.)
    let new_act = KernelSigAction {
        handler: sigusr2_noop as *const () as usize as u64,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let mut old_act = KernelSigAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    // SAFETY: `new_act` and `old_act` match the Linux arm64 `struct sigaction` ABI
    // (`SIGSET_SIZE == 8`) and `sigusr2_noop` performs only an async-signal-safe atomic add.
    sys::decode_ret(unsafe {
        sys::syscall4(
            sys::SYS_RT_SIGACTION,
            SIGUSR2 as usize,
            (&raw const new_act) as usize,
            (&raw mut old_act) as usize,
            SIGSET_SIZE,
        )
    })
    .expect("install temporary SIGUSR2 handler");
    let _sig_guard = SigUsr2Guard { old: old_act };

    let before_hits = SIGUSR2_HITS.load(Ordering::Relaxed);
    let tgid = sys::getpid();
    let tid = sys::gettid();
    let efd_raw = efd.as_raw_fd();

    let readable = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            sys::tgkill(tgid, tid, SIGUSR2).expect("tgkill SIGUSR2");
            std::thread::sleep(Duration::from_millis(10));
            let one: u64 = 1;
            sys::write_all(efd_raw, &one.to_ne_bytes()).expect("write eventfd");
        });
        poll_in(efd_raw, 2_000_000_000)
    });

    assert!(readable, "poll_in must retry past EINTR and observe POLLIN");
    assert!(
        SIGUSR2_HITS.load(Ordering::Relaxed) > before_hits,
        "SIGUSR2 handler must have fired during poll_in"
    );
}
