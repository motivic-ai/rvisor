#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Dual-arch (`Arm64` + `X86_64`) regression tests for Tier 2 `futex_test`
//! conformance fixes:
//! - Private vs shared futex keying (`Private`, `SharedPrivate`, `Shared`, `SharedAnon`)
//! - Cross-process `MAP_SHARED` anonymous and file-backed futex wakeups
//! - `FUTEX_PRIVATE_FLAG` mismatch isolation (`WakeWrongKind`) and CoW survival
//! - Priority-inheritance futexes (`FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI`, `FUTEX_TRYLOCK_PI`)
//!   including ordinary/PI waiter mutual exclusion (`EINVAL`) and ownership handoff
//! - Cross-TID `get_robust_list(2)` permissions and lock-order-safe `exit_robust_list`

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::SIGCHLD;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, syscall as a64};
use rvisor_kernel_arch::x86_64::{FXSAVE_FP_LAYOUT, X86_64_LAYOUT, syscall as x64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, CpuFeatures, Regs};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_mm::{MmConfig, MmManager, SharedFutexBacking};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost};
use rvisor_kernel_sys::process::{CLONE_FILES, CLONE_FS, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM};
use rvisor_kernel_sys::{
    GuestMm, Kernel, KernelConfig, NewTask, SyscallArgs, SyscallCtx, SyscallOutcome, TaskExit,
    TaskSpawner, dispatch_syscall_arm64, dispatch_syscall_x86_64,
};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain};
use rvisor_kernel_task::{
    CapSets, FUTEX_BITSET_MATCH_ANY, FUTEX_LOCK_PI, FUTEX_OWNER_DIED, FUTEX_PRIVATE_FLAG,
    FUTEX_REQUEUE, FUTEX_TID_MASK, FUTEX_TRYLOCK_PI, FUTEX_UNLOCK_PI, FUTEX_WAIT, FUTEX_WAITERS,
    FUTEX_WAKE, FUTEX_WAKE_BITSET, FUTEX_WAKE_OP, FutexKey, ROBUST_LIST_HEAD_SIZE, SpawnedTask,
    TaskHandleSet, TaskTables,
};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const EDEADLK: Errno = Errno(35);

fn err(e: Errno) -> SyscallOutcome {
    SyscallOutcome::from(e)
}

fn ensure_host() {
    static HOST: OnceLock<&'static LinuxHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        init_host(host).expect("tier2_futex_conform owns Host");
        host
    });
}

struct NullPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl NullPlatform {
    fn new(arch: ArchKind) -> Arc<Self> {
        Arc::new(Self {
            arch,
            next_space: AtomicU64::new(1),
        })
    }
}

impl Platform for NullPlatform {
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
                ArchKind::X86_64 => FXSAVE_FP_LAYOUT,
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
    fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }
    fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }
    fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }
    fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }
    fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn get_fp_state(&self, _: VcpuId, _: &mut [u8]) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }
    fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

#[derive(Default)]
struct CaptureSpawner {
    spawned: Mutex<Vec<NewTask>>,
}

impl CaptureSpawner {
    fn pop(&self) -> NewTask {
        self.spawned
            .lock()
            .unwrap()
            .pop()
            .expect("expected spawned task")
    }
}

impl TaskSpawner for CaptureSpawner {
    fn spawn(&self, _kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        self.spawned.lock().unwrap().push(task);
        Ok(())
    }
}

struct Env {
    arch: ArchKind,
    quiescence: Arc<QuiescenceDomain>,
    mm: Arc<MmManager<NullPlatform>>,
    tasks: Arc<TaskTables>,
    kernel: Option<Arc<Kernel>>,
    spawner: Arc<CaptureSpawner>,
}

impl Env {
    fn new(arch: ArchKind) -> (Self, NewTask) {
        ensure_host();
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::new());
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let platform = NullPlatform::new(arch);
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                Arc::clone(&platform),
                MmConfig::default(),
            )
            .unwrap(),
        );
        let spawner = Arc::new(CaptureSpawner::default());
        let kernel = Kernel::new(KernelConfig {
            platform: platform as Arc<dyn Platform>,
            mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
            tasks: Arc::clone(&tasks),
            vfs: None,
            net: None,
            spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
            guest_cpu: CpuFeatures::default(),
        });

        let thread = quiescence.register();
        let as_handle = mm.create_address_space(&thread).unwrap();
        let SpawnedTask {
            owner,
            thread_group,
            ..
        } = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        drop(thread);

        let init = NewTask {
            owner,
            thread_group,
            address_space: as_handle,
            files: None,
            fs_ctx: None,
        };
        (
            Self {
                arch,
                quiescence,
                mm,
                tasks,
                kernel: Some(kernel),
                spawner,
            },
            init,
        )
    }

    fn kernel(&self) -> &Arc<Kernel> {
        self.kernel.as_ref().unwrap()
    }

    fn tid_of(&self, task: &NewTask) -> u32 {
        let thread = self.quiescence.register();
        self.tasks
            .task_meta(&thread, task.owner.handle())
            .map_or(0, |m| m.tid)
    }

    fn mmap_anon(&self, as_handle: Handle<AddressSpace>, len: u64, map_flags: u32) -> u64 {
        let thread = self.quiescence.register();
        self.mm
            .mmap_anonymous_abi(
                &thread,
                as_handle,
                0,
                len,
                PROT_READ | PROT_WRITE,
                map_flags | MAP_ANONYMOUS,
            )
            .unwrap()
    }

    fn write_u32(&self, as_handle: Handle<AddressSpace>, addr: u64, val: u32) {
        self.mm
            .copy_out(as_handle, addr, &val.to_le_bytes())
            .unwrap();
    }

    fn read_u32(&self, as_handle: Handle<AddressSpace>, addr: u64) -> u32 {
        let mut buf = [0u8; 4];
        self.mm.copy_in(as_handle, addr, &mut buf).unwrap();
        u32::from_le_bytes(buf)
    }

    fn write_u64(&self, as_handle: Handle<AddressSpace>, addr: u64, val: u64) {
        self.mm
            .copy_out(as_handle, addr, &val.to_le_bytes())
            .unwrap();
    }

    fn read_u64(&self, as_handle: Handle<AddressSpace>, addr: u64) -> u64 {
        let mut buf = [0u8; 8];
        self.mm.copy_in(as_handle, addr, &mut buf).unwrap();
        u64::from_le_bytes(buf)
    }

    fn sys_nr(&self, name: &str) -> u64 {
        match (self.arch, name) {
            (ArchKind::Arm64, "futex") => a64::SYS_FUTEX,
            (ArchKind::X86_64, "futex") => x64::SYS_FUTEX,
            (ArchKind::Arm64, "clone") => a64::SYS_CLONE,
            (ArchKind::X86_64, "clone") => x64::SYS_CLONE,
            (ArchKind::Arm64, "set_robust_list") => a64::SYS_SET_ROBUST_LIST,
            (ArchKind::X86_64, "set_robust_list") => x64::SYS_SET_ROBUST_LIST,
            (ArchKind::Arm64, "get_robust_list") => a64::SYS_GET_ROBUST_LIST,
            (ArchKind::X86_64, "get_robust_list") => x64::SYS_GET_ROBUST_LIST,
            other => panic!("unmapped syscall {other:?}"),
        }
    }

    fn call(&self, task: &mut NewTask, name: &str, args: [u64; 6]) -> SyscallOutcome {
        let nr = self.sys_nr(name);
        let mut thread = self.quiescence.register();
        let mut deferred = DeferredList::new();
        let mut ctx = SyscallCtx {
            mm: self.mm.as_ref(),
            tasks: &self.tasks,
            owner: &mut task.owner,
            thread_group: task.thread_group,
            address_space: task.address_space,
            thread: &mut thread,
            deferred: &mut deferred,
            syscall_nr: nr,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: None,
            fd_table: None,
            fs_ctx: None,
            net: None,
            kernel: self.kernel.as_ref(),
        };
        let a = SyscallArgs { args };
        match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr as usize, &mut ctx, &a),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr as usize, &mut ctx, &a),
        }
    }

    fn fork(&self, parent: &mut NewTask) -> NewTask {
        let out = self.call(parent, "clone", [SIGCHLD as u64, 0, 0, 0, 0, 0]);
        assert!(
            matches!(out, SyscallOutcome::Return(pid) if pid > 0),
            "{out:?}"
        );
        self.spawner.pop()
    }

    fn clone_thread(&self, parent: &mut NewTask, stack: u64) -> NewTask {
        let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
        let out = self.call(parent, "clone", [flags, stack, 0, 0, 0, 0]);
        assert!(
            matches!(out, SyscallOutcome::Return(tid) if tid > 0),
            "{out:?}"
        );
        self.spawner.pop()
    }

    fn exit_task(&self, task: NewTask, exit: TaskExit) {
        let thread = self.quiescence.register();
        self.kernel().finish_task(
            task.owner,
            task.thread_group,
            exit,
            task.files,
            task.fs_ctx,
            &thread,
        );
    }

    fn wait_for_queued(&self, key: FutexKey) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.tasks.futex_table().queued_waiters(key) == 0 {
            assert!(Instant::now() < deadline, "waiter never queued on {key:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn teardown(mut self, init: NewTask) {
        self.exit_task(init, TaskExit::Exited(0));
        self.kernel.take();
    }
}

#[test]
fn shared_futex_wake_wrong_kind_does_not_wake() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);
        let page = env.mmap_anon(init.address_space, PAGE, MAP_PRIVATE);
        let uaddr = page + 16;
        env.write_u32(init.address_space, uaddr, 1);

        for wait_private in [false, true] {
            let mut peer = env.clone_thread(&mut init, page + 0x800);
            let wait_op = if wait_private {
                FUTEX_WAIT | FUTEX_PRIVATE_FLAG
            } else {
                FUTEX_WAIT
            };
            let wrong_wake_op = if wait_private {
                FUTEX_WAKE
            } else {
                FUTEX_WAKE | FUTEX_PRIVATE_FLAG
            };
            let right_wake_op = if wait_private {
                FUTEX_WAKE | FUTEX_PRIVATE_FLAG
            } else {
                FUTEX_WAKE
            };
            let expected_key = if wait_private {
                FutexKey::Private {
                    address_space: init.address_space,
                    uaddr,
                }
            } else {
                FutexKey::SharedPrivate {
                    address_space: init.address_space,
                    uaddr,
                }
            };

            std::thread::scope(|s| {
                let env_ref = &env;
                let waiter = s.spawn(move || {
                    let res =
                        env_ref.call(&mut peer, "futex", [uaddr, u64::from(wait_op), 1, 0, 0, 0]);
                    (res, peer)
                });
                env.wait_for_queued(expected_key);
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [uaddr, u64::from(wrong_wake_op), 1, 0, 0, 0]
                    ),
                    SyscallOutcome::Return(0),
                    "{arch:?} wait_private={wait_private}"
                );
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [uaddr, u64::from(right_wake_op), 1, 0, 0, 0]
                    ),
                    SyscallOutcome::Return(1),
                    "{arch:?} wait_private={wait_private}"
                );
                let (res, peer) = waiter.join().unwrap();
                assert_eq!(res, SyscallOutcome::Return(0));
                env.exit_task(peer, TaskExit::Exited(0));
            });
        }
        env.teardown(init);
    }
}

#[test]
fn shared_futex_wake_after_cow_break_and_no_interprocess_private_anon() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);
        let page = env.mmap_anon(init.address_space, PAGE, MAP_PRIVATE);
        let uaddr = page + 32;
        env.write_u32(init.address_space, uaddr, 7);

        let mut peer = env.clone_thread(&mut init, page + 0x800);
        let parent_key = FutexKey::SharedPrivate {
            address_space: init.address_space,
            uaddr,
        };
        std::thread::scope(|s| {
            let env_ref = &env;
            let waiter = s.spawn(move || {
                let res = env_ref.call(
                    &mut peer,
                    "futex",
                    [uaddr, u64::from(FUTEX_WAIT), 7, 0, 0, 0],
                );
                (res, peer)
            });
            env.wait_for_queued(parent_key);
            let mut child = env.fork(&mut init);
            // Break CoW in parent.
            env.write_u32(init.address_space, uaddr, 8);
            // Child calling FUTEX_WAKE on its own private anon page must NOT wake parent's thread.
            assert_eq!(
                env.call(
                    &mut child,
                    "futex",
                    [uaddr, u64::from(FUTEX_WAKE), 1, 0, 0, 0]
                ),
                SyscallOutcome::Return(0),
                "{arch:?}"
            );
            // Parent waking MUST wake its own thread even after CoW break.
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [uaddr, u64::from(FUTEX_WAKE), 1, 0, 0, 0]
                ),
                SyscallOutcome::Return(1),
                "{arch:?}"
            );
            let (res, peer) = waiter.join().unwrap();
            assert_eq!(res, SyscallOutcome::Return(0));
            env.exit_task(peer, TaskExit::Exited(0));
            env.exit_task(child, TaskExit::Exited(0));
        });
        env.teardown(init);
    }
}

#[test]
fn shared_futex_interprocess_shared_anon_and_file() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);

        // Case A: MAP_SHARED | MAP_ANONYMOUS across fork().
        let anon_page = env.mmap_anon(init.address_space, PAGE, MAP_SHARED);
        let anon_addr = anon_page + 16;
        env.write_u32(init.address_space, anon_addr, 1);
        let mut child = env.fork(&mut init);
        let anon_key = match env
            .mm
            .resolve_shared_futex_key(init.address_space, anon_addr)
            .unwrap()
            .unwrap()
        {
            SharedFutexBacking::SharedAnon { extent_id, offset } => {
                FutexKey::SharedAnon { extent_id, offset }
            }
            other => panic!("expected SharedAnon, got {other:?}"),
        };
        std::thread::scope(|s| {
            let env_ref = &env;
            let waiter = s.spawn(move || {
                let res = env_ref.call(
                    &mut child,
                    "futex",
                    [anon_addr, u64::from(FUTEX_WAIT), 1, 0, 0, 0],
                );
                (res, child)
            });
            env.wait_for_queued(anon_key);
            env.write_u32(init.address_space, anon_addr, 2);
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [anon_addr, u64::from(FUTEX_WAKE), 1, 0, 0, 0]
                ),
                SyscallOutcome::Return(1),
                "{arch:?} shared anon"
            );
            let (res, child) = waiter.join().unwrap();
            assert_eq!(res, SyscallOutcome::Return(0));
            env.exit_task(child, TaskExit::Exited(0));
        });

        // Case B: MAP_SHARED file-backed across two processes mapped at DIFFERENT virtual addresses.
        let reg = env.quiescence.register();
        let fc = env.mm.create_file_content(&reg).unwrap();
        env.mm.truncate_file(fc, PAGE).unwrap();
        let rw = Prot::READ.union(Prot::WRITE);
        let parent_file_va = env
            .mm
            .mmap_file(&reg, init.address_space, 0, PAGE, rw, MAP_SHARED, fc, 0)
            .unwrap();
        drop(reg);
        let parent_word = parent_file_va + 64;
        env.write_u32(init.address_space, parent_word, 42);

        let mut child2 = env.fork(&mut init);
        let reg2 = env.quiescence.register();
        let child_file_va = env
            .mm
            .mmap_file(&reg2, child2.address_space, 0, PAGE, rw, MAP_SHARED, fc, 0)
            .unwrap();
        drop(reg2);
        assert_ne!(child_file_va, parent_file_va);
        let child_word = child_file_va + 64;
        let file_key = FutexKey::Shared {
            backing_id: fc.to_u64(),
            offset: 64,
        };

        std::thread::scope(|s| {
            let env_ref = &env;
            let waiter = s.spawn(move || {
                let res = env_ref.call(
                    &mut child2,
                    "futex",
                    [child_word, u64::from(FUTEX_WAIT), 42, 0, 0, 0],
                );
                (res, child2)
            });
            env.wait_for_queued(file_key);
            env.write_u32(init.address_space, parent_word, 43);
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [parent_word, u64::from(FUTEX_WAKE), 1, 0, 0, 0]
                ),
                SyscallOutcome::Return(1),
                "{arch:?} shared file different VA"
            );
            let (res, child2) = waiter.join().unwrap();
            assert_eq!(res, SyscallOutcome::Return(0));
            env.exit_task(child2, TaskExit::Exited(0));
        });

        env.teardown(init);
    }
}

#[test]
fn pi_futex_basic_handoff_and_ordinary_mutual_exclusion() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);
        let init_tid = env.tid_of(&init);
        let page = env.mmap_anon(init.address_space, PAGE, MAP_PRIVATE);
        let word = page + 16;

        for priv_flag in [0u32, FUTEX_PRIVATE_FLAG] {
            env.write_u32(init.address_space, word, 0);

            // Unaligned rejected.
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [word + 2, u64::from(FUTEX_LOCK_PI | priv_flag), 0, 0, 0, 0]
                ),
                err(Errno::EINVAL)
            );
            // Basic lock -> EDEADLK -> trylock EDEADLK.
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [word, u64::from(FUTEX_LOCK_PI | priv_flag), 0, 0, 0, 0]
                ),
                SyscallOutcome::Return(0)
            );
            assert_eq!(env.read_u32(init.address_space, word), init_tid);
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [word, u64::from(FUTEX_LOCK_PI | priv_flag), 0, 0, 0, 0]
                ),
                err(EDEADLK)
            );
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [word, u64::from(FUTEX_TRYLOCK_PI | priv_flag), 0, 0, 0, 0]
                ),
                err(EDEADLK)
            );

            // Peer trylock while held returns EAGAIN; peer lock_pi blocks and sets FUTEX_WAITERS.
            let mut peer = env.clone_thread(&mut init, page + 0x800);
            let peer_tid = env.tid_of(&peer);
            assert_eq!(
                env.call(
                    &mut peer,
                    "futex",
                    [word, u64::from(FUTEX_TRYLOCK_PI | priv_flag), 0, 0, 0, 0]
                ),
                err(Errno::EAGAIN)
            );

            let key = if priv_flag != 0 {
                FutexKey::Private {
                    address_space: init.address_space,
                    uaddr: word,
                }
            } else {
                FutexKey::SharedPrivate {
                    address_space: init.address_space,
                    uaddr: word,
                }
            };

            std::thread::scope(|s| {
                let env_ref = &env;
                let waiter = s.spawn(move || {
                    let res = env_ref.call(
                        &mut peer,
                        "futex",
                        [word, u64::from(FUTEX_LOCK_PI | priv_flag), 0, 0, 0, 0],
                    );
                    (res, peer)
                });
                env.wait_for_queued(key);
                assert_eq!(
                    env.read_u32(init.address_space, word),
                    init_tid | FUTEX_WAITERS,
                    "{arch:?} priv={priv_flag}"
                );
                // Ordinary wake / wake_bitset / requeue on PI waiter must return EINVAL.
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_WAKE | priv_flag), 1, 0, 0, 0]
                    ),
                    err(Errno::EINVAL)
                );
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [
                            word,
                            u64::from(FUTEX_WAKE_BITSET | priv_flag),
                            1,
                            0,
                            0,
                            u64::from(FUTEX_BITSET_MATCH_ANY)
                        ]
                    ),
                    err(Errno::EINVAL)
                );
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_REQUEUE | priv_flag), 0, 1, word, 0]
                    ),
                    err(Errno::EINVAL)
                );
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_WAKE_OP | priv_flag), 1, 1, word, 0]
                    ),
                    err(Errno::EINVAL)
                );

                // Unlock hands off to peer_tid and wakes peer.
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_UNLOCK_PI | priv_flag), 0, 0, 0, 0]
                    ),
                    SyscallOutcome::Return(0)
                );
                let (res, mut peer) = waiter.join().unwrap();
                assert_eq!(res, SyscallOutcome::Return(0));
                assert_eq!(
                    env.read_u32(init.address_space, word) & FUTEX_TID_MASK,
                    peer_tid
                );

                // Non-owner unlock returns EPERM.
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_UNLOCK_PI | priv_flag), 0, 0, 0, 0]
                    ),
                    err(Errno::EPERM)
                );
                // Peer unlocks cleanly.
                assert_eq!(
                    env.call(
                        &mut peer,
                        "futex",
                        [word, u64::from(FUTEX_UNLOCK_PI | priv_flag), 0, 0, 0, 0]
                    ),
                    SyscallOutcome::Return(0)
                );
                assert_eq!(env.read_u32(init.address_space, word), 0);
                env.exit_task(peer, TaskExit::Exited(0));
            });

            // Ordinary waiter queued on word -> FUTEX_TRYLOCK_PI and FUTEX_UNLOCK_PI return EINVAL.
            env.write_u32(init.address_space, word, init_tid);
            let mut ord_waiter = env.clone_thread(&mut init, page + 0x900);
            std::thread::scope(|s| {
                let env_ref = &env;
                let waiter = s.spawn(move || {
                    let res = env_ref.call(
                        &mut ord_waiter,
                        "futex",
                        [
                            word,
                            u64::from(FUTEX_WAIT | priv_flag),
                            u64::from(init_tid),
                            0,
                            0,
                            0,
                        ],
                    );
                    (res, ord_waiter)
                });
                env.wait_for_queued(key);
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_TRYLOCK_PI | priv_flag), 0, 0, 0, 0]
                    ),
                    err(Errno::EINVAL)
                );
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_UNLOCK_PI | priv_flag), 0, 0, 0, 0]
                    ),
                    err(Errno::EINVAL)
                );
                assert_eq!(
                    env.call(
                        &mut init,
                        "futex",
                        [word, u64::from(FUTEX_WAKE | priv_flag), 1, 0, 0, 0]
                    ),
                    SyscallOutcome::Return(1)
                );
                let (res, ord_waiter) = waiter.join().unwrap();
                assert_eq!(res, SyscallOutcome::Return(0));
                env.exit_task(ord_waiter, TaskExit::Exited(0));
            });
        }
        env.teardown(init);
    }
}

#[test]
fn robust_list_cross_tid_and_exit_walk_marks_owner_died_without_lock_order_panic() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);
        let init_tid = env.tid_of(&init);
        let page = env.mmap_anon(init.address_space, PAGE, MAP_PRIVATE);
        let head_out = page + 0x10;
        let len_out = page + 0x18;

        // Register init's robust list.
        let init_head = page + 0x100;
        env.write_u64(init.address_space, init_head, init_head);
        assert_eq!(
            env.call(
                &mut init,
                "set_robust_list",
                [init_head, ROBUST_LIST_HEAD_SIZE, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );

        // Peer thread in same thread group can read init's robust list by TID!
        let mut peer = env.clone_thread(&mut init, page + 0x800);
        let peer_tid = env.tid_of(&peer);
        assert_eq!(
            env.call(
                &mut peer,
                "get_robust_list",
                [u64::from(init_tid), head_out, len_out, 0, 0, 0]
            ),
            SyscallOutcome::Return(0),
            "{arch:?}"
        );
        assert_eq!(env.read_u64(init.address_space, head_out), init_head);
        assert_eq!(
            env.read_u64(init.address_space, len_out),
            ROBUST_LIST_HEAD_SIZE
        );

        // Peer registers a robust list holding one locked mutex (offset +8 from node) and exits.
        // Exiting must NOT trigger a lock-order panic and must mark FUTEX_OWNER_DIED + wake init!
        let peer_head = page + 0x200;
        let node = page + 0x240;
        let futex_word = node + 8;
        env.write_u64(init.address_space, peer_head, node); // list.next -> node
        env.write_u64(init.address_space, peer_head + 8, 8); // futex_offset = +8
        env.write_u64(init.address_space, peer_head + 16, 0); // list_op_pending = 0
        env.write_u64(init.address_space, node, peer_head); // node.next -> head
        let initial_word = peer_tid | FUTEX_WAITERS;
        env.write_u32(init.address_space, futex_word, initial_word);
        assert_eq!(
            env.call(
                &mut peer,
                "set_robust_list",
                [peer_head, ROBUST_LIST_HEAD_SIZE, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );

        let key = FutexKey::SharedPrivate {
            address_space: init.address_space,
            uaddr: futex_word,
        };
        std::thread::scope(|s| {
            let env_ref = &env;
            let init_ref = &mut init;
            let waiter = s.spawn(move || {
                env_ref.call(
                    init_ref,
                    "futex",
                    [
                        futex_word,
                        u64::from(FUTEX_WAIT),
                        u64::from(initial_word),
                        0,
                        0,
                        0,
                    ],
                )
            });
            env.wait_for_queued(key);
            env.exit_task(peer, TaskExit::Exited(0));
            assert_eq!(
                waiter.join().unwrap(),
                SyscallOutcome::Return(0),
                "{arch:?}"
            );
        });

        let after = env.read_u32(init.address_space, futex_word);
        assert_eq!(
            after,
            FUTEX_WAITERS | FUTEX_OWNER_DIED,
            "{arch:?}: exiting robust-list owner must mark FUTEX_OWNER_DIED"
        );

        env.teardown(init);
    }
}

#[test]
fn robust_pi_futex_owner_death_hands_off_ownership_and_wakes_waiter_dual_arch() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);
        let init_tid = env.tid_of(&init);
        let page = env.mmap_anon(init.address_space, PAGE, MAP_PRIVATE);

        // Test both non-private (SharedPrivate) and FUTEX_PRIVATE_FLAG (Private) PI waiters.
        for (idx, priv_flag) in [0u32, FUTEX_PRIVATE_FLAG].into_iter().enumerate() {
            let base = page + 0x100 + (idx as u64) * 0x100;
            let peer_head = base;
            let node = base + 0x40;
            let futex_word = node + 8;

            let mut peer = env.clone_thread(&mut init, page + 0x900 + (idx as u64) * 0x100);
            let peer_tid = env.tid_of(&peer);

            // Peer acquires PI futex and records it on its robust list with the PI bit (bit 0) set.
            env.write_u32(init.address_space, futex_word, 0);
            assert_eq!(
                env.call(
                    &mut peer,
                    "futex",
                    [futex_word, u64::from(FUTEX_LOCK_PI | priv_flag), 0, 0, 0, 0]
                ),
                SyscallOutcome::Return(0),
                "{arch:?} priv={priv_flag}"
            );
            assert_eq!(env.read_u32(init.address_space, futex_word), peer_tid);

            env.write_u64(init.address_space, peer_head, node | 1); // list.next -> node | PI bit
            env.write_u64(init.address_space, peer_head + 8, 8); // futex_offset = +8
            env.write_u64(init.address_space, peer_head + 16, 0);
            env.write_u64(init.address_space, node, peer_head);
            assert_eq!(
                env.call(
                    &mut peer,
                    "set_robust_list",
                    [peer_head, ROBUST_LIST_HEAD_SIZE, 0, 0, 0, 0]
                ),
                SyscallOutcome::Return(0)
            );

            let key = if priv_flag != 0 {
                FutexKey::Private {
                    address_space: init.address_space,
                    uaddr: futex_word,
                }
            } else {
                FutexKey::SharedPrivate {
                    address_space: init.address_space,
                    uaddr: futex_word,
                }
            };

            let init_as = init.address_space;
            std::thread::scope(|s| {
                let env_ref = &env;
                let init_ref = &mut init;
                let waiter = s.spawn(move || {
                    env_ref.call(
                        init_ref,
                        "futex",
                        [futex_word, u64::from(FUTEX_LOCK_PI | priv_flag), 0, 0, 0, 0],
                    )
                });
                env.wait_for_queued(key);
                assert_eq!(
                    env.read_u32(init_as, futex_word),
                    peer_tid | FUTEX_WAITERS,
                    "{arch:?} priv={priv_flag}"
                );
                // Dying owner exits while init is blocked in FUTEX_LOCK_PI: must atomically hand
                // off ownership to init with FUTEX_OWNER_DIED and wake init without deadlock.
                env.exit_task(peer, TaskExit::Exited(0));
                assert_eq!(
                    waiter.join().unwrap(),
                    SyscallOutcome::Return(0),
                    "{arch:?} priv={priv_flag}"
                );
            });

            assert_eq!(
                env.read_u32(init.address_space, futex_word),
                init_tid | FUTEX_OWNER_DIED,
                "{arch:?} priv={priv_flag}: PI handoff on owner death must set next_tid | FUTEX_OWNER_DIED"
            );
            // Init now owns the PI futex and can unlock it cleanly.
            assert_eq!(
                env.call(
                    &mut init,
                    "futex",
                    [
                        futex_word,
                        u64::from(FUTEX_UNLOCK_PI | priv_flag),
                        0,
                        0,
                        0,
                        0
                    ]
                ),
                SyscallOutcome::Return(0),
                "{arch:?} priv={priv_flag}"
            );
            assert_eq!(env.read_u32(init.address_space, futex_word), 0);
        }

        env.teardown(init);
    }
}

#[test]
fn get_robust_list_denies_suid_dump_root_without_cap_sys_ptrace_dual_arch() {
    for arch in ARCHES {
        let (env, mut init) = Env::new(arch);
        let init_tid = env.tid_of(&init);
        let page = env.mmap_anon(init.address_space, PAGE, MAP_PRIVATE);
        let head = page + 0x100;
        env.write_u64(init.address_space, head, head);
        assert_eq!(
            env.call(
                &mut init,
                "set_robust_list",
                [head, ROBUST_LIST_HEAD_SIZE, 0, 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );

        let mut child = env.fork(&mut init);
        let head_out = page + 0x200;
        let len_out = page + 0x208;

        // Drop all capabilities (including CAP_SYS_PTRACE) on the child caller.
        let _ = env.tasks.set_caps(
            child.owner.handle(),
            CapSets {
                effective: 0,
                permitted: 0,
                inheritable: 0,
                bounding: 0,
                ambient: 0,
            },
        );

        // SUID_DUMP_DISABLE (0) -> EPERM.
        let _ = env.tasks.set_dumpable(init.thread_group, 0);
        assert_eq!(
            env.call(
                &mut child,
                "get_robust_list",
                [u64::from(init_tid), head_out, len_out, 0, 0, 0]
            ),
            err(Errno::EPERM),
            "{arch:?}: dumpable=0 must deny cross-TG get_robust_list"
        );

        // SUID_DUMP_ROOT (2) -> EPERM without CAP_SYS_PTRACE.
        let _ = env.tasks.set_dumpable(init.thread_group, 2);
        assert_eq!(
            env.call(
                &mut child,
                "get_robust_list",
                [u64::from(init_tid), head_out, len_out, 0, 0, 0]
            ),
            err(Errno::EPERM),
            "{arch:?}: dumpable=2 (SUID_DUMP_ROOT) must deny cross-TG get_robust_list without CAP_SYS_PTRACE"
        );

        // SUID_DUMP_USER (1) -> allowed.
        let _ = env.tasks.set_dumpable(init.thread_group, 1);
        assert_eq!(
            env.call(
                &mut child,
                "get_robust_list",
                [u64::from(init_tid), head_out, len_out, 0, 0, 0]
            ),
            SyscallOutcome::Return(0),
            "{arch:?}: dumpable=1 (SUID_DUMP_USER) must allow cross-TG get_robust_list"
        );
        assert_eq!(env.read_u64(child.address_space, head_out), head);
        assert_eq!(
            env.read_u64(child.address_space, len_out),
            ROBUST_LIST_HEAD_SIZE
        );

        env.exit_task(child, TaskExit::Exited(0));
        env.teardown(init);
    }
}
