#![forbid(unsafe_code)]

//! Dual-arch (`Arm64` + `X86_64`) regression tests for per-task UID/GID
//! credential handling in `getpriority(2)`, `setpriority(2)`, and
//! `get_robust_list(2)`.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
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
use rvisor_kernel_sys::process::{Kernel, KernelConfig, NewTask, TaskSpawner};
use rvisor_kernel_sys::{
    GuestMm, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{
    CapSets, ForkOptions, SpawnedTask, TaskCredentials, TaskHandleSet, TaskTables,
};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;

const PRIO_PROCESS: u64 = 0;
const PRIO_USER: u64 = 2;

const CAP_SYS_PTRACE: u32 = 19;
const ROBUST_LIST_HEAD_SIZE: u64 = 24;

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

fn empty_caps() -> CapSets {
    CapSets {
        effective: 0,
        permitted: 0,
        inheritable: 0,
        bounding: 0,
        ambient: 0,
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

    fn fork_from(&self, parent: &PrivateOwner<Task>) -> SpawnedTask {
        let mut opts = ForkOptions::default();
        opts.handles.address_space = self.as_handle;
        self.tasks
            .fork_process(parent, opts, &self.thread)
            .expect("fork_process")
    }

    fn read_u64(&self, addr: u64) -> u64 {
        let mut buf = [0u8; 8];
        self.mm.copy_in(self.as_handle, addr, &mut buf).unwrap();
        u64::from_le_bytes(buf)
    }

    fn write_u64(&self, addr: u64, val: u64) {
        self.mm
            .copy_out(self.as_handle, addr, &val.to_le_bytes())
            .unwrap();
    }
}

#[test]
fn dual_arch_getpriority_prio_user_non_root() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        // Init runs as uid 0 with default nice 0 (priority 20).
        let mut child1 = env.fork_from(&env.owner);
        env.tasks
            .set_task_credentials(&mut child1.owner, TaskCredentials::from_uid_gid(1000, 1000));
        env.tasks
            .set_caps(child1.owner.handle(), empty_caps())
            .unwrap();

        // Lower child1 priority to nice = 6 (raw getpriority = 14).
        assert_eq!(
            env.call_as(
                &mut child1.owner,
                child1.thread_group,
                "setpriority",
                [PRIO_PROCESS, 0, 6, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );

        // PRIO_USER with who == 0 resolves caller's ruid (1000), not root (0).
        assert_eq!(
            env.call_as(
                &mut child1.owner,
                child1.thread_group,
                "getpriority",
                [PRIO_USER, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(14),
            "arch={arch:?}: PRIO_USER who=0 should match caller ruid 1000"
        );
        // PRIO_USER with explicit non-root uid 1000 matches child1.
        assert_eq!(
            env.call_as(
                &mut child1.owner,
                child1.thread_group,
                "getpriority",
                [PRIO_USER, 1000, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(14),
            "arch={arch:?}: PRIO_USER who=1000 should match uid 1000"
        );
        // Unmatched uid returns ESRCH.
        assert_eq!(
            env.call_as(
                &mut child1.owner,
                child1.thread_group,
                "getpriority",
                [PRIO_USER, 9999, 0, 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::ESRCH),
            "arch={arch:?}: PRIO_USER unmatched uid should return ESRCH"
        );

        // Second uid-1000 task with higher nice (10 -> prio 10): PRIO_USER returns
        // the highest priority (lowest nice = 6 -> 14) across matching thread groups.
        let mut child2 = env.fork_from(&child1.owner);
        assert_eq!(
            env.call_as(
                &mut child2.owner,
                child2.thread_group,
                "setpriority",
                [PRIO_PROCESS, 0, 10, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_USER, 1000, 0, 0, 0, 0]),
            SyscallOutcome::Return(14),
            "arch={arch:?}: PRIO_USER should return highest priority across matching tasks"
        );
    }
}

#[test]
fn dual_arch_setpriority_prio_user_and_eperm() {
    for arch in ARCHES {
        let mut env = Env::new(arch);

        let mut user1 = env.fork_from(&env.owner);
        env.tasks
            .set_task_credentials(&mut user1.owner, TaskCredentials::from_uid_gid(1000, 1000));
        env.tasks
            .set_caps(user1.owner.handle(), empty_caps())
            .unwrap();

        let mut user2 = env.fork_from(&env.owner);
        env.tasks
            .set_task_credentials(&mut user2.owner, TaskCredentials::from_uid_gid(2000, 2000));
        env.tasks
            .set_caps(user2.owner.handle(), empty_caps())
            .unwrap();

        // PRIO_USER who == 0 sets nice on caller's ruid (1000) without affecting uid 0.
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "setpriority",
                [PRIO_USER, 0, 5, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "getpriority",
                [PRIO_PROCESS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(15)
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(20)
        );

        // PRIO_USER with explicit uid 1000 updates user1 to nice 7 (priority 13).
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "setpriority",
                [PRIO_USER, 1000, 7, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "getpriority",
                [PRIO_PROCESS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(13)
        );

        // Unprivileged uid-1000 caller cannot setpriority on uid-0 init (PRIO_PROCESS) -> EPERM.
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "setpriority",
                [PRIO_PROCESS, 1, 10, 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::EPERM),
            "arch={arch:?}: cross-UID setpriority(PRIO_PROCESS) must fail with EPERM"
        );
        assert_eq!(
            env.call_init("getpriority", [PRIO_PROCESS, 0, 0, 0, 0, 0]),
            SyscallOutcome::Return(20)
        );

        // Unprivileged uid-1000 caller cannot setpriority on uid-2000 (PRIO_USER) -> EPERM.
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "setpriority",
                [PRIO_USER, 2000, 10, 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::EPERM),
            "arch={arch:?}: cross-UID setpriority(PRIO_USER) must fail with EPERM"
        );
        assert_eq!(
            env.call_as(
                &mut user2.owner,
                user2.thread_group,
                "getpriority",
                [PRIO_PROCESS, 0, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(20)
        );

        // Nonexistent UID returns ESRCH.
        assert_eq!(
            env.call_as(
                &mut user1.owner,
                user1.thread_group,
                "setpriority",
                [PRIO_USER, 9999, 10, 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::ESRCH)
        );
    }
}

#[test]
fn dual_arch_get_robust_list_cross_tg_credentials() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let head = env.scratch + 0x100;
        let head_out = env.scratch + 0x200;
        let len_out = env.scratch + 0x208;

        env.write_u64(head, head);
        assert_eq!(
            env.call_init("set_robust_list", [head, ROBUST_LIST_HEAD_SIZE, 0, 0, 0, 0]),
            SyscallOutcome::Return(0)
        );
        let _ = env.tasks.set_dumpable(env.tg, 1);

        // Same UID/GID (0/0), dumpable=1, no caps -> allowed.
        let mut same_uid = env.fork_from(&env.owner);
        env.tasks
            .set_caps(same_uid.owner.handle(), empty_caps())
            .unwrap();
        assert_eq!(
            env.call_as(
                &mut same_uid.owner,
                same_uid.thread_group,
                "get_robust_list",
                [1, head_out, len_out, 0, 0, 0]
            ),
            SyscallOutcome::Return(0),
            "arch={arch:?}: same UID/GID and dumpable=1 must succeed"
        );
        assert_eq!(env.read_u64(head_out), head);
        assert_eq!(env.read_u64(len_out), ROBUST_LIST_HEAD_SIZE);

        // Different UID (1000 vs 0), dumpable=1, no caps -> EPERM.
        let mut other_uid = env.fork_from(&env.owner);
        env.tasks.set_task_credentials(
            &mut other_uid.owner,
            TaskCredentials::from_uid_gid(1000, 1000),
        );
        env.tasks
            .set_caps(other_uid.owner.handle(), empty_caps())
            .unwrap();
        assert_eq!(
            env.call_as(
                &mut other_uid.owner,
                other_uid.thread_group,
                "get_robust_list",
                [1, head_out, len_out, 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::EPERM),
            "arch={arch:?}: different UID must return EPERM even when dumpable=1"
        );

        // Granting CAP_SYS_PTRACE overrides the UID/GID mismatch -> allowed.
        let ptrace_bit = 1u64 << CAP_SYS_PTRACE;
        env.tasks
            .set_caps(
                other_uid.owner.handle(),
                CapSets {
                    effective: ptrace_bit,
                    permitted: ptrace_bit,
                    inheritable: 0,
                    bounding: ptrace_bit,
                    ambient: 0,
                },
            )
            .unwrap();
        env.write_u64(head_out, 0);
        env.write_u64(len_out, 0);
        assert_eq!(
            env.call_as(
                &mut other_uid.owner,
                other_uid.thread_group,
                "get_robust_list",
                [1, head_out, len_out, 0, 0, 0]
            ),
            SyscallOutcome::Return(0),
            "arch={arch:?}: CAP_SYS_PTRACE must allow cross-UID get_robust_list"
        );
        assert_eq!(env.read_u64(head_out), head);
        assert_eq!(env.read_u64(len_out), ROBUST_LIST_HEAD_SIZE);
    }
}
