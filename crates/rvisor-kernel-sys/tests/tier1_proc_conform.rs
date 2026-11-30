#![forbid(unsafe_code)]

//! Dual-arch (`Arm64` + `X86_64`) regression tests for Tier 1 `vfs-proc`
//! conformance wave 2 (`exec_test`, `fork_test`, `wait_test`):
//! - `getpriority(2)` / `setpriority(2)` (including swapped ARM64/x86-64 numbers)
//! - `prctl(PR_SET_NO_NEW_PRIVS / PR_GET_NO_NEW_PRIVS)` + inheritance
//! - `setpgid(2)` returning `EACCES` after child `execve`
//! - `CLONE_PARENT` (reparenting to caller's parent, `EINVAL` for init / `exit_signal != 0`)
//! - `CLONE_CLEAR_SIGHAND` + `CAP_SYS_ADMIN` `EPERM` on `CLONE_NEW*` without `CLONE_NEWUSER`
//! - `ptrace(2)` (`PTRACE_TRACEME`, `PTRACE_ATTACH`, `PTRACE_SETOPTIONS`, `PTRACE_CONT`,
//!   `PTRACE_DETACH`, `PTRACE_O_TRACEEXEC`, `PTRACE_O_EXITKILL`, tracee `__WCLONE` wait)
//! - `SIGCHLD = SIG_IGN` / `SA_NOCLDWAIT` auto-reap without `RUSAGE_CHILDREN` accounting.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_NOCLDWAIT, SIG_DFL, SIG_IGN, SIGCHLD, SIGKILL, SIGSTOP, SIGTRAP, SIGUSR1,
    SIGUSR2, SigSet,
};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_sys::process::{
    CLONE_CLEAR_SIGHAND, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID, CLONE_NEWUTS,
    CLONE_PARENT, CLONE_SIGHAND, CLONE_VM, Kernel, KernelConfig, NewTask, TaskSpawner,
};
use rvisor_kernel_sys::{
    GuestMm, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{
    CAP_FULL_SET, CAP_SYS_ADMIN, CAP_SYS_NICE, CapSets, ExitStatus, ForkOptions, PTRACE_EVENT_EXEC,
    PTRACE_O_EXITKILL, PTRACE_O_TRACEEXEC, SpawnedTask, TaskHandleSet, TaskTables,
    ThreadCloneOptions, WCLONE, WNOHANG, wifstopped, wstopsig,
};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;

const PR_SET_NO_NEW_PRIVS: u64 = 38;
const PR_GET_NO_NEW_PRIVS: u64 = 39;

const PRIO_PROCESS: u64 = 0;
const PRIO_PGRP: u64 = 1;
const PRIO_USER: u64 = 2;

const PTRACE_TRACEME: u64 = 0;
const PTRACE_CONT: u64 = 7;
const PTRACE_KILL: u64 = 8;
const PTRACE_ATTACH: u64 = 16;
const PTRACE_DETACH: u64 = 17;
const PTRACE_SETOPTIONS: u64 = 0x4200;

struct TestPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl Platform for TestPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: match self.arch {
                ArchKind::Arm64 => rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
                ArchKind::X86_64 => rvisor_kernel_arch::x86_64::DEFAULT_FP_LAYOUT,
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

    fn new_vcpu(&self, _cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn map(
        &self,
        _space: SpaceId,
        _range: GuestRange,
        _source: MapSource,
        _prot: Prot,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _space: SpaceId, _range: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(
        &self,
        _space: SpaceId,
        _range: GuestRange,
        _prot: Prot,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(
        &self,
        _vcpu: VcpuId,
        _space: SpaceId,
        _regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, _out: &mut [u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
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

struct NoopSpawner;

impl TaskSpawner for NoopSpawner {
    fn spawn(&self, _kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        Err(task)
    }
}

fn syscall_nr(arch: ArchKind, name: &str) -> Option<usize> {
    let spec = sys::REGISTERED_SYSCALLS.iter().find(|s| s.name == name)?;
    match arch {
        ArchKind::Arm64 => spec.nr_arm64,
        ArchKind::X86_64 => spec.nr_x86_64,
    }
}

struct Env {
    arch: ArchKind,
    mm: Arc<MmManager<TestPlatform>>,
    tasks: Arc<TaskTables>,
    kernel: Arc<Kernel>,
    thread: RegisteredThread,
    deferred: DeferredList,
    as_handle: Handle<AddressSpace>,
    scratch: u64,
    owner: PrivateOwner<Task>,
    tg: Handle<ThreadGroup>,
    _quiescence: Arc<QuiescenceDomain>,
}

impl Env {
    fn new(arch: ArchKind) -> Self {
        common::ensure_test_host();
        let q = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
        let platform = Arc::new(TestPlatform {
            arch,
            next_space: AtomicU64::new(1),
        });
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::new(ExtentPool::new()),
                Arc::clone(&platform),
                MmConfig::default(),
            )
            .unwrap(),
        );
        let kernel = Kernel::new(KernelConfig {
            platform,
            mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
            tasks: Arc::clone(&tasks),
            vfs: None,
            net: None,
            spawner: Arc::new(NoopSpawner),
            guest_cpu: rvisor_kernel_arch::CpuFeatures::default(),
        });
        let thread = q.register();
        let as_handle = mm.create_address_space(&thread).unwrap();
        let scratch = mm
            .mmap_anonymous_abi(&thread, as_handle, 0, 4 * PAGE, 1 | 2, 2 | 0x20)
            .unwrap();
        let init = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        Self {
            arch,
            mm,
            tasks,
            kernel,
            thread,
            deferred: DeferredList::new(),
            as_handle,
            scratch,
            owner: init.owner,
            tg: init.thread_group,
            _quiescence: q,
        }
    }

    fn call_as(
        &mut self,
        owner: &mut PrivateOwner<Task>,
        tg: Handle<ThreadGroup>,
        name: &str,
        args: [u64; 6],
    ) -> SyscallOutcome {
        let nr = syscall_nr(self.arch, name).expect(name);
        let mut ctx = SyscallCtx {
            mm: self.mm.as_ref(),
            tasks: self.tasks.as_ref(),
            owner,
            thread_group: tg,
            address_space: self.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: None,
            fd_table: None,
            fs_ctx: None,
            net: None,
            kernel: Some(&self.kernel),
        };
        let sa = SyscallArgs { args };
        let out = match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &sa),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &sa),
        };
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        out
    }

    fn call_init(&mut self, name: &str, args: [u64; 6]) -> SyscallOutcome {
        let nr = syscall_nr(self.arch, name).expect(name);
        let mut ctx = SyscallCtx {
            mm: self.mm.as_ref(),
            tasks: self.tasks.as_ref(),
            owner: &mut self.owner,
            thread_group: self.tg,
            address_space: self.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: None,
            fd_table: None,
            fs_ctx: None,
            net: None,
            kernel: Some(&self.kernel),
        };
        let sa = SyscallArgs { args };
        let out = match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &sa),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &sa),
        };
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        out
    }

    fn fork_from(&self, parent: &PrivateOwner<Task>, opts: ForkOptions) -> SpawnedTask {
        let mut opts = opts;
        opts.handles.address_space = self.as_handle;
        self.tasks
            .fork_process(parent, opts, &self.thread)
            .expect("fork_process")
    }

    fn read_i32(&self, addr: u64) -> i32 {
        let mut buf = [0u8; 4];
        self.mm.copy_in(self.as_handle, addr, &mut buf).unwrap();
        i32::from_le_bytes(buf)
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) {
        self.mm.copy_out(self.as_handle, addr, data).unwrap();
    }
}

#[test]
fn dual_arch_syscall_numbers_ptrace_and_priority() {
    assert_eq!(syscall_nr(ArchKind::Arm64, "ptrace"), Some(117));
    assert_eq!(syscall_nr(ArchKind::X86_64, "ptrace"), Some(101));
    // Note: getpriority and setpriority are swapped between asm-generic (arm64) and x86-64.
    assert_eq!(syscall_nr(ArchKind::Arm64, "setpriority"), Some(140));
    assert_eq!(syscall_nr(ArchKind::Arm64, "getpriority"), Some(141));
    assert_eq!(syscall_nr(ArchKind::X86_64, "getpriority"), Some(140));
    assert_eq!(syscall_nr(ArchKind::X86_64, "setpriority"), Some(141));
}

#[test]
fn dual_arch_getpriority_setpriority_and_fork_inheritance() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Default nice is 0 -> raw getpriority returns 20.
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(20)
        );
        // Set nice = 16 -> raw getpriority returns 4 (20 - 16).
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, 16, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(4)
        );
        // Clamping: -50 -> -20 (raw 40), +50 -> 19 (raw 1).
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, (-50i64) as u64, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(40)
        );
        assert_eq!(
            env.call_init("setpriority", [PRIO_PGRP, 0, 50, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_USER, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(1)
        );
        // Invalid which -> EINVAL; nonexistent pid -> ESRCH.
        assert_eq!(
            env.call_init("getpriority", [99, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 99999, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ESRCH)
        );

        // Inherited on fork and preserved across exec.
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, 11, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        let mut child = env.fork_from(&env.owner, ForkOptions::default());
        assert_eq!(
            env.call_as(
                &mut child.owner,
                child.thread_group,
                "getpriority",
                [PRIO_PROCESS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(9)
        );
        env.tasks.mark_did_exec(child.thread_group);
        assert_eq!(
            env.call_as(
                &mut child.owner,
                child.thread_group,
                "getpriority",
                [PRIO_PROCESS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(9)
        );
    }
}

#[test]
fn dual_arch_prctl_no_new_privs_and_inheritance() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        assert_eq!(
            env.call_init("prctl", [PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        // Bad arguments -> EINVAL.
        assert_eq!(
            env.call_init("prctl", [PR_SET_NO_NEW_PRIVS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call_init("prctl", [PR_SET_NO_NEW_PRIVS, 1, 1, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.call_init("prctl", [PR_GET_NO_NEW_PRIVS, 1, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Enable no_new_privs.
        assert_eq!(
            env.call_init("prctl", [PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("prctl", [PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(1)
        );

        // Inherited by forked child and cloned sibling thread.
        let mut child = env.fork_from(&env.owner, ForkOptions::default());
        assert_eq!(
            env.call_as(
                &mut child.owner,
                child.thread_group,
                "prctl",
                [PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(1)
        );
        let mut thread_child = env
            .tasks
            .clone_thread_with_options(&env.owner, ThreadCloneOptions::default(), &env.thread)
            .unwrap();
        assert_eq!(
            env.call_as(
                &mut thread_child.owner,
                thread_child.thread_group,
                "prctl",
                [PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(1)
        );
    }
}

#[test]
fn dual_arch_setpgid_eacces_after_exec() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let child = env.fork_from(&env.owner, ForkOptions::default());
        let cpid = u64::from(child.tid);

        // Before execve: parent can move child into its own pgrp.
        assert_eq!(
            env.call_init("setpgid", [cpid, cpid, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert!(!env.tasks.did_exec(child.thread_group));

        // After execve: parent moving child fails with EACCES.
        env.tasks.mark_did_exec(child.thread_group);
        assert!(env.tasks.did_exec(child.thread_group));
        assert_eq!(
            env.call_init("setpgid", [cpid, cpid, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EACCES)
        );
        assert_eq!(
            env.call_init("setpgid", [cpid, 1, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EACCES)
        );
    }
}

#[test]
fn dual_arch_clone_parent_and_init_rejection() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // PID 1 (init) has no parent -> CLONE_PARENT fails with InvalidArgument.
        let init_err = env.tasks.fork_process(
            &env.owner,
            ForkOptions {
                clone_parent: true,
                handles: TaskHandleSet {
                    address_space: env.as_handle,
                    ..TaskHandleSet::default()
                },
                ..ForkOptions::default()
            },
            &env.thread,
        );
        assert!(init_err.is_err());

        // clone3 with CLONE_PARENT + non-zero exit_signal -> EINVAL.
        let mut ca = [0u8; 64];
        ca[0..8].copy_from_slice(&CLONE_PARENT.to_le_bytes());
        ca[32..40].copy_from_slice(&(SIGCHLD as u64).to_le_bytes());
        env.write_bytes(env.scratch, &ca);
        assert_eq!(
            env.call_init("clone3", [env.scratch, 64, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        // Parent A (init) forks B; B forks C with CLONE_PARENT -> C's parent is A!
        let mut child_b = env.fork_from(&env.owner, ForkOptions::default());
        let child_c = env.fork_from(
            &child_b.owner,
            ForkOptions {
                clone_parent: true,
                ..ForkOptions::default()
            },
        );
        let c_pid = u64::from(child_c.tid);
        env.tasks
            .exit_task_with_status(child_c.owner, ExitStatus::Normal(0), &env.thread);

        // B cannot wait on C (ECHILD).
        assert_eq!(
            env.call_as(
                &mut child_b.owner,
                child_b.thread_group,
                "wait4",
                [c_pid, 0, u64::from(WNOHANG), 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::ECHILD)
        );
        // A (init) reaps C!
        let ws_addr = env.scratch + 64;
        assert_eq!(
            env.call_init("wait4", [c_pid, ws_addr, u64::from(WNOHANG), 0, 0, 0]),
            SyscallOutcome::Return(c_pid)
        );
        assert_eq!(env.read_i32(ws_addr), 0);
    }
}

#[test]
fn dual_arch_clone3_clear_sighand_and_cap_sys_admin() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Install a caught handler on SIGUSR1 and SIG_IGN on SIGUSR2.
        let caught = KernelSigAction {
            handler: 0x40_1000,
            flags: 0,
            restorer: 0,
            mask: SigSet::EMPTY,
        };
        let ignored = KernelSigAction {
            handler: SIG_IGN,
            flags: 0,
            restorer: 0,
            mask: SigSet::EMPTY,
        };
        env.tasks
            .sigaction(env.tg, SIGUSR1, Some(caught), &env.thread)
            .unwrap();
        env.tasks
            .sigaction(env.tg, SIGUSR2, Some(ignored), &env.thread)
            .unwrap();

        // Fork with clear_sighand: child gets SIG_DFL for SIGUSR1, preserves SIG_IGN for SIGUSR2,
        // and parent's handlers remain untouched.
        let child = env.fork_from(
            &env.owner,
            ForkOptions {
                clear_sighand: true,
                ..ForkOptions::default()
            },
        );
        let c_usr1 = env
            .tasks
            .sigaction(child.thread_group, SIGUSR1, None, &env.thread)
            .unwrap();
        let c_usr2 = env
            .tasks
            .sigaction(child.thread_group, SIGUSR2, None, &env.thread)
            .unwrap();
        let p_usr1 = env
            .tasks
            .sigaction(env.tg, SIGUSR1, None, &env.thread)
            .unwrap();
        assert_eq!(c_usr1.handler, SIG_DFL);
        assert_eq!(c_usr2.handler, SIG_IGN);
        assert_eq!(p_usr1.handler, 0x40_1000);

        // CLONE_CLEAR_SIGHAND | CLONE_SIGHAND -> EINVAL.
        let mut ca = [0u8; 64];
        ca[0..8].copy_from_slice(&(CLONE_CLEAR_SIGHAND | CLONE_SIGHAND | CLONE_VM).to_le_bytes());
        ca[32..40].copy_from_slice(&(SIGCHLD as u64).to_le_bytes());
        env.write_bytes(env.scratch, &ca);
        assert_eq!(
            env.call_init("clone3", [env.scratch, 64, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );

        // Drop CAP_SYS_ADMIN and verify CLONE_NEW* without CLONE_NEWUSER returns EPERM.
        let no_sys_admin = CAP_FULL_SET & !(1u64 << CAP_SYS_ADMIN);
        env.tasks
            .set_caps(
                env.owner.handle(),
                CapSets {
                    effective: no_sys_admin,
                    permitted: no_sys_admin,
                    inheritable: 0,
                    bounding: no_sys_admin,
                    ambient: 0,
                },
            )
            .unwrap();
        for flag in [
            CLONE_NEWNS,
            CLONE_NEWPID,
            CLONE_NEWNET,
            CLONE_NEWUTS,
            CLONE_NEWIPC,
        ] {
            let mut ca = [0u8; 64];
            ca[0..8].copy_from_slice(&flag.to_le_bytes());
            ca[32..40].copy_from_slice(&(SIGCHLD as u64).to_le_bytes());
            env.write_bytes(env.scratch, &ca);
            assert_eq!(
                env.call_init("clone3", [env.scratch, 64, 0, 0, 0, 0]),
                SyscallOutcome::Error(Errno::EPERM),
                "arch={arch:?} flag={flag:#x}"
            );
        }
    }
}

#[test]
fn dual_arch_ptrace_traceme_wclone_stop_exec_and_exitkill() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // 1. PTRACE_TRACEME + wait4(__WCLONE) on forked child (WaitTest.TraceeWALL).
        let mut child1 = env.fork_from(&env.owner, ForkOptions::default());
        let c1_pid = u64::from(child1.tid);
        assert_eq!(
            env.call_as(
                &mut child1.owner,
                child1.thread_group,
                "ptrace",
                [PTRACE_TRACEME, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        // Second PTRACE_TRACEME fails with EPERM.
        assert_eq!(
            env.call_as(
                &mut child1.owner,
                child1.thread_group,
                "ptrace",
                [PTRACE_TRACEME, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::EPERM)
        );
        env.tasks
            .exit_task_with_status(child1.owner, ExitStatus::Normal(0), &env.thread);
        let ws_addr = env.scratch;
        assert_eq!(
            env.call_init(
                "wait4",
                [c1_pid, ws_addr, u64::from(WCLONE | WNOHANG), 0, 0, 0]
            ),
            SyscallOutcome::Return(c1_pid)
        );
        assert_eq!(env.read_i32(ws_addr), 0);

        // 2. PTRACE_TRACEME + SIGSTOP + wait4(0) + PTRACE_SETOPTIONS + PTRACE_CONT + exec stop.
        let mut child2 = env.fork_from(&env.owner, ForkOptions::default());
        let c2_pid = u64::from(child2.tid);
        assert_eq!(
            env.call_as(
                &mut child2.owner,
                child2.thread_group,
                "ptrace",
                [PTRACE_TRACEME, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        env.tasks
            .enter_group_stop(child2.thread_group, SIGSTOP, false, &env.thread);
        // Wait with options = WNOHANG (no WUNTRACED!): tracee stop is still reported.
        assert_eq!(
            env.call_init("wait4", [c2_pid, ws_addr, u64::from(WNOHANG), 0, 0, 0]),
            SyscallOutcome::Return(c2_pid)
        );
        let ws = env.read_i32(ws_addr);
        assert!(wifstopped(ws));
        assert_eq!(wstopsig(ws), SIGSTOP);

        // Invalid ptrace option -> EINVAL.
        assert_eq!(
            env.call_init("ptrace", [PTRACE_SETOPTIONS, c2_pid, 0, 0x8000_0000, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // Valid options: PTRACE_O_EXITKILL | PTRACE_O_TRACEEXEC.
        let opts = u64::from(PTRACE_O_EXITKILL | PTRACE_O_TRACEEXEC);
        assert_eq!(
            env.call_init("ptrace", [PTRACE_SETOPTIONS, c2_pid, 0, opts, 0, 0]),
            SyscallOutcome::Return(0)
        );
        // PTRACE_CONT resumes child2.
        assert_eq!(
            env.call_init("ptrace", [PTRACE_CONT, c2_pid, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert!(!env.tasks.is_group_stopped(child2.thread_group));

        // Simulate execve ptrace stop -> SIGTRAP | (PTRACE_EVENT_EXEC << 8).
        assert_eq!(
            env.tasks.ptrace_prepare_exec_stop(child2.thread_group),
            Some(SIGTRAP)
        );
        env.tasks
            .enter_group_stop(child2.thread_group, SIGTRAP, false, &env.thread);
        assert_eq!(
            env.call_init("wait4", [c2_pid, ws_addr, u64::from(WNOHANG), 0, 0, 0]),
            SyscallOutcome::Return(c2_pid)
        );
        let ws_exec = env.read_i32(ws_addr);
        assert!(wifstopped(ws_exec));
        assert_eq!(wstopsig(ws_exec), SIGTRAP);
        assert_eq!((ws_exec >> 16) as u32, PTRACE_EVENT_EXEC);

        // PTRACE_DETACH detaches and resumes child2.
        assert_eq!(
            env.call_init("ptrace", [PTRACE_DETACH, c2_pid, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert!(!env.tasks.is_traced(child2.thread_group));
        assert!(!env.tasks.is_group_stopped(child2.thread_group));

        // 3. Sibling PTRACE_ATTACH + PTRACE_O_EXITKILL on tracer exit.
        let mut tracer = env.fork_from(&env.owner, ForkOptions::default());
        assert_eq!(
            env.call_as(
                &mut tracer.owner,
                tracer.thread_group,
                "ptrace",
                [PTRACE_ATTACH, c2_pid, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        env.tasks
            .enter_group_stop(child2.thread_group, SIGSTOP, false, &env.thread);
        assert_eq!(
            env.call_as(
                &mut tracer.owner,
                tracer.thread_group,
                "wait4",
                [c2_pid, ws_addr, u64::from(WNOHANG), 0, 0, 0]
            ),
            SyscallOutcome::Return(c2_pid)
        );
        assert_eq!(
            env.call_as(
                &mut tracer.owner,
                tracer.thread_group,
                "ptrace",
                [
                    PTRACE_SETOPTIONS,
                    c2_pid,
                    0,
                    u64::from(PTRACE_O_EXITKILL),
                    0,
                    0
                ]
            ),
            SyscallOutcome::Return(0)
        );
        // When tracer exits, child2 gets SIGKILL queued, is detached, and is
        // reported in `exitkill_signaled` so `finish_task` kicks its vCPUs.
        let exit_res =
            env.tasks
                .exit_task_with_status(tracer.owner, ExitStatus::Normal(0), &env.thread);
        assert_eq!(exit_res.exitkill_signaled, vec![child2.thread_group]);
        assert!(!env.tasks.is_traced(child2.thread_group));
        assert!(
            env.tasks
                .pending_signals(&child2.owner, &env.thread)
                .contains(SIGKILL)
        );
    }
}

#[test]
fn dual_arch_setpriority_cap_sys_nice_eacces() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // With CAP_SYS_NICE (default root): lowering nice (raising priority) succeeds.
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, (-5i64) as u64, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(25)
        );
        // Set nice to 5 before dropping CAP_SYS_NICE.
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, 5, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );

        // Drop CAP_SYS_NICE from effective caps.
        let no_sys_nice = CAP_FULL_SET & !(1u64 << CAP_SYS_NICE);
        env.tasks
            .set_caps(
                env.owner.handle(),
                CapSets {
                    effective: no_sys_nice,
                    permitted: no_sys_nice,
                    inheritable: 0,
                    bounding: no_sys_nice,
                    ambient: 0,
                },
            )
            .unwrap();

        // Lowering nice (raising priority) below 5 fails with EACCES across all `which` modes.
        for which in [PRIO_PROCESS, PRIO_PGRP, PRIO_USER] {
            assert_eq!(
                env.call_init("setpriority", [which, 0, 4, 0, 0, 0]),
                SyscallOutcome::Error(Errno::EACCES),
                "arch={arch:?} which={which}"
            );
            assert_eq!(
                env.call_init("setpriority", [which, 0, (-1i64) as u64, 0, 0, 0]),
                SyscallOutcome::Error(Errno::EACCES),
                "arch={arch:?} which={which}"
            );
        }
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(15)
        );

        // Raising nice (lowering priority) and keeping the same nice still succeed without CAP_SYS_NICE.
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, 10, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, 10, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(10)
        );
        // Trying to lower back to 9 fails with EACCES.
        assert_eq!(
            env.call_init("setpriority", [PRIO_PROCESS, 0, 9, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EACCES)
        );
    }
}

#[test]
fn dual_arch_ptrace_kill_requires_tracer_ownership() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Untraced target: PTRACE_KILL must fail with ESRCH and NOT queue SIGKILL.
        let untraced = env.fork_from(&env.owner, ForkOptions::default());
        let untraced_pid = u64::from(untraced.tid);
        assert_eq!(
            env.call_init("ptrace", [PTRACE_KILL, untraced_pid, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ESRCH)
        );
        assert!(
            !env.tasks
                .pending_signals(&untraced.owner, &env.thread)
                .contains(SIGKILL)
        );

        // Target traced by sibling `tracer`: non-tracer (init) gets ESRCH and does not kill;
        // actual `tracer` succeeds and queues SIGKILL.
        let tracee = env.fork_from(&env.owner, ForkOptions::default());
        let tracee_pid = u64::from(tracee.tid);
        let mut tracer = env.fork_from(&env.owner, ForkOptions::default());
        assert_eq!(
            env.call_as(
                &mut tracer.owner,
                tracer.thread_group,
                "ptrace",
                [PTRACE_ATTACH, tracee_pid, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        env.tasks
            .enter_group_stop(tracee.thread_group, SIGSTOP, false, &env.thread);

        assert_eq!(
            env.call_init("ptrace", [PTRACE_KILL, tracee_pid, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ESRCH)
        );
        assert!(
            !env.tasks
                .pending_signals(&tracee.owner, &env.thread)
                .contains(SIGKILL)
        );

        assert_eq!(
            env.call_as(
                &mut tracer.owner,
                tracer.thread_group,
                "ptrace",
                [PTRACE_KILL, tracee_pid, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        assert!(
            env.tasks
                .pending_signals(&tracee.owner, &env.thread)
                .contains(SIGKILL)
        );
    }
}

#[test]
fn dual_arch_sigchld_ign_auto_reap_no_rusage_children() {
    for arch in ARCHES {
        for (handler, flags, expect_sigchld) in [
            (SIG_IGN, 0, false),
            (SIG_DFL, SA_NOCLDWAIT, false),
            (0x40_2000, SA_NOCLDWAIT, true),
        ] {
            let mut env = Env::new(arch);
            let act = KernelSigAction {
                handler,
                flags,
                restorer: 0,
                mask: SigSet::EMPTY,
            };
            env.tasks
                .sigaction(env.tg, SIGCHLD, Some(act), &env.thread)
                .unwrap();

            let before = env.tasks.children_cpu_times(env.tg);
            let child = env.fork_from(&env.owner, ForkOptions::default());
            env.tasks.cpu_clock_start(child.task);
            env.tasks
                .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);

            // Child was auto-reaped -> wait4 returns ECHILD!
            assert_eq!(
                env.call_init("wait4", [(-1i64) as u64, 0, u64::from(WNOHANG), 0, 0, 0]),
                SyscallOutcome::Error(Errno::ECHILD)
            );
            // Auto-reaped child's CPU time is NOT added to parent's RUSAGE_CHILDREN.
            let after = env.tasks.children_cpu_times(env.tg);
            assert_eq!(after, before);
            // SA_NOCLDWAIT with a custom handler still delivers SIGCHLD; SIG_IGN does not.
            assert_eq!(
                env.tasks
                    .pending_signals(&env.owner, &env.thread)
                    .contains(SIGCHLD),
                expect_sigchld,
                "arch={arch:?} handler={handler:#x} flags={flags:#x}"
            );
        }
    }
}
