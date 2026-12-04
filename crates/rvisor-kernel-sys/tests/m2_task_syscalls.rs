#![forbid(unsafe_code)]

//! M2 futex, signal, identity, resource and system-query syscalls, exercised
//! through both the `arm64` and `x86_64` dispatch tables.

mod common;

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESTART, SA_RESTORER, SA_SIGINFO, SI_TKILL, SIGCHLD, SIGKILL, SIGUSR1,
    SIGUSR2, SigSet,
};
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, CLOCK_MONOTONIC_RAW, CLOCK_REALTIME};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::x86_64::{USER_CS, USER_DS, X86_64, X86_64_LAYOUT};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_sys::{
    GuestMm, RestartKind, SignalDeliveryResult, SyscallArgs, SyscallCtx, SyscallOutcome,
    arm_syscall_restart_for_arch, deliver_pending_signals, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, load_x86_64_general_regs, store_x86_64_general_regs, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{
    FUTEX_BITSET_MATCH_ANY, FUTEX_CLOCK_REALTIME, FUTEX_CMP_REQUEUE, FUTEX_OP_ADD, FUTEX_OP_CMP_EQ,
    FUTEX_OP_CMP_GT, FUTEX_OP_SET, FUTEX_PRIVATE_FLAG, FUTEX_REQUEUE, FUTEX_WAIT,
    FUTEX_WAIT_BITSET, FUTEX_WAKE, FUTEX_WAKE_BITSET, FUTEX_WAKE_OP, RLIMIT_NOFILE, RLIMIT_STACK,
    RLimit, TaskHandleSet, TaskTables, futex_wake_op_val3,
};

use common::{PAGE_U64, TestKernelEnv};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const EINTR_RET: u64 = (-4i64) as u64;

// ============================================================================
// Arch-selectable stub platform (all memory goes through `MmManager` copies)
// ============================================================================

struct ArchStub {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl ArchStub {
    fn new(arch: ArchKind) -> Arc<Self> {
        Arc::new(Self {
            arch,
            next_space: AtomicU64::new(1),
        })
    }
}

impl Platform for ArchStub {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: match self.arch {
                ArchKind::Arm64 => Arm64::DEFAULT_FP_LAYOUT,
                ArchKind::X86_64 => X86_64::DEFAULT_FP_LAYOUT,
            },
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        match self.arch {
            ArchKind::Arm64 => ARM64_LAYOUT,
            ArchKind::X86_64 => X86_64_LAYOUT,
        }
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed)))
    }

    fn destroy_address_space(&self, _space: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn map(
        &self,
        _space: SpaceId,
        _at: GuestRange,
        _src: MapSource,
        _prot: Prot,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _space: SpaceId, _at: GuestRange, _prot: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _space: SpaceId, _at: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(
        &self,
        _vcpu: VcpuId,
        _space: SpaceId,
        _regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        Ok(Exit::Kicked)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, _out: &mut [u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ============================================================================
// Helpers
// ============================================================================

type Env = TestKernelEnv<ArchStub>;

fn new_env(arch: ArchKind) -> Env {
    let mut env = TestKernelEnv::with_platform(ArchStub::new(arch));
    let stack = map_rw(&env, 16 * PAGE_U64);
    let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
    g.sp = stack + 15 * PAGE_U64;
    g.pc = 0x40_1000;
    if arch == ArchKind::X86_64 {
        let owner = env.owner.as_mut().unwrap();
        let mut r = load_x86_64_general_regs(&env.tasks, owner);
        r.cs = USER_CS;
        r.ss = USER_DS;
        r.eflags = 0x202;
        store_x86_64_general_regs(&env.tasks, owner, r);
    }
    env
}

fn map_rw(env: &Env, len: u64) -> u64 {
    env.mm
        .mmap_anonymous_abi(
            &env.thread,
            env.as_handle,
            0,
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("mmap")
}

fn nr_of(arch: ArchKind, name: &str) -> usize {
    let spec = sys::REGISTERED_SYSCALLS
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("syscall {name} not registered"));
    match arch {
        ArchKind::Arm64 => spec.nr_arm64,
        ArchKind::X86_64 => spec.nr_x86_64,
    }
    .unwrap_or_else(|| panic!("syscall {name} has no {arch:?} number"))
}

fn dispatch(ctx: &mut SyscallCtx<'_>, name: &str, args: [u64; 6]) -> SyscallOutcome {
    let arch = ctx.arch();
    let nr = nr_of(arch, name);
    let args = SyscallArgs { args };
    match arch {
        ArchKind::Arm64 => dispatch_syscall_arm64(nr, ctx, &args),
        ArchKind::X86_64 => dispatch_syscall_x86_64(nr, ctx, &args),
    }
}

fn call(env: &mut Env, name: &str, args: [u64; 6]) -> SyscallOutcome {
    let mut ctx = env.make_ctx();
    dispatch(&mut ctx, name, args)
}

fn a(args: &[u64]) -> [u64; 6] {
    let mut out = [0u64; 6];
    out[..args.len()].copy_from_slice(args);
    out
}

fn err(e: Errno) -> SyscallOutcome {
    SyscallOutcome::Error(e)
}

fn read(env: &Env, addr: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    env.mm.copy_in(env.as_handle, addr, &mut buf).unwrap();
    buf
}

fn write(env: &Env, addr: u64, bytes: &[u8]) {
    env.mm.copy_out(env.as_handle, addr, bytes).unwrap();
}

fn u32_at(env: &Env, addr: u64) -> u32 {
    u32::from_le_bytes(read(env, addr, 4).try_into().unwrap())
}

fn u64_at(env: &Env, addr: u64) -> u64 {
    u64::from_le_bytes(read(env, addr, 8).try_into().unwrap())
}

fn write_timespec(env: &Env, addr: u64, nanos: u64) {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&(nanos / 1_000_000_000).to_le_bytes());
    b[8..].copy_from_slice(&(nanos % 1_000_000_000).to_le_bytes());
    write(env, addr, &b);
}

fn timespec_nanos(env: &Env, addr: u64) -> u64 {
    u64_at(env, addr) * 1_000_000_000 + u64_at(env, addr + 8)
}

fn install_handler(env: &Env, signo: i32, flags: u64) {
    let act = KernelSigAction {
        handler: 0x40_2000,
        flags: flags | SA_RESTORER | SA_SIGINFO,
        restorer: 0x40_3000,
        mask: SigSet::EMPTY,
    };
    env.tasks
        .sigaction(env.thread_group, signo, Some(act), &env.thread)
        .unwrap();
}

/// Put the registers in the state the run loop leaves them in at syscall entry.
fn enter_syscall(env: &mut Env, name: &str, arg0: u64) {
    let arch = env.mm.platform().caps().arch;
    let nr = nr_of(arch, name) as u64;
    let g = env.tasks.general_regs_mut(env.owner.as_mut().unwrap());
    match arch {
        ArchKind::Arm64 => {
            g.x[8] = nr;
            g.x[0] = arg0;
            g.orig_x0 = arg0;
        }
        ArchKind::X86_64 => {
            g.x[0] = nr;
            g.orig_x0 = nr;
        }
    }
}

fn insn_len(arch: ArchKind) -> u64 {
    match arch {
        ArchKind::Arm64 => 4,
        ArchKind::X86_64 => 2,
    }
}

/// What the run loop does with `Restart(kind)` when no handler intervenes:
/// rewind and re-execute the syscall instruction (the PC returns to post-syscall).
fn restart_without_handler(env: &mut Env, kind: RestartKind) {
    let arch = env.mm.platform().caps().arch;
    let owner = env.owner.as_mut().unwrap();
    arm_syscall_restart_for_arch(arch, &env.tasks, owner, kind);
    env.tasks.general_regs_mut(owner).pc += insn_len(arch);
}

fn deliver(env: &mut Env, restart: Option<RestartKind>) -> SignalDeliveryResult {
    deliver_pending_signals(
        &env.mm,
        &env.tasks,
        env.owner.as_mut().unwrap(),
        env.thread_group,
        env.as_handle,
        &env.thread,
        restart,
    )
}

fn ret_reg(env: &Env) -> u64 {
    env.tasks.general_regs(env.owner_ref()).x[0]
}

fn blocked(env: &Env) -> SigSet {
    env.tasks.blocked_mask(env.owner_ref())
}

fn set_blocked(env: &mut Env, set: SigSet) {
    let owner = env.owner.as_mut().unwrap();
    env.tasks.set_blocked_mask(owner, set);
}

/// A second task (thread) in the environment's thread group, driven from its own host thread.
struct Peer {
    owner: PrivateOwner<Task>,
    task: Handle<Task>,
    tid: u32,
    tg: Handle<ThreadGroup>,
}

fn spawn_thread(env: &Env) -> Peer {
    let s = env
        .tasks
        .clone_thread(
            env.thread_group,
            SigSet::EMPTY,
            &env.thread,
            TaskHandleSet {
                address_space: env.as_handle,
                ..TaskHandleSet::default()
            },
        )
        .expect("clone_thread");
    Peer {
        owner: s.owner,
        task: s.task,
        tid: s.tid,
        tg: s.thread_group,
    }
}

fn spawn_child_process(env: &Env) -> (Peer, u32) {
    let s = env
        .tasks
        .clone_process(
            env.thread_group,
            false,
            SigSet::EMPTY,
            &env.thread,
            TaskHandleSet {
                address_space: env.as_handle,
                ..TaskHandleSet::default()
            },
        )
        .expect("clone_process");
    (
        Peer {
            owner: s.owner,
            task: s.task,
            tid: s.tid,
            tg: s.thread_group,
        },
        s.tgid,
    )
}

/// Run `f` with a syscall context for `peer` on the calling host thread.
fn with_peer_ctx<R>(
    mm: &dyn GuestMm,
    tasks: &TaskTables,
    as_handle: Handle<rvisor_kernel_core::kind::AddressSpace>,
    peer: &mut Peer,
    thread: &mut RegisteredThread,
    f: impl FnOnce(&mut SyscallCtx<'_>) -> R,
) -> R {
    let mut deferred = DeferredList::new();
    let mut ctx = SyscallCtx {
        mm,
        tasks,
        owner: &mut peer.owner,
        thread_group: peer.tg,
        address_space: as_handle,
        thread,
        deferred: &mut deferred,
        syscall_nr: 0,
        orig_arg0: 0,
        fp_restored: false,
        fp_xstate: None,
        vfs: None,
        fd_table: None,
        fs_ctx: None,
        net: None,
        kernel: None,
    };
    let r = f(&mut ctx);
    tasks.drain_deferred_list(&mut deferred, thread, |_| {});
    r
}

/// Main-task context built from disjoint fields, so other host threads may keep
/// shared borrows of `env.mm` / `env.tasks` meanwhile.
macro_rules! main_ctx {
    ($env:ident) => {
        SyscallCtx {
            mm: &$env.mm,
            tasks: &$env.tasks,
            owner: $env.owner.as_mut().unwrap(),
            thread_group: $env.thread_group,
            address_space: $env.as_handle,
            thread: &mut $env.thread,
            deferred: &mut $env.deferred,
            syscall_nr: 0,
            orig_arg0: 0,
            fp_restored: false,
            fp_xstate: None,
            vfs: None,
            fd_table: None,
            fs_ctx: None,
            net: None,
            kernel: None,
        }
    };
}

fn retire(env: &Env, peer: Peer) {
    env.tasks.exit_task(peer.owner, 0, &env.thread);
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

// ============================================================================
// Registration
// ============================================================================

#[test]
fn every_added_syscall_is_registered_on_both_tables_with_linux_numbers() {
    let both: &[(&str, usize, usize)] = &[
        ("futex", 98, 202),
        ("set_robust_list", 99, 273),
        ("get_robust_list", 100, 274),
        ("clock_nanosleep", 115, 230),
        ("sched_setaffinity", 122, 203),
        ("sched_getaffinity", 123, 204),
        ("sched_yield", 124, 24),
        ("kill", 129, 62),
        ("tkill", 130, 200),
        ("tgkill", 131, 234),
        ("rt_sigsuspend", 133, 130),
        ("rt_sigpending", 136, 127),
        ("rt_sigtimedwait", 137, 128),
        ("rt_sigqueueinfo", 138, 129),
        ("setgid", 144, 106),
        ("setuid", 146, 105),
        ("setresuid", 147, 117),
        ("getresuid", 148, 118),
        ("setresgid", 149, 119),
        ("getresgid", 150, 120),
        ("times", 153, 100),
        ("setpgid", 154, 109),
        ("getpgid", 155, 121),
        ("getsid", 156, 124),
        ("setsid", 157, 112),
        ("getgroups", 158, 115),
        ("setgroups", 159, 116),
        ("uname", 160, 63),
        ("getrlimit", 163, 97),
        ("setrlimit", 164, 160),
        ("getrusage", 165, 98),
        ("prctl", 167, 157),
        ("getcpu", 168, 309),
        ("gettimeofday", 169, 96),
        ("sysinfo", 179, 99),
        ("prlimit64", 261, 302),
        ("getrandom", 278, 318),
        ("membarrier", 283, 324),
        ("rseq", 293, 334),
    ];
    for &(name, arm, x86) in both {
        assert_eq!(nr_of(ArchKind::Arm64, name), arm, "{name} arm64");
        assert_eq!(nr_of(ArchKind::X86_64, name), x86, "{name} x86_64");
        assert_eq!(
            rvisor_kernel_sys::lookup_syscall_arm64(arm).unwrap().name,
            name
        );
        assert_eq!(
            rvisor_kernel_sys::lookup_syscall_x86_64(x86).unwrap().name,
            name
        );
    }
    for &(name, x86) in &[("pause", 34usize), ("getpgrp", 111), ("time", 201)] {
        assert_eq!(nr_of(ArchKind::X86_64, name), x86, "{name} x86_64");
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        assert_eq!(spec.nr_arm64, None, "{name} is x86-64 only");
    }
}

// ============================================================================
// futex
// ============================================================================

#[test]
fn futex_wait_and_wake_across_two_host_threads() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let word = map_rw(&env, PAGE_U64);
        let mut peer = spawn_thread(&env);
        let futex = env.tasks.futex_table();

        std::thread::scope(|s| {
            let mm: &dyn GuestMm = &env.mm;
            let tasks: &TaskTables = &env.tasks;
            let as_handle = env.as_handle;
            let quiescence = Arc::clone(&env.quiescence);
            let peer = &mut peer;
            let waiter = s.spawn(move || {
                let mut thread = quiescence.register();
                with_peer_ctx(mm, tasks, as_handle, peer, &mut thread, |ctx| {
                    dispatch(
                        ctx,
                        "futex",
                        a(&[word, u64::from(FUTEX_WAIT | FUTEX_PRIVATE_FLAG), 0]),
                    )
                })
            });
            wait_until("waiter queued", || futex.live_waiter_count() == 1);
            let woke = dispatch(
                &mut main_ctx!(env),
                "futex",
                a(&[word, u64::from(FUTEX_WAKE | FUTEX_PRIVATE_FLAG), 1]),
            );
            assert_eq!(
                woke,
                SyscallOutcome::Return(1),
                "{arch:?}: one waiter woken"
            );
            assert_eq!(waiter.join().unwrap(), SyscallOutcome::Return(0));
        });
        assert_eq!(futex.live_waiter_count(), 0);
        retire(&env, peer);
        env.teardown();
    }
}

#[test]
fn futex_requeue_and_cmp_requeue_move_waiters_and_count_both() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let page = map_rw(&env, PAGE_U64);
        let (fa, fb) = (page, page + 64);
        let mut p1 = spawn_thread(&env);
        let mut p2 = spawn_thread(&env);
        let futex = env.tasks.futex_table();
        write(&env, fa, &7u32.to_le_bytes());

        std::thread::scope(|s| {
            for peer in [&mut p1, &mut p2] {
                let mm: &dyn GuestMm = &env.mm;
                let tasks: &TaskTables = &env.tasks;
                let as_handle = env.as_handle;
                let quiescence = Arc::clone(&env.quiescence);
                s.spawn(move || {
                    let mut thread = quiescence.register();
                    let out = with_peer_ctx(mm, tasks, as_handle, peer, &mut thread, |ctx| {
                        dispatch(ctx, "futex", a(&[fa, u64::from(FUTEX_WAIT), 7]))
                    });
                    assert_eq!(out, SyscallOutcome::Return(0));
                });
            }
            wait_until("two waiters", || futex.live_waiter_count() == 2);
            let mut ctx = main_ctx!(env);
            assert_eq!(
                dispatch(
                    &mut ctx,
                    "futex",
                    a(&[fa, u64::from(FUTEX_CMP_REQUEUE), 1, 1, fb, 8])
                ),
                err(Errno::EAGAIN),
                "{arch:?}: CMP_REQUEUE value mismatch"
            );
            assert_eq!(
                dispatch(
                    &mut ctx,
                    "futex",
                    a(&[fa, u64::from(FUTEX_CMP_REQUEUE), 1, 1, fb, 7])
                ),
                SyscallOutcome::Return(2),
                "{arch:?}: one woken + one requeued"
            );
            assert_eq!(
                dispatch(&mut ctx, "futex", a(&[fa, u64::from(FUTEX_WAKE), 1])),
                SyscallOutcome::Return(0),
                "{arch:?}: nobody left on the source"
            );
            assert_eq!(
                dispatch(&mut ctx, "futex", a(&[fb, u64::from(FUTEX_WAKE), 1])),
                SyscallOutcome::Return(1),
                "{arch:?}: the requeued waiter is on the target"
            );
            assert_eq!(
                dispatch(
                    &mut ctx,
                    "futex",
                    a(&[fa, u64::from(FUTEX_REQUEUE), 1, 1, fb])
                ),
                SyscallOutcome::Return(0)
            );
        });
        retire(&env, p1);
        retire(&env, p2);
        env.teardown();
    }
}

#[test]
fn futex_value_mismatch_alignment_and_unsupported_ops() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let word = map_rw(&env, PAGE_U64);
        write(&env, word, &5u32.to_le_bytes());
        let wait = u64::from(FUTEX_WAIT);
        assert_eq!(
            call(&mut env, "futex", a(&[word, wait, 4])),
            err(Errno::EAGAIN)
        );
        assert_eq!(
            call(&mut env, "futex", a(&[word + 2, wait, 5])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[word, u64::from(FUTEX_WAIT_BITSET), 5, 0, 0, 0])
            ),
            err(Errno::EINVAL),
            "zero bitset"
        );
        const FUTEX_WAIT_REQUEUE_PI: u64 = 11;
        assert_eq!(
            call(&mut env, "futex", a(&[word, FUTEX_WAIT_REQUEUE_PI, 1])),
            err(Errno::ENOSYS)
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[word, u64::from(FUTEX_WAKE | FUTEX_CLOCK_REALTIME), 1])
            ),
            err(Errno::ENOSYS),
            "CLOCK_REALTIME only applies to waits"
        );
        assert_eq!(
            call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAKE), 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[word, u64::from(FUTEX_WAKE_BITSET), 1, 0, 0, 0])
            ),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "futex", a(&[0x10, wait, 0])),
            err(Errno::EFAULT),
            "unmapped futex word"
        );
        let cmp = u64::from(FUTEX_CMP_REQUEUE);
        assert_eq!(
            call(&mut env, "futex", a(&[0x10, cmp, 1, 1, word, 0])),
            err(Errno::EFAULT),
            "CMP_REQUEUE on an unmapped word"
        );
        let fresh = map_rw(&env, PAGE_U64);
        assert_eq!(
            call(&mut env, "futex", a(&[fresh, cmp, 1, 1, word, 0])),
            SyscallOutcome::Return(0),
            "CMP_REQUEUE faults an untouched page in and compares zero"
        );
        let ts = word + 64;
        write(&env, ts, &[0u8; 8]);
        write(&env, ts + 8, &2_000_000_000u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "futex", a(&[word, wait, 5, ts])),
            err(Errno::EINVAL),
            "tv_nsec out of range"
        );
        env.teardown();
    }
}

#[test]
fn futex_wake_op_end_to_end_cross_thread_and_errors() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let page = map_rw(&env, PAGE_U64);
        let ro_page = map_rw(&env, PAGE_U64);
        write(&env, ro_page, &42u32.to_le_bytes());
        assert_eq!(
            call(
                &mut env,
                "mprotect",
                a(&[ro_page, PAGE_U64, u64::from(PROT_READ)])
            ),
            SyscallOutcome::Return(0),
            "{arch:?}: mprotect PROT_READ"
        );

        let (fa, fb) = (page, page + 64);
        let wake_op = u64::from(FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG);

        // Alignment, unmapped, read-only, and invalid op/cmp errors.
        let valid_val3 = u64::from(futex_wake_op_val3(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_EQ, 0));
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[fa + 2, wake_op, 1, 1, fb, valid_val3])
            ),
            err(Errno::EINVAL),
            "{arch:?}: misaligned uaddr"
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[fa, wake_op, 1, 1, fb + 2, valid_val3])
            ),
            err(Errno::EINVAL),
            "{arch:?}: misaligned uaddr2"
        );
        assert_eq!(
            call(&mut env, "futex", a(&[fa, wake_op, 1, 1, 0x10, valid_val3])),
            err(Errno::EFAULT),
            "{arch:?}: unmapped uaddr2"
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[fa, wake_op, 1, 1, ro_page, valid_val3])
            ),
            err(Errno::EFAULT),
            "{arch:?}: unwritable PROT_READ uaddr2"
        );
        assert_eq!(u32_at(&env, ro_page), 42);
        // Write-only VMA (`PROT_WRITE` without `PROT_READ`) must succeed cleanly on the
        // first writable fault without spinning `EAGAIN` (and `PROT_NONE` returns `-EFAULT`).
        let wo_page = map_rw(&env, PAGE_U64);
        write(&env, wo_page, &7u32.to_le_bytes());
        assert_eq!(
            call(
                &mut env,
                "mprotect",
                a(&[wo_page, PAGE_U64, u64::from(PROT_WRITE)])
            ),
            SyscallOutcome::Return(0),
            "{arch:?}: mprotect PROT_WRITE"
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[fa, wake_op, 1, 1, wo_page, valid_val3])
            ),
            SyscallOutcome::Return(0),
            "{arch:?}: PROT_WRITE-only uaddr2 succeeds"
        );
        assert_eq!(
            call(
                &mut env,
                "mprotect",
                a(&[wo_page, PAGE_U64, u64::from(PROT_READ | PROT_WRITE)])
            ),
            SyscallOutcome::Return(0),
            "{arch:?}: restore PROT_READ|PROT_WRITE on wo_page"
        );
        assert_eq!(u32_at(&env, wo_page), 8);
        assert_eq!(
            call(&mut env, "mprotect", a(&[wo_page, PAGE_U64, 0])),
            SyscallOutcome::Return(0),
            "{arch:?}: mprotect PROT_NONE"
        );
        assert_eq!(
            call(
                &mut env,
                "futex",
                a(&[fa, wake_op, 1, 1, wo_page, valid_val3])
            ),
            err(Errno::EFAULT),
            "{arch:?}: PROT_NONE uaddr2 returns EFAULT"
        );
        let bad_op = u64::from(futex_wake_op_val3(6, 1, FUTEX_OP_CMP_EQ, 0));
        assert_eq!(
            call(&mut env, "futex", a(&[fa, wake_op, 1, 1, fb, bad_op])),
            err(Errno::ENOSYS),
            "{arch:?}: invalid FUTEX_WAKE_OP op"
        );
        let bad_cmp = u64::from(futex_wake_op_val3(FUTEX_OP_SET, 1, 9, 0));
        assert_eq!(
            call(&mut env, "futex", a(&[fa, wake_op, 1, 1, fb, bad_cmp])),
            err(Errno::ENOSYS),
            "{arch:?}: invalid FUTEX_WAKE_OP cmp"
        );

        // Cross-thread wake on uaddr + conditional wake on uaddr2 (cmp false vs true),
        // including val <= 0 / val2 <= 0 clamping to 1 waiter.
        let mut p1 = spawn_thread(&env);
        let mut p2 = spawn_thread(&env);
        let mut p3 = spawn_thread(&env);
        write(&env, fa, &10u32.to_le_bytes());
        write(&env, fb, &20u32.to_le_bytes());

        std::thread::scope(|s| {
            for (peer, addr, expected) in [
                (&mut p1, fa, 10u32),
                (&mut p2, fa, 10u32),
                (&mut p3, fb, 20u32),
            ] {
                let mm: &dyn GuestMm = &env.mm;
                let tasks: &TaskTables = &env.tasks;
                let as_handle = env.as_handle;
                let quiescence = Arc::clone(&env.quiescence);
                s.spawn(move || {
                    let mut thread = quiescence.register();
                    let out = with_peer_ctx(mm, tasks, as_handle, peer, &mut thread, |ctx| {
                        dispatch(
                            ctx,
                            "futex",
                            a(&[
                                addr,
                                u64::from(FUTEX_WAIT | FUTEX_PRIVATE_FLAG),
                                u64::from(expected),
                            ]),
                        )
                    });
                    assert_eq!(out, SyscallOutcome::Return(0));
                });
            }
            wait_until("three waiters", || {
                env.tasks.futex_table().live_waiter_count() == 3
            });

            // 1) cmp false (oldval 20 > 25 is false): updates *fb to 25, wakes 1 on fa (val=0 clamps to 1), 0 on fb.
            let val3_false = u64::from(futex_wake_op_val3(FUTEX_OP_ADD, 5, FUTEX_OP_CMP_GT, 25));
            {
                let mut ctx = main_ctx!(env);
                assert_eq!(
                    dispatch(&mut ctx, "futex", a(&[fa, wake_op, 0, 1, fb, val3_false])),
                    SyscallOutcome::Return(1),
                    "{arch:?}: cmp false wakes only uaddr waiter"
                );
            }
            assert_eq!(u32_at(&env, fb), 25);
            wait_until("two waiters left", || {
                env.tasks.futex_table().live_waiter_count() == 2
            });

            // 2) cmp true (oldval 25 == 25): sets *fb to -3, wakes remaining waiter on fa and waiter on fb (val2 = -1 clamps to 1).
            let val3_true = u64::from(futex_wake_op_val3(FUTEX_OP_SET, -3, FUTEX_OP_CMP_EQ, 25));
            {
                let mut ctx = main_ctx!(env);
                assert_eq!(
                    dispatch(
                        &mut ctx,
                        "futex",
                        a(&[fa, wake_op, 1, (-1i32) as u32 as u64, fb, val3_true])
                    ),
                    SyscallOutcome::Return(2),
                    "{arch:?}: cmp true wakes both uaddr and uaddr2 waiters"
                );
            }
            assert_eq!(u32_at(&env, fb), (-3i32) as u32);
        });
        retire(&env, p1);
        retire(&env, p2);
        retire(&env, p3);
        env.teardown();
    }
}

#[test]
fn futex_timeouts_relative_and_absolute_on_both_clocks() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let word = map_rw(&env, PAGE_U64);
        let ts = word + 64;

        write_timespec(&env, ts, 20_000_000);
        let t0 = Instant::now();
        assert_eq!(
            call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAIT), 0, ts])),
            err(Errno::ETIMEDOUT)
        );
        assert!(t0.elapsed() >= Duration::from_millis(20));

        for (flag, clock) in [(0, CLOCK_MONOTONIC), (FUTEX_CLOCK_REALTIME, CLOCK_REALTIME)] {
            let now = clock_now(&mut env, clock, ts);
            write_timespec(&env, ts, now + 20_000_000);
            let t0 = Instant::now();
            let op = u64::from(FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG | flag);
            assert_eq!(
                call(
                    &mut env,
                    "futex",
                    a(&[word, op, 0, ts, 0, u64::from(FUTEX_BITSET_MATCH_ANY)])
                ),
                err(Errno::ETIMEDOUT),
                "{arch:?} clock {clock}"
            );
            assert!(t0.elapsed() >= Duration::from_millis(15));
        }
        assert!(!env.tasks.restart_record(env.owner_ref()).is_active());
        env.teardown();
    }
}

fn clock_now(env: &mut Env, clock: i32, scratch: u64) -> u64 {
    assert_eq!(
        call(env, "clock_gettime", a(&[clock as u64, scratch])),
        SyscallOutcome::Return(0)
    );
    timespec_nanos(env, scratch)
}

#[test]
fn futex_signal_interruption_restarts_with_sa_restart_and_eintrs_without() {
    for arch in ARCHES {
        for sa_restart in [true, false] {
            let mut env = new_env(arch);
            let word = map_rw(&env, PAGE_U64);
            install_handler(&env, SIGUSR1, if sa_restart { SA_RESTART } else { 0 });
            enter_syscall(&mut env, "futex", word);
            let pc = env.tasks.general_regs(env.owner_ref()).pc;
            let tid = env.tid;
            assert_eq!(
                call(&mut env, "tkill", a(&[u64::from(tid), SIGUSR1 as u64])),
                SyscallOutcome::Return(0)
            );
            let out = call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAIT), 0]));
            assert_eq!(
                out,
                SyscallOutcome::Restart(RestartKind::Sys),
                "untimed wait -> ERESTARTSYS"
            );
            assert!(matches!(
                deliver(&mut env, Some(RestartKind::Sys)),
                SignalDeliveryResult::DeliveredHandler { signo: SIGUSR1, .. }
            ));
            let rec = *env.tasks.restart_record(env.owner_ref());
            if sa_restart {
                assert!(rec.is_active(), "{arch:?}: SA_RESTART arms the restart");
                assert_eq!(rec.pinned_aux, pc);
                assert_ne!(ret_reg(&env), EINTR_RET);
            } else {
                assert!(!rec.is_active());
            }
            // The interrupted context saved in the frame is what `rt_sigreturn` restores.
            let out = rt_sigreturn(&mut env);
            assert_eq!(out, SyscallOutcome::NoWriteReturn);
            let g = env.tasks.general_regs(env.owner_ref());
            if sa_restart {
                assert_eq!(
                    g.pc,
                    pc - insn_len(arch),
                    "{arch:?}: rewound onto the syscall"
                );
            } else {
                assert_eq!(g.pc, pc);
                assert_eq!(g.x[0], EINTR_RET, "{arch:?}: -EINTR without SA_RESTART");
            }
            env.teardown();
        }
    }
}

fn rt_sigreturn(env: &mut Env) -> SyscallOutcome {
    if env.mm.platform().caps().arch == ArchKind::X86_64 {
        // The handler's `ret` pops `pretcode` before the restorer issues rt_sigreturn.
        env.tasks.general_regs_mut(env.owner.as_mut().unwrap()).sp += 8;
    }
    call(env, "rt_sigreturn", [0; 6])
}

#[test]
fn futex_timed_wait_restart_keeps_the_absolute_deadline() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let word = map_rw(&env, PAGE_U64);
        let ts = word + 64;
        install_handler(&env, SIGUSR1, 0);
        write_timespec(&env, ts, 150_000_000);
        enter_syscall(&mut env, "futex", word);
        let t0 = Instant::now();
        let tid = env.tid;
        call(&mut env, "tkill", a(&[u64::from(tid), SIGUSR1 as u64]));
        let out = call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAIT), 0, ts]));
        assert_eq!(out, SyscallOutcome::Restart(RestartKind::RestartBlock));
        let armed = env
            .tasks
            .restart_record(env.owner_ref())
            .deadline()
            .unwrap();

        // No handler runs (the signal is consumed elsewhere): the syscall re-executes.
        let owner = env.owner.as_ref().unwrap();
        assert!(
            env.tasks
                .dequeue_deliverable_signal(owner, &env.thread)
                .is_some()
        );
        restart_without_handler(&mut env, RestartKind::RestartBlock);
        std::thread::sleep(Duration::from_millis(60));
        // A changed timespec in guest memory must not be re-read on restart.
        write_timespec(&env, ts, 5_000_000_000);
        let out = call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAIT), 0, ts]));
        assert_eq!(out, err(Errno::ETIMEDOUT));
        let total = t0.elapsed();
        assert!(total >= Duration::from_millis(150), "{arch:?}: {total:?}");
        assert!(
            total < Duration::from_millis(1500),
            "{arch:?}: deadline reset: {total:?}"
        );
        assert_eq!(armed.clock, rvisor_kernel_task::ClockId::Monotonic);
        env.teardown();
    }
}

#[test]
fn futex_stop_the_world_unwind_resumes_against_the_same_deadline() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let word = map_rw(&env, PAGE_U64);
        let ts = word + 64;
        write_timespec(&env, ts, 300_000_000);
        enter_syscall(&mut env, "futex", word);
        let t0 = Instant::now();
        env.tasks.request_task_stop(env.task);
        let out = call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAIT), 0, ts]));
        assert_eq!(out, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        assert!(
            env.tasks
                .restart_record(env.owner_ref())
                .deadline()
                .is_some()
        );
        std::thread::sleep(Duration::from_millis(250));
        write_timespec(&env, ts, 5_000_000_000);
        env.tasks.clear_task_stop(env.task);
        restart_without_handler(&mut env, RestartKind::StopTheWorld);
        let out = call(&mut env, "futex", a(&[word, u64::from(FUTEX_WAIT), 0, ts]));
        assert_eq!(out, err(Errno::ETIMEDOUT));
        let total = t0.elapsed();
        assert!(total >= Duration::from_millis(300), "{arch:?}: {total:?}");
        assert!(
            total < Duration::from_millis(500),
            "{arch:?}: STW must not restart the relative timeout ({total:?})"
        );
        env.teardown();
    }
}

#[test]
fn robust_list_set_and_get() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        assert_eq!(
            call(&mut env, "set_robust_list", a(&[0x5000, 16])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "set_robust_list", a(&[0x5000, 24])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "get_robust_list", a(&[0, buf, buf + 8])),
            SyscallOutcome::Return(0)
        );
        assert_eq!((u64_at(&env, buf), u64_at(&env, buf + 8)), (0x5000, 24));
        let tid = env.tid;
        assert_eq!(
            call(
                &mut env,
                "get_robust_list",
                a(&[u64::from(tid), buf, buf + 8])
            ),
            SyscallOutcome::Return(0)
        );
        let peer = spawn_thread(&env);
        assert_eq!(
            call(
                &mut env,
                "get_robust_list",
                a(&[u64::from(peer.tid), buf, buf + 8])
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!((u64_at(&env, buf), u64_at(&env, buf + 8)), (0, 0));
        assert_eq!(
            call(&mut env, "get_robust_list", a(&[999_999, buf, buf + 8])),
            err(Errno::ESRCH)
        );
        retire(&env, peer);
        env.teardown();
    }
}

// ============================================================================
// Signals
// ============================================================================

#[test]
fn kill_to_a_thread_group_wakes_a_thread_that_does_not_block_the_signal() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        install_handler(&env, SIGUSR1, 0);
        set_blocked(&mut env, SigSet::of(SIGUSR1));
        let mut sleeper = spawn_thread(&env);
        let sleeper_task = sleeper.task;
        let tgid = env.tgid;

        std::thread::scope(|s| {
            let mm: &dyn GuestMm = &env.mm;
            let tasks: &TaskTables = &env.tasks;
            let as_handle = env.as_handle;
            let quiescence = Arc::clone(&env.quiescence);
            let sleeper = &mut sleeper;
            let h = s.spawn(move || {
                let mut thread = quiescence.register();
                with_peer_ctx(mm, tasks, as_handle, sleeper, &mut thread, |ctx| {
                    let mask = ctx.tasks.blocked_mask(ctx.owner);
                    ctx.tasks.enter_saved_sigmask(ctx.owner, mask);
                    let task = ctx.owner.handle();
                    let t = ctx.tasks.prepare_wait(task);
                    let r = ctx.tasks.wait_with_ticket(
                        ctx.owner,
                        ctx.thread,
                        t,
                        rvisor_kernel_task::WaitKind::Interruptible,
                        None,
                    );
                    let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
                    r
                })
            });
            wait_until("sleeper waiting", || {
                env.tasks.waiters().is_in_interruptible_wait(sleeper_task)
            });
            assert_eq!(
                dispatch(
                    &mut main_ctx!(env),
                    "kill",
                    a(&[u64::from(tgid), SIGUSR1 as u64])
                ),
                SyscallOutcome::Return(0)
            );
            assert_eq!(
                h.join().unwrap(),
                rvisor_kernel_task::WaitResult::InterruptedBySignal
            );
        });
        let owner = env.owner.as_ref().unwrap();
        assert!(
            !env.tasks.has_deliverable_signal(owner, &env.thread),
            "{arch:?}: the blocking thread is not a delivery target"
        );
        assert!(
            env.tasks
                .has_deliverable_signal(&sleeper.owner, &env.thread)
        );
        retire(&env, sleeper);
        env.teardown();
    }
}

#[test]
fn kill_tkill_tgkill_argument_and_target_checks() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let (tgid, tid) = (u64::from(env.tgid), u64::from(env.tid));
        assert_eq!(call(&mut env, "kill", a(&[tgid, 65])), err(Errno::EINVAL));
        assert_eq!(
            call(&mut env, "kill", a(&[tgid, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(call(&mut env, "kill", a(&[424_242, 0])), err(Errno::ESRCH));
        assert_eq!(call(&mut env, "tkill", a(&[0, 0])), err(Errno::EINVAL));
        assert_eq!(
            call(&mut env, "tkill", a(&[tid, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "tgkill", a(&[tgid + 1000, tid, 0])),
            err(Errno::ESRCH)
        );
        assert_eq!(
            call(&mut env, "tgkill", a(&[tgid, tid, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "kill", a(&[u64::MAX, 0])),
            err(Errno::ESRCH),
            "-1: nobody else"
        );

        // A non-leader TID names its whole process (process-directed queue).
        let peer = spawn_thread(&env);
        let ptid = u64::from(peer.tid);
        set_blocked(&mut env, SigSet::of(SIGUSR2));
        assert_eq!(
            call(&mut env, "kill", a(&[ptid, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getpgid", a(&[ptid])),
            SyscallOutcome::Return(tgid)
        );
        assert_eq!(
            call(&mut env, "kill", a(&[ptid, SIGUSR2 as u64])),
            SyscallOutcome::Return(0)
        );
        assert!(
            env.tasks
                .pending_signals(env.owner_ref(), &env.thread)
                .contains(SIGUSR2)
        );
        let owner = env.owner.as_ref().unwrap();
        let got = env
            .tasks
            .dequeue_signal_in_set(owner, &env.thread, SigSet::of(SIGUSR2));
        assert_eq!(got.map(|i| i.signo), Some(SIGUSR2));
        assert_eq!(
            call(&mut env, "setpgid", a(&[ptid, 0])),
            err(Errno::EINVAL),
            "setpgid on a non-leader thread"
        );
        retire(&env, peer);

        // kill(0, sig) reaches the caller's process group; -pgid names another group.
        set_blocked(&mut env, SigSet::of(SIGUSR1));
        assert_eq!(
            call(&mut env, "kill", a(&[0, SIGUSR1 as u64])),
            SyscallOutcome::Return(0)
        );
        let pending = env.tasks.pending_signals(env.owner_ref(), &env.thread);
        assert!(pending.contains(SIGUSR1));
        let (child, child_tgid) = spawn_child_process(&env);
        let ct = u64::from(child_tgid);
        assert_eq!(
            call(&mut env, "setpgid", a(&[ct, 0])),
            SyscallOutcome::Return(0)
        );
        let neg = (i64::from(child_tgid)).wrapping_neg() as u64;
        assert_eq!(
            call(&mut env, "kill", a(&[neg, SIGUSR2 as u64])),
            SyscallOutcome::Return(0)
        );
        assert!(
            env.tasks
                .pending_signals(&child.owner, &env.thread)
                .contains(SIGUSR2)
        );
        assert!(
            !env.tasks
                .pending_signals(env.owner_ref(), &env.thread)
                .contains(SIGUSR2)
        );
        assert_eq!(
            call(&mut env, "kill", a(&[neg - 1000, 0])),
            err(Errno::ESRCH)
        );
        // kill(-1, sig) reaches every other process (not init, not the caller).
        assert_eq!(
            call(&mut env, "kill", a(&[u64::MAX, 0])),
            SyscallOutcome::Return(0)
        );
        retire(&env, child);
        env.teardown();
    }
}

#[test]
fn rt_sigqueueinfo_preserves_info_and_rejects_forged_codes_to_others() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let tgid = u64::from(env.tgid);
        let mut info = [0u8; 128];
        info[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // SI_QUEUE
        info[16..20].copy_from_slice(&1234u32.to_le_bytes());
        info[24..32].copy_from_slice(&0xfeed_u64.to_le_bytes()); // si_value
        write(&env, buf, &info);
        set_blocked(&mut env, SigSet::of(SIGUSR1));
        assert_eq!(
            call(&mut env, "rt_sigqueueinfo", a(&[tgid, SIGUSR1 as u64, buf])),
            SyscallOutcome::Return(0)
        );
        let (child, child_tgid) = spawn_child_process(&env);
        info[8..12].copy_from_slice(&0i32.to_le_bytes()); // SI_USER
        write(&env, buf, &info);
        assert_eq!(
            call(
                &mut env,
                "rt_sigqueueinfo",
                a(&[u64::from(child_tgid), SIGUSR1 as u64, buf])
            ),
            err(Errno::EPERM)
        );
        // Accept it back through rt_sigtimedwait and check the payload survived.
        let set = buf + 256;
        let out_info = buf + 512;
        write(&env, set, &SigSet::of(SIGUSR1).0.to_le_bytes());
        assert_eq!(
            call(&mut env, "rt_sigtimedwait", a(&[set, out_info, 0, 8])),
            SyscallOutcome::Return(SIGUSR1 as u64)
        );
        let got = read(&env, out_info, 128);
        assert_eq!(i32::from_le_bytes(got[0..4].try_into().unwrap()), SIGUSR1);
        assert_eq!(i32::from_le_bytes(got[8..12].try_into().unwrap()), -1);
        assert_eq!(u64::from_le_bytes(got[24..32].try_into().unwrap()), 0xfeed);
        retire(&env, child);
        env.teardown();
    }
}

#[test]
fn rt_sigpending_reports_only_blocked_pending_signals() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let tid = u64::from(env.tid);
        set_blocked(&mut env, SigSet::of(SIGUSR1));
        install_handler(&env, SIGUSR2, 0);
        call(&mut env, "tkill", a(&[tid, SIGUSR1 as u64]));
        call(&mut env, "tkill", a(&[tid, SIGUSR2 as u64]));
        write(&env, buf, &[0xAA; 16]);
        assert_eq!(
            call(&mut env, "rt_sigpending", a(&[buf, 8])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u64_at(&env, buf), SigSet::of(SIGUSR1).0);
        assert_eq!(
            read(&env, buf + 8, 8),
            vec![0xAA; 8],
            "writes exactly sigsetsize bytes"
        );
        assert_eq!(
            call(&mut env, "rt_sigpending", a(&[buf, 9])),
            err(Errno::EINVAL)
        );
        env.teardown();
    }
}

#[test]
fn rt_sigsuspend_restores_the_old_mask_only_after_the_handler() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let tid = u64::from(env.tid);
        install_handler(&env, SIGUSR1, SA_RESTART);
        let original = SigSet::of(SIGUSR1).union(SigSet::of(SIGUSR2));
        set_blocked(&mut env, original);
        call(&mut env, "tkill", a(&[tid, SIGUSR1 as u64]));
        // Suspend with only SIGUSR2 blocked: the pending SIGUSR1 ends the wait.
        write(&env, buf, &SigSet::of(SIGUSR2).0.to_le_bytes());
        assert_eq!(
            call(&mut env, "rt_sigsuspend", a(&[buf, 4])),
            err(Errno::EINVAL)
        );
        enter_syscall(&mut env, "rt_sigsuspend", buf);
        let pc = env.tasks.general_regs(env.owner_ref()).pc;
        let out = call(&mut env, "rt_sigsuspend", a(&[buf, 8]));
        assert_eq!(out, SyscallOutcome::Restart(RestartKind::NoHand));
        assert!(matches!(
            deliver(&mut env, Some(RestartKind::NoHand)),
            SignalDeliveryResult::DeliveredHandler { signo: SIGUSR1, .. }
        ));
        // In the handler: sigsuspend's mask plus the signal itself, never the old mask yet.
        assert_eq!(
            blocked(&env),
            SigSet::of(SIGUSR2).union(SigSet::of(SIGUSR1))
        );
        assert_eq!(
            env.tasks.private_state(env.owner_ref()).has_saved_sigmask,
            0
        );
        assert_eq!(rt_sigreturn(&mut env), SyscallOutcome::NoWriteReturn);
        assert_eq!(
            blocked(&env),
            original,
            "{arch:?}: old mask back after the handler"
        );
        let g = env.tasks.general_regs(env.owner_ref());
        assert_eq!(g.x[0], EINTR_RET, "{arch:?}: -EINTR even with SA_RESTART");
        assert_eq!(g.pc, pc);
        env.teardown();
    }
}

#[test]
fn rt_sigsuspend_cannot_block_sigkill_and_survives_stop_the_world() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        write(&env, buf, &u64::MAX.to_le_bytes());
        enter_syscall(&mut env, "rt_sigsuspend", buf);

        env.tasks.request_task_stop(env.task);
        let out = call(&mut env, "rt_sigsuspend", a(&[buf, 8]));
        assert_eq!(out, SyscallOutcome::Restart(RestartKind::StopTheWorld));
        assert_eq!(
            blocked(&env),
            SigSet::EMPTY,
            "{arch:?}: mask restored for the park"
        );
        env.tasks.clear_task_stop(env.task);
        restart_without_handler(&mut env, RestartKind::StopTheWorld);
        // Guest memory changes during the park must not be re-read on resume.
        write(&env, buf, &0u64.to_le_bytes());

        let tid = u64::from(env.tid);
        call(&mut env, "tkill", a(&[tid, SIGKILL as u64]));
        let out = call(&mut env, "rt_sigsuspend", a(&[buf, 8]));
        assert_eq!(out, SyscallOutcome::Restart(RestartKind::NoHand));
        assert_eq!(
            blocked(&env),
            SigSet(u64::MAX).without_uncatchable(),
            "{arch:?}: resumed with the persisted all-ones mask (minus KILL/STOP)"
        );
        assert!(matches!(
            deliver(&mut env, Some(RestartKind::NoHand)),
            SignalDeliveryResult::Terminated { signo: SIGKILL, .. }
        ));
        env.teardown();
    }
}

#[test]
fn rt_sigtimedwait_takes_pending_times_out_and_wakes_cross_thread() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let (set, info, ts) = (buf, buf + 64, buf + 256);
        let tid = u64::from(env.tid);
        set_blocked(&mut env, SigSet::of(SIGUSR1));
        write(&env, set, &SigSet::of(SIGUSR1).0.to_le_bytes());

        write_timespec(&env, ts, 0);
        assert_eq!(
            call(&mut env, "rt_sigtimedwait", a(&[set, info, ts, 8])),
            err(Errno::EAGAIN)
        );
        write_timespec(&env, ts, 20_000_000);
        let t0 = Instant::now();
        assert_eq!(
            call(&mut env, "rt_sigtimedwait", a(&[set, info, ts, 8])),
            err(Errno::EAGAIN)
        );
        assert!(t0.elapsed() >= Duration::from_millis(20));
        assert_eq!(
            call(&mut env, "rt_sigtimedwait", a(&[set, info, ts, 4])),
            err(Errno::EINVAL)
        );

        call(&mut env, "tkill", a(&[tid, SIGUSR1 as u64]));
        assert_eq!(
            call(&mut env, "rt_sigtimedwait", a(&[set, info, 0, 8])),
            SyscallOutcome::Return(SIGUSR1 as u64)
        );
        let got = read(&env, info, 16);
        assert_eq!(i32::from_le_bytes(got[8..12].try_into().unwrap()), SI_TKILL);
        assert_eq!(
            u32::from_le_bytes(got[0..4].try_into().unwrap()),
            SIGUSR1 as u32
        );
        assert!(
            !env.tasks
                .pending_signals(env.owner_ref(), &env.thread)
                .contains(SIGUSR1)
        );

        // Another thread sends the blocked signal while this one waits.
        let mut sender = spawn_thread(&env);
        std::thread::scope(|s| {
            let mm: &dyn GuestMm = &env.mm;
            let tasks: &TaskTables = &env.tasks;
            let as_handle = env.as_handle;
            let quiescence = Arc::clone(&env.quiescence);
            let sender = &mut sender;
            let main_task = env.task;
            s.spawn(move || {
                let mut thread = quiescence.register();
                wait_until("main waiting", || {
                    tasks.waiters().is_in_interruptible_wait(main_task)
                });
                with_peer_ctx(mm, tasks, as_handle, sender, &mut thread, |ctx| {
                    assert_eq!(
                        dispatch(ctx, "tkill", a(&[tid, SIGUSR1 as u64])),
                        SyscallOutcome::Return(0)
                    );
                });
            });
            assert_eq!(
                dispatch(&mut main_ctx!(env), "rt_sigtimedwait", a(&[set, 0, 0, 8])),
                SyscallOutcome::Return(SIGUSR1 as u64)
            );
        });
        assert_eq!(
            blocked(&env),
            SigSet::of(SIGUSR1),
            "{arch:?}: mask restored"
        );
        retire(&env, sender);
        env.teardown();
    }
}

/// Review of #290, blocking 1: a default-ignored signal (`SIGCHLD` at `SIG_DFL`)
/// sent while `rt_sigtimedwait` has it unblocked must be queued, not discarded,
/// through both the thread-directed and the process-directed send paths.
#[test]
fn rt_sigtimedwait_receives_default_ignored_signal_sent_while_waiting() {
    for arch in ARCHES {
        for process_directed in [false, true] {
            let mut env = new_env(arch);
            let buf = map_rw(&env, PAGE_U64);
            let (set, ts) = (buf, buf + 64);
            let (tid, tgid) = (u64::from(env.tid), u64::from(env.tgid));
            set_blocked(&mut env, SigSet::of(SIGCHLD));
            write(&env, set, &SigSet::of(SIGCHLD).0.to_le_bytes());
            write_timespec(&env, ts, 5_000_000_000);
            let mut sender = spawn_thread(&env);
            std::thread::scope(|s| {
                let mm: &dyn GuestMm = &env.mm;
                let tasks: &TaskTables = &env.tasks;
                let as_handle = env.as_handle;
                let quiescence = Arc::clone(&env.quiescence);
                let sender = &mut sender;
                let main_task = env.task;
                s.spawn(move || {
                    let mut thread = quiescence.register();
                    wait_until("main waiting", || {
                        tasks.waiters().is_in_interruptible_wait(main_task)
                    });
                    with_peer_ctx(mm, tasks, as_handle, sender, &mut thread, |ctx| {
                        let out = if process_directed {
                            dispatch(ctx, "kill", a(&[tgid, SIGCHLD as u64]))
                        } else {
                            dispatch(ctx, "tkill", a(&[tid, SIGCHLD as u64]))
                        };
                        assert_eq!(out, SyscallOutcome::Return(0));
                    });
                });
                let t0 = Instant::now();
                assert_eq!(
                    dispatch(&mut main_ctx!(env), "rt_sigtimedwait", a(&[set, 0, ts, 8])),
                    SyscallOutcome::Return(SIGCHLD as u64),
                    "{arch:?} process_directed={process_directed}"
                );
                assert!(
                    t0.elapsed() < Duration::from_secs(4),
                    "woken, not timed out"
                );
            });
            assert_eq!(blocked(&env), SigSet::of(SIGCHLD));
            // Once the wait is over an unblocked default-ignored signal is dropped again.
            set_blocked(&mut env, SigSet::EMPTY);
            assert_eq!(
                call(&mut env, "tkill", a(&[tid, SIGCHLD as u64])),
                SyscallOutcome::Return(0)
            );
            assert!(
                !env.tasks
                    .pending_signals(env.owner_ref(), &env.thread)
                    .contains(SIGCHLD)
            );
            retire(&env, sender);
            env.teardown();
        }
    }
}

#[test]
fn pause_waits_for_a_signal_on_x86_64() {
    let mut env = new_env(ArchKind::X86_64);
    install_handler(&env, SIGUSR1, SA_RESTART);
    let tid = u64::from(env.tid);
    call(&mut env, "tkill", a(&[tid, SIGUSR1 as u64]));
    enter_syscall(&mut env, "pause", 0);
    assert_eq!(
        call(&mut env, "pause", [0; 6]),
        SyscallOutcome::Restart(RestartKind::NoHand)
    );
    assert!(matches!(
        deliver(&mut env, Some(RestartKind::NoHand)),
        SignalDeliveryResult::DeliveredHandler { .. }
    ));
    assert_eq!(rt_sigreturn(&mut env), SyscallOutcome::NoWriteReturn);
    assert_eq!(ret_reg(&env), EINTR_RET);
    env.teardown();
}

// ============================================================================
// clock_nanosleep / time
// ============================================================================

#[test]
fn clock_nanosleep_relative_absolute_and_clock_validation() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let (req, rem) = (buf, buf + 32);
        write_timespec(&env, req, 20_000_000);
        let t0 = Instant::now();
        assert_eq!(
            call(
                &mut env,
                "clock_nanosleep",
                a(&[CLOCK_MONOTONIC as u64, 0, req, rem])
            ),
            SyscallOutcome::Return(0)
        );
        assert!(t0.elapsed() >= Duration::from_millis(20));

        let now = clock_now(&mut env, CLOCK_REALTIME, buf + 64);
        write_timespec(&env, req, now + 20_000_000);
        let t0 = Instant::now();
        assert_eq!(
            call(
                &mut env,
                "clock_nanosleep",
                a(&[CLOCK_REALTIME as u64, 1, req, rem])
            ),
            SyscallOutcome::Return(0)
        );
        assert!(t0.elapsed() >= Duration::from_millis(15));
        write_timespec(&env, req, 1);
        assert_eq!(
            call(
                &mut env,
                "clock_nanosleep",
                a(&[CLOCK_MONOTONIC as u64, 1, req, rem])
            ),
            SyscallOutcome::Return(0),
            "absolute deadline in the past"
        );
        assert_eq!(
            call(
                &mut env,
                "clock_nanosleep",
                a(&[CLOCK_MONOTONIC_RAW as u64, 0, req, rem])
            ),
            err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            call(&mut env, "clock_nanosleep", a(&[3, 0, req, rem])),
            err(Errno::EINVAL),
            "CLOCK_THREAD_CPUTIME_ID"
        );
        env.teardown();
    }
}

#[test]
fn clock_nanosleep_signal_writes_rem_and_restart_keeps_deadline() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let (req, rem) = (buf, buf + 32);
        let tid = u64::from(env.tid);
        install_handler(&env, SIGUSR1, 0);

        // Relative: -> ERESTART_RESTARTBLOCK with `rem` filled in.
        write_timespec(&env, req, 150_000_000);
        write(&env, rem, &[0xAA; 16]);
        enter_syscall(&mut env, "clock_nanosleep", CLOCK_MONOTONIC as u64);
        let t0 = Instant::now();
        call(&mut env, "tkill", a(&[tid, SIGUSR1 as u64]));
        let args = a(&[CLOCK_MONOTONIC as u64, 0, req, rem]);
        assert_eq!(
            call(&mut env, "clock_nanosleep", args),
            SyscallOutcome::Restart(RestartKind::RestartBlock)
        );
        let left = timespec_nanos(&env, rem);
        assert!(
            left > 100_000_000 && left <= 150_000_000,
            "{arch:?}: rem {left}"
        );
        let owner = env.owner.as_ref().unwrap();
        assert!(
            env.tasks
                .dequeue_deliverable_signal(owner, &env.thread)
                .is_some()
        );
        restart_without_handler(&mut env, RestartKind::RestartBlock);
        std::thread::sleep(Duration::from_millis(60));
        write_timespec(&env, req, 5_000_000_000);
        assert_eq!(
            call(&mut env, "clock_nanosleep", args),
            SyscallOutcome::Return(0)
        );
        let total = t0.elapsed();
        assert!(total >= Duration::from_millis(150) && total < Duration::from_millis(1500));

        // Absolute: -> ERESTARTNOHAND, `rem` untouched; a handler turns it into -EINTR.
        let now = clock_now(&mut env, CLOCK_MONOTONIC, buf + 64);
        write_timespec(&env, req, now + 5_000_000_000);
        write(&env, rem, &[0xAA; 16]);
        call(&mut env, "tkill", a(&[tid, SIGUSR1 as u64]));
        assert_eq!(
            call(
                &mut env,
                "clock_nanosleep",
                a(&[CLOCK_MONOTONIC as u64, 1, req, rem])
            ),
            SyscallOutcome::Restart(RestartKind::NoHand)
        );
        assert_eq!(read(&env, rem, 16), vec![0xAA; 16]);
        assert!(matches!(
            deliver(&mut env, Some(RestartKind::NoHand)),
            SignalDeliveryResult::DeliveredHandler { .. }
        ));
        assert_eq!(rt_sigreturn(&mut env), SyscallOutcome::NoWriteReturn);
        assert_eq!(ret_reg(&env), EINTR_RET);
        env.teardown();
    }
}

#[test]
fn gettimeofday_and_time_track_the_realtime_clock() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        write(&env, buf, &[0xAA; 32]);
        assert_eq!(
            call(&mut env, "gettimeofday", a(&[buf, buf + 16])),
            SyscallOutcome::Return(0)
        );
        let (sec, usec) = (u64_at(&env, buf), u64_at(&env, buf + 8));
        assert!(usec < 1_000_000);
        assert_eq!(
            read(&env, buf + 16, 8),
            vec![0; 8],
            "struct timezone is UTC"
        );
        assert_eq!(read(&env, buf + 24, 8), vec![0xAA; 8]);
        let now = clock_now(&mut env, CLOCK_REALTIME, buf + 64) / 1_000_000_000;
        assert!(now.abs_diff(sec) <= 1);
        assert_eq!(
            call(&mut env, "gettimeofday", a(&[0, 0])),
            SyscallOutcome::Return(0)
        );
        env.teardown();
    }
    let mut env = new_env(ArchKind::X86_64);
    let buf = map_rw(&env, PAGE_U64);
    let SyscallOutcome::Return(t) = call(&mut env, "time", a(&[buf])) else {
        panic!("time failed");
    };
    assert_eq!(u64_at(&env, buf), t);
    env.teardown();
}

// ============================================================================
// Scheduling, randomness, system information
// ============================================================================

#[test]
fn sched_yield_affinity_and_getcpu() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        assert_eq!(
            call(&mut env, "sched_yield", [0; 6]),
            SyscallOutcome::Return(0)
        );
        write(&env, buf, &[0xAA; 16]);
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[0, 128, buf])),
            SyscallOutcome::Return(8)
        );
        assert_eq!(u64_at(&env, buf), 1);
        assert_eq!(read(&env, buf + 8, 8), vec![0xAA; 8]);
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[0, 4, buf])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[777_777, 8, buf])),
            err(Errno::ESRCH)
        );
        write(&env, buf, &0u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[0, 8, buf])),
            err(Errno::EINVAL)
        );
        write(&env, buf, &1u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[0, 8, buf])),
            SyscallOutcome::Return(0)
        );
        write(&env, buf, &[0xAA; 8]);
        assert_eq!(
            call(&mut env, "getcpu", a(&[buf, buf + 4, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!((u32_at(&env, buf), u32_at(&env, buf + 4)), (0, 0));
        env.teardown();
    }
}

#[test]
fn sched_getparam_and_sched_getscheduler() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let SyscallOutcome::Return(own_tid) = call(&mut env, "gettid", [0; 6]) else {
            panic!("gettid failed");
        };

        // sched_getparam: pid == 0 and own pid both write sched_priority = 0.
        write(&env, buf, &0x5555_5555u32.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_getparam", a(&[0, buf])),
            SyscallOutcome::Return(0),
            "{arch:?}: sched_getparam(0)"
        );
        assert_eq!(u32_at(&env, buf), 0);

        write(&env, buf, &0xAAAA_AAAAu32.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_getparam", a(&[own_tid, buf])),
            SyscallOutcome::Return(0),
            "{arch:?}: sched_getparam(own_tid)"
        );
        assert_eq!(u32_at(&env, buf), 0);

        // sched_getparam error cases: missing pid, negative pid, null param, bad ptr.
        assert_eq!(
            call(&mut env, "sched_getparam", a(&[777_777, buf])),
            err(Errno::ESRCH),
            "{arch:?}: sched_getparam missing pid"
        );
        assert_eq!(
            call(&mut env, "sched_getparam", a(&[(-1i32) as u32 as u64, buf])),
            err(Errno::EINVAL),
            "{arch:?}: sched_getparam negative pid"
        );
        assert_eq!(
            call(&mut env, "sched_getparam", a(&[0, 0])),
            err(Errno::EINVAL),
            "{arch:?}: sched_getparam null param"
        );
        assert_eq!(
            call(&mut env, "sched_getparam", a(&[0, 0x10])),
            err(Errno::EFAULT),
            "{arch:?}: sched_getparam bad ptr"
        );

        // sched_getscheduler: pid == 0 and own pid return SCHED_OTHER (0).
        assert_eq!(
            call(&mut env, "sched_getscheduler", a(&[0])),
            SyscallOutcome::Return(0),
            "{arch:?}: sched_getscheduler(0)"
        );
        assert_eq!(
            call(&mut env, "sched_getscheduler", a(&[own_tid])),
            SyscallOutcome::Return(0),
            "{arch:?}: sched_getscheduler(own_tid)"
        );
        assert_eq!(
            call(&mut env, "sched_getscheduler", a(&[777_777])),
            err(Errno::ESRCH),
            "{arch:?}: sched_getscheduler missing pid"
        );
        assert_eq!(
            call(&mut env, "sched_getscheduler", a(&[(-1i32) as u32 as u64])),
            err(Errno::EINVAL),
            "{arch:?}: sched_getscheduler negative pid"
        );

        env.teardown();
    }
}

#[test]
fn getrandom_fills_the_buffer_and_validates_flags() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, 4 * PAGE_U64);
        let len = 3 * PAGE_U64 + 100;
        write(&env, buf, &vec![0xAA; len as usize + 8]);
        assert_eq!(
            call(&mut env, "getrandom", a(&[buf, len, 0])),
            SyscallOutcome::Return(len)
        );
        let filled = read(&env, buf, len as usize + 8);
        assert!(
            filled[..len as usize].chunks(64).all(|c| c != [0xAA; 64]),
            "every chunk written"
        );
        assert_eq!(filled[len as usize..], [0xAA; 8], "nothing past len");
        assert_eq!(
            call(&mut env, "getrandom", a(&[buf, 64, 1])),
            SyscallOutcome::Return(64)
        );
        assert_eq!(
            call(&mut env, "getrandom", a(&[buf, 8, 8])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "getrandom", a(&[buf, 8, 6])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "getrandom", a(&[0x10, 8, 0])),
            err(Errno::EFAULT)
        );
        env.teardown();
    }
}

#[test]
fn uname_fills_exactly_390_bytes_of_utsname() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        write(&env, buf, &[0xAA; 400]);
        assert_eq!(
            call(&mut env, "uname", a(&[buf])),
            SyscallOutcome::Return(0)
        );
        let raw = read(&env, buf, 400);
        let field = |i: usize| {
            let f = &raw[i * 65..(i + 1) * 65];
            let end = f.iter().position(|&b| b == 0).unwrap();
            assert!(f[end..].iter().all(|&b| b == 0), "NUL padded");
            String::from_utf8(f[..end].to_vec()).unwrap()
        };
        assert_eq!(field(0), "Linux");
        assert!(field(2).starts_with("6."));
        let machine = match arch {
            ArchKind::Arm64 => "aarch64",
            ArchKind::X86_64 => "x86_64",
        };
        assert_eq!(field(4), machine);
        assert_eq!(raw[390..], [0xAA; 10], "struct utsname is 390 bytes");
        assert_eq!(call(&mut env, "uname", a(&[0x10])), err(Errno::EFAULT));
        env.teardown();
    }
}

#[test]
fn sysinfo_fills_exactly_112_bytes() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        write(&env, buf, &[0xAA; 128]);
        assert_eq!(
            call(&mut env, "sysinfo", a(&[buf])),
            SyscallOutcome::Return(0)
        );
        let raw = read(&env, buf, 128);
        let ulong = |off: usize| u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        assert!(ulong(32) > 0, "totalram");
        assert!(ulong(40) <= ulong(32), "freeram <= totalram");
        assert!(u16::from_le_bytes([raw[80], raw[81]]) >= 1, "procs");
        assert_eq!(
            u32::from_le_bytes(raw[104..108].try_into().unwrap()),
            1,
            "mem_unit"
        );
        assert_eq!(raw[108..112], [0; 4], "tail padding");
        assert_eq!(raw[112..], [0xAA; 16], "struct sysinfo is 112 bytes");
        env.teardown();
    }
}

// ============================================================================
// Resource limits and accounting
// ============================================================================

#[test]
fn prlimit_getrlimit_setrlimit_round_trip_and_inherit() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let nofile = u64::from(RLIMIT_NOFILE);
        write(&env, buf, &[0xAA; 32]);
        assert_eq!(
            call(&mut env, "prlimit64", a(&[0, nofile, 0, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!((u64_at(&env, buf), u64_at(&env, buf + 8)), (1024, 4096));
        assert_eq!(
            read(&env, buf + 16, 16),
            vec![0xAA; 16],
            "struct rlimit is 16 bytes"
        );

        let new = buf + 64;
        write(
            &env,
            new,
            &[64u64.to_le_bytes(), 128u64.to_le_bytes()].concat(),
        );
        assert_eq!(
            call(&mut env, "prlimit64", a(&[0, nofile, new, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u64_at(&env, buf), 1024, "old value returned");
        assert_eq!(
            call(&mut env, "getrlimit", a(&[nofile, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!((u64_at(&env, buf), u64_at(&env, buf + 8)), (64, 128));

        write(
            &env,
            new,
            &[9u64.to_le_bytes(), 8u64.to_le_bytes()].concat(),
        );
        assert_eq!(
            call(&mut env, "setrlimit", a(&[nofile, new])),
            err(Errno::EINVAL),
            "cur > max"
        );
        assert_eq!(
            call(&mut env, "getrlimit", a(&[16, buf])),
            err(Errno::EINVAL)
        );
        write(
            &env,
            new,
            &[(1u64 << 21).to_le_bytes(), (1u64 << 21).to_le_bytes()].concat(),
        );
        assert_eq!(
            call(&mut env, "setrlimit", a(&[nofile, new])),
            err(Errno::EPERM),
            "> nr_open"
        );

        let stack = u64::from(RLIMIT_STACK);
        write(
            &env,
            new,
            &[(1u64 << 20).to_le_bytes(), u64::MAX.to_le_bytes()].concat(),
        );
        assert_eq!(
            call(&mut env, "setrlimit", a(&[stack, new])),
            SyscallOutcome::Return(0)
        );
        let (child, child_tgid) = spawn_child_process(&env);
        assert_eq!(
            env.tasks.rlimit(child.tg, RLIMIT_STACK).unwrap(),
            RLimit {
                cur: 1 << 20,
                max: u64::MAX
            },
            "{arch:?}: children inherit limits"
        );
        assert_eq!(
            call(
                &mut env,
                "prlimit64",
                a(&[u64::from(child_tgid), nofile, 0, buf])
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u64_at(&env, buf), 64);
        assert_eq!(
            call(&mut env, "prlimit64", a(&[606_060, nofile, 0, buf])),
            err(Errno::ESRCH)
        );
        retire(&env, child);
        env.teardown();
    }
}

#[test]
fn getrusage_and_times_layouts() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        write(&env, buf, &[0xAA; 160]);
        for who in [0u64, u64::MAX, 1] {
            assert_eq!(
                call(&mut env, "getrusage", a(&[who, buf])),
                SyscallOutcome::Return(0)
            );
        }
        let raw = read(&env, buf, 160);
        assert_eq!(raw[..144], [0; 144]);
        assert_eq!(raw[144..], [0xAA; 16], "struct rusage is 144 bytes");
        assert_eq!(
            call(&mut env, "getrusage", a(&[2, buf])),
            err(Errno::EINVAL)
        );

        write(&env, buf, &[0xAA; 48]);
        assert!(matches!(
            call(&mut env, "times", a(&[buf])),
            SyscallOutcome::Return(_)
        ));
        let raw = read(&env, buf, 48);
        assert_eq!(raw[..32], [0; 32]);
        assert_eq!(raw[32..], [0xAA; 16], "struct tms is 32 bytes");
        assert!(matches!(
            call(&mut env, "times", a(&[0])),
            SyscallOutcome::Return(_)
        ));
        env.teardown();
    }
}

// ============================================================================
// prctl
// ============================================================================

#[test]
fn prctl_name_pdeathsig_dumpable_subreaper_and_unknown() {
    const PR_SET_PDEATHSIG: u64 = 1;
    const PR_GET_PDEATHSIG: u64 = 2;
    const PR_GET_DUMPABLE: u64 = 3;
    const PR_SET_DUMPABLE: u64 = 4;
    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    const PR_SET_CHILD_SUBREAPER: u64 = 36;
    const PR_GET_CHILD_SUBREAPER: u64 = 37;
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        write(&env, buf, b"a-rather-long-thread-name\0");
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_NAME, buf])),
            SyscallOutcome::Return(0)
        );
        write(&env, buf + 64, &[0xAA; 24]);
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_NAME, buf + 64])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(read(&env, buf + 64, 16), b"a-rather-long-t\0");
        assert_eq!(read(&env, buf + 80, 8), vec![0xAA; 8]);
        assert_eq!(&env.tasks.comm(env.task)[..15], b"a-rather-long-t");

        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_PDEATHSIG, 65])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_PDEATHSIG, 9])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_PDEATHSIG, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u32_at(&env, buf), 9);

        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_DUMPABLE])),
            SyscallOutcome::Return(1)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_DUMPABLE, 2])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_DUMPABLE, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_DUMPABLE])),
            SyscallOutcome::Return(0)
        );

        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_CHILD_SUBREAPER, 1])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_CHILD_SUBREAPER, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u32_at(&env, buf), 1);

        assert_eq!(call(&mut env, "prctl", a(&[0x7fff])), err(Errno::EINVAL));
        env.teardown();
    }
}

// ============================================================================
// Process groups and sessions
// ============================================================================

#[test]
fn process_group_and_session_queries_and_updates() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let tgid = u64::from(env.tgid);
        assert_eq!(
            call(&mut env, "getpgid", a(&[0])),
            SyscallOutcome::Return(tgid)
        );
        assert_eq!(
            call(&mut env, "getsid", a(&[0])),
            SyscallOutcome::Return(tgid)
        );
        assert_eq!(
            call(&mut env, "getpgid", a(&[tgid])),
            SyscallOutcome::Return(tgid)
        );
        assert_eq!(call(&mut env, "getpgid", a(&[515_151])), err(Errno::ESRCH));
        assert_eq!(
            call(&mut env, "setsid", [0; 6]),
            err(Errno::EPERM),
            "already a group leader"
        );

        let (mut child, child_tgid) = spawn_child_process(&env);
        let ct = u64::from(child_tgid);
        assert_eq!(
            call(&mut env, "getpgid", a(&[ct])),
            SyscallOutcome::Return(tgid),
            "inherited"
        );
        assert_eq!(
            call(&mut env, "setpgid", a(&[ct, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getpgid", a(&[ct])),
            SyscallOutcome::Return(ct)
        );
        assert_eq!(
            call(&mut env, "setpgid", a(&[ct, tgid])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "setpgid", a(&[ct, 4_040_404])),
            err(Errno::EPERM)
        );
        assert_eq!(
            call(&mut env, "setpgid", a(&[ct, u64::MAX])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "setpgid", a(&[0, 0])),
            err(Errno::EPERM),
            "session leader"
        );

        let mut thread = env.quiescence.register();
        let sid = with_peer_ctx(
            &env.mm,
            &env.tasks,
            env.as_handle,
            &mut child,
            &mut thread,
            |ctx| dispatch(ctx, "setsid", [0; 6]),
        );
        assert_eq!(sid, SyscallOutcome::Return(ct));
        assert_eq!(
            call(&mut env, "getsid", a(&[ct])),
            SyscallOutcome::Return(ct)
        );
        assert_eq!(
            call(&mut env, "setpgid", a(&[ct, 0])),
            err(Errno::EPERM),
            "child leads a session"
        );
        if arch == ArchKind::X86_64 {
            assert_eq!(
                call(&mut env, "getpgrp", [0; 6]),
                SyscallOutcome::Return(tgid)
            );
        }
        drop(thread);
        retire(&env, child);
        env.teardown();
    }
}

// ============================================================================
// Identity, rseq, membarrier
// ============================================================================

#[test]
fn task_credentials_and_groups() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let keep = u64::from(u32::MAX);

        // Initial task starts as root with empty supplementary groups.
        for name in ["getuid", "geteuid", "getgid", "getegid"] {
            assert_eq!(call(&mut env, name, a(&[])), SyscallOutcome::Return(0));
        }
        for name in ["getresuid", "getresgid"] {
            write(&env, buf, &[0xFF; 16]);
            assert_eq!(
                call(&mut env, name, a(&[buf, buf + 4, buf + 8])),
                SyscallOutcome::Return(0)
            );
            assert_eq!(
                read(&env, buf, 16),
                [[0u8; 12].as_slice(), &[0xFF; 4]].concat()
            );
            assert_eq!(
                call(&mut env, name, a(&[buf, 0x10, buf])),
                err(Errno::EFAULT)
            );
        }

        // Invalid u32::MAX to setuid/setgid returns EINVAL.
        for name in ["setuid", "setgid"] {
            assert_eq!(call(&mut env, name, a(&[0])), SyscallOutcome::Return(0));
            assert_eq!(
                call(&mut env, name, a(&[keep])),
                err(Errno::EINVAL),
                "{name}"
            );
        }

        // Privileged setgroups / getgroups round-trip.
        assert_eq!(
            call(&mut env, "getgroups", a(&[0, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getgroups", a(&[u64::MAX, 0])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "setgroups", a(&[0, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "setgroups", a(&[1, 0x10])),
            err(Errno::EFAULT)
        );
        assert_eq!(
            call(&mut env, "setgroups", a(&[70_000, buf])),
            err(Errno::EINVAL)
        );
        write(
            &env,
            buf,
            &[10u32.to_le_bytes(), 20u32.to_le_bytes()].concat(),
        );
        assert_eq!(
            call(&mut env, "setgroups", a(&[2, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getgroups", a(&[0, 0])),
            SyscallOutcome::Return(2)
        );
        assert_eq!(
            call(&mut env, "getgroups", a(&[1, buf + 32])),
            err(Errno::EINVAL)
        );
        assert_eq!(
            call(&mut env, "getgroups", a(&[4, buf + 32])),
            SyscallOutcome::Return(2)
        );
        assert_eq!(
            read(&env, buf + 32, 8),
            [10u32.to_le_bytes(), 20u32.to_le_bytes()].concat()
        );

        // Privileged setresgid / setresuid drop privileges.
        assert_eq!(
            call(&mut env, "setresgid", a(&[2000, 2001, 2002])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getgid", a(&[])),
            SyscallOutcome::Return(2000)
        );
        assert_eq!(
            call(&mut env, "getegid", a(&[])),
            SyscallOutcome::Return(2001)
        );
        assert_eq!(
            call(&mut env, "setgid", a(&[3000])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getgid", a(&[])),
            SyscallOutcome::Return(3000)
        );
        assert_eq!(
            call(&mut env, "getegid", a(&[])),
            SyscallOutcome::Return(3000)
        );

        // Drop UID to 1000 via setuid; afterwards regaining root or setting arbitrary IDs is EPERM.
        assert_eq!(
            call(&mut env, "setuid", a(&[1000])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "getuid", a(&[])),
            SyscallOutcome::Return(1000)
        );
        assert_eq!(
            call(&mut env, "geteuid", a(&[])),
            SyscallOutcome::Return(1000)
        );
        assert_eq!(call(&mut env, "setuid", a(&[0])), err(Errno::EPERM));
        assert_eq!(call(&mut env, "setgid", a(&[0])), err(Errno::EPERM));
        assert_eq!(
            call(&mut env, "setresuid", a(&[0, keep, keep])),
            err(Errno::EPERM)
        );
        assert_eq!(
            call(&mut env, "setresgid", a(&[keep, 0, keep])),
            err(Errno::EPERM)
        );
        assert_eq!(call(&mut env, "setgroups", a(&[0, 0])), err(Errno::EPERM));
        // Unprivileged task may still keep its own IDs via setuid/setgid/setresuid/setresgid.
        assert_eq!(
            call(&mut env, "setuid", a(&[1000])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "setgid", a(&[3000])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "setresuid", a(&[keep, 1000, keep])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "setresgid", a(&[keep, 3000, keep])),
            SyscallOutcome::Return(0)
        );

        assert_eq!(
            call(&mut env, "rseq", a(&[buf, 32, 0, 0])),
            err(Errno::ENOSYS)
        );
        assert_eq!(
            call(&mut env, "membarrier", a(&[0, 0, 0])),
            err(Errno::ENOSYS)
        );
        env.teardown();
    }
}

/// gVisor `MMapTest.{MapLocked,NoReserve,MprotectHugeLength}`, `MMapNoFixtureTest.Map32Bit`;
/// Linux `do_mmap` flag rules.
#[test]
fn mmap_flags_follow_linux_do_mmap() {
    const MAP_SHARED: u64 = 0x01;
    const MAP_SHARED_VALIDATE: u64 = 0x03;
    const MAP_32BIT: u64 = 0x40;
    const MAP_GROWSDOWN: u64 = 0x100;
    const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
    let private = u64::from(MAP_PRIVATE | MAP_ANONYMOUS);
    let rw = u64::from(PROT_READ | PROT_WRITE);
    for arch in ARCHES {
        let mut env = new_env(arch);
        let mmap = |env: &mut Env, addr: u64, len: u64, flags: u64, off: u64| {
            call(env, "mmap", a(&[addr, len, rw, flags, u64::MAX, off]))
        };
        for (flags, what) in [
            (0x2000, "MAP_LOCKED"),
            (0x4000, "MAP_NORESERVE"),
            (0x8000, "MAP_POPULATE"),
            (0x1_0000, "MAP_NONBLOCK"),
            (0x0800 | 0x1000, "MAP_DENYWRITE | MAP_EXECUTABLE"),
            (0x80, "an unknown flag"),
            (MAP_GROWSDOWN, "MAP_GROWSDOWN"),
        ] {
            let SyscallOutcome::Return(va) = mmap(&mut env, 0, PAGE_U64, private | flags, 0) else {
                panic!("{arch:?} {what} refused");
            };
            assert_eq!(
                call(&mut env, "munmap", a(&[va, PAGE_U64])),
                SyscallOutcome::Return(0)
            );
        }
        let anon = u64::from(MAP_ANONYMOUS);
        let SyscallOutcome::Return(va) = mmap(&mut env, 0, PAGE_U64, MAP_SHARED | anon, 0) else {
            panic!("{arch:?} shared anonymous mapping refused");
        };
        assert_eq!(
            mmap(&mut env, va, PAGE_U64, private | MAP_FIXED_NOREPLACE, 0),
            err(Errno::EEXIST)
        );
        assert_eq!(
            call(&mut env, "munmap", a(&[va, PAGE_U64])),
            SyscallOutcome::Return(0)
        );
        // gVisor `MMapTest.PrivateAndShared`: `MAP_SHARED_VALIDATE` is no anonymous map type.
        for flags in [
            MAP_SHARED_VALIDATE | anon,
            MAP_SHARED_VALIDATE | anon | 0x2000,
            anon,
            MAP_SHARED | anon | MAP_GROWSDOWN,
        ] {
            assert_eq!(
                mmap(&mut env, 0, PAGE_U64, flags, 0),
                err(Errno::EINVAL),
                "{arch:?} flags {flags:#x}"
            );
        }

        let SyscallOutcome::Return(va) = mmap(&mut env, 0, PAGE_U64, private | MAP_32BIT, 0) else {
            panic!("{arch:?} MAP_32BIT refused");
        };
        if arch == ArchKind::X86_64 {
            assert!(
                va + PAGE_U64 <= 1 << 31,
                "MAP_32BIT maps below 2 GiB: {va:#x}"
            );
        }
        assert_eq!(
            call(
                &mut env,
                "mprotect",
                a(&[va, u64::MAX, u64::from(PROT_READ)])
            ),
            err(Errno::ENOMEM)
        );
        assert_eq!(
            call(&mut env, "munmap", a(&[va, PAGE_U64])),
            SyscallOutcome::Return(0)
        );
        env.teardown();
    }
}

/// gVisor `MMapTest.{NoExceedLimitData,ExceedLimitData,ExceedLimitDataPrlimit}`; Linux
/// `check_data_rlimit` (brk) and `may_expand_vm` (private writable mappings).
#[test]
fn rlimit_data_limits_brk_and_private_writable_mmap() {
    const RLIMIT_DATA: u64 = 2;
    const MAP_SHARED: u64 = 0x01;
    const MAP_STACK: u64 = 0x2_0000;
    let private = u64::from(MAP_PRIVATE | MAP_ANONYMOUS);
    let (r, rw) = (u64::from(PROT_READ), u64::from(PROT_READ | PROT_WRITE));
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);
        let set_limit = |env: &mut Env, cur: u64| {
            write(
                env,
                buf,
                &[cur.to_le_bytes(), u64::MAX.to_le_bytes()].concat(),
            );
            assert_eq!(
                call(env, "prlimit64", a(&[0, RLIMIT_DATA, buf, 0])),
                SyscallOutcome::Return(0)
            );
        };
        let mmap = |env: &mut Env, prot: u64, flags: u64| {
            call(env, "mmap", a(&[0, PAGE_U64, prot, flags, u64::MAX, 0]))
        };
        let start = 0x1000_0000;
        env.mm.init_brk(env.as_handle, start).unwrap();
        assert_eq!(
            ret_of(call(&mut env, "brk", a(&[start + 8192]))),
            start + 8192
        );

        set_limit(&mut env, 0);
        assert_eq!(
            ret_of(call(&mut env, "brk", a(&[start + 16384]))),
            start + 8192,
            "brk past RLIMIT_DATA leaves the break"
        );
        assert_eq!(mmap(&mut env, rw, private), err(Errno::ENOMEM));
        for (prot, flags) in [
            (r, private),
            (rw, MAP_SHARED | u64::from(MAP_ANONYMOUS)),
            (rw, private | MAP_STACK),
        ] {
            assert!(
                matches!(mmap(&mut env, prot, flags), SyscallOutcome::Return(_)),
                "{arch:?} prot {prot:#x} flags {flags:#x} is not data"
            );
        }

        let data = env.mm.data_vm(env.as_handle).unwrap();
        set_limit(&mut env, data + PAGE_U64);
        assert!(matches!(
            mmap(&mut env, rw, private),
            SyscallOutcome::Return(_)
        ));
        assert_eq!(mmap(&mut env, rw, private), err(Errno::ENOMEM));

        set_limit(&mut env, u64::MAX);
        assert!(matches!(
            mmap(&mut env, rw, private),
            SyscallOutcome::Return(_)
        ));
        env.teardown();
    }
}

fn ret_of(o: SyscallOutcome) -> u64 {
    match o {
        SyscallOutcome::Return(v) => v,
        other => panic!("expected a return value, got {other:?}"),
    }
}

#[test]
fn prctl_pdeathsig_validation_clearing_and_parent_exit_delivery() {
    const PR_SET_PDEATHSIG: u64 = 1;
    const PR_GET_PDEATHSIG: u64 = 2;
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);

        // Out-of-range signal numbers (including high-32-bit values) are rejected.
        for bad in [65u64, u64::MAX, (1u64 << 32) | 9] {
            assert_eq!(
                call(&mut env, "prctl", a(&[PR_SET_PDEATHSIG, bad])),
                err(Errno::EINVAL)
            );
        }
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_PDEATHSIG, 0])),
            err(Errno::EFAULT)
        );

        // Set, read back, and clear with 0.
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_PDEATHSIG, SIGUSR1 as u64])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_PDEATHSIG, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u32_at(&env, buf), SIGUSR1 as u32);
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_SET_PDEATHSIG, 0])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            call(&mut env, "prctl", a(&[PR_GET_PDEATHSIG, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(u32_at(&env, buf), 0);

        // Fork child, configure pdeathsig on child via prctl, then exit parent -> child gets signal.
        let parent = env
            .tasks
            .fork_process(
                env.owner.as_ref().unwrap(),
                rvisor_kernel_task::ForkOptions::default(),
                &env.thread,
            )
            .unwrap();
        let mut child = env
            .tasks
            .fork_process(
                &parent.owner,
                rvisor_kernel_task::ForkOptions::default(),
                &env.thread,
            )
            .unwrap();
        {
            let mut ctx = SyscallCtx {
                mm: &env.mm,
                tasks: &env.tasks,
                owner: &mut child.owner,
                thread_group: child.thread_group,
                address_space: env.as_handle,
                thread: &mut env.thread,
                deferred: &mut env.deferred,
                syscall_nr: 0,
                orig_arg0: 0,
                fp_restored: false,
                fp_xstate: None,
                vfs: None,
                fd_table: None,
                fs_ctx: None,
                net: None,
                kernel: None,
            };
            assert_eq!(
                dispatch(&mut ctx, "prctl", a(&[PR_SET_PDEATHSIG, SIGUSR2 as u64])),
                SyscallOutcome::Return(0)
            );
        }
        let exit_res = env.tasks.exit_task_with_status(
            parent.owner,
            rvisor_kernel_task::ExitStatus::Normal(0),
            &env.thread,
        );
        assert_eq!(exit_res.pdeathsig_signaled, vec![child.thread_group]);
        assert!(
            env.tasks
                .pending_signals(&child.owner, &env.thread)
                .contains(SIGUSR2)
        );

        env.tasks.exit_task(child.owner, 0, &env.thread);
        env.teardown();
    }
}

#[test]
fn sched_affinity_round_trip_errors_and_fork_inheritance() {
    for arch in ARCHES {
        let mut env = new_env(arch);
        let buf = map_rw(&env, PAGE_U64);

        // Default mask is online CPU 0 (0b1).
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[0, 8, buf])),
            SyscallOutcome::Return(8)
        );
        assert_eq!(u64_at(&env, buf), 1);

        // Empty intersection with online CPUs -> EINVAL.
        write(&env, buf, &0b10u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[0, 8, buf])),
            err(Errno::EINVAL)
        );
        // Missing / negative PID -> ESRCH.
        write(&env, buf, &1u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[-1i64 as u64, 8, buf])),
            err(Errno::ESRCH)
        );
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[999_999, 8, buf])),
            err(Errno::ESRCH)
        );
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[-1i64 as u64, 8, buf])),
            err(Errno::ESRCH)
        );
        // Invalid user pointer -> EFAULT.
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[0, 8, 0])),
            err(Errno::EFAULT)
        );
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[0, 8, 0])),
            err(Errno::EFAULT)
        );

        // Setting a superset mask intersects with online CPUs and persists on the task.
        write(&env, buf, &0b111u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_setaffinity", a(&[0, 8, buf])),
            SyscallOutcome::Return(0)
        );
        assert_eq!(env.tasks.cpu_affinity(env.task), 1);
        write(&env, buf, &0u64.to_le_bytes());
        assert_eq!(
            call(&mut env, "sched_getaffinity", a(&[0, 8, buf])),
            SyscallOutcome::Return(8)
        );
        assert_eq!(u64_at(&env, buf), 1);

        // Forked child inherits affinity and can be queried/updated by TID.
        let child = env
            .tasks
            .fork_process(
                env.owner.as_ref().unwrap(),
                rvisor_kernel_task::ForkOptions::default(),
                &env.thread,
            )
            .unwrap();
        assert_eq!(env.tasks.cpu_affinity(child.task), 1);
        write(&env, buf, &0u64.to_le_bytes());
        assert_eq!(
            call(
                &mut env,
                "sched_getaffinity",
                a(&[u64::from(child.tid), 8, buf]),
            ),
            SyscallOutcome::Return(8)
        );
        assert_eq!(u64_at(&env, buf), 1);

        env.tasks.exit_task(child.owner, 0, &env.thread);
        env.teardown();
    }
}
