//! Bounded host-thread pool for guest tasks.
//!
//! Init runs on `warden-vcpu-0` (`runtime.rs`); cloned tasks run on `warden-task`
//! threads here, dropping `Arc<Kernel>` and quiescence registration before parking.
//! On backends implementing `Platform::reset_vcpu`, a parked thread keeps its reset
//! vCPU for the next task; otherwise the vCPU is destroyed before parking.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Platform, PlatformError, VcpuConfig, VcpuId};
use rvisor_kernel_sys::{Kernel, NewTask, TaskSpawner, run_guest_task};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

use crate::runtime::next_vcpu_id;

const MAX_IDLE_TASK_THREADS: usize = 8;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum TaskPoolMode {
    Off,
    Threads,
    Default,
}

impl TaskPoolMode {
    fn from_env() -> Self {
        static MODE: OnceLock<TaskPoolMode> = OnceLock::new();
        *MODE.get_or_init(|| match std::env::var("RVISOR_TASK_POOL").as_deref() {
            Ok("off") => Self::Off,
            Ok("threads") => Self::Threads,
            _ => Self::Default,
        })
    }
}

struct Work {
    kernel: Arc<Kernel>,
    task: NewTask,
}

struct PoolState {
    live: usize,
    idle: Vec<mpsc::SyncSender<Work>>,
}

pub(crate) struct WardenSpawner<P: Platform + 'static> {
    platform: Arc<P>,
    quiescence: Arc<QuiescenceDomain>,
    pool: Arc<(Mutex<PoolState>, Condvar)>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    mode: TaskPoolMode,
    reuse_vcpu: Arc<AtomicBool>,
}

impl<P: Platform + 'static> WardenSpawner<P> {
    pub(crate) fn new(platform: Arc<P>, quiescence: Arc<QuiescenceDomain>) -> Arc<Self> {
        Self::with_mode(platform, quiescence, TaskPoolMode::from_env())
    }

    fn with_mode(
        platform: Arc<P>,
        quiescence: Arc<QuiescenceDomain>,
        mode: TaskPoolMode,
    ) -> Arc<Self> {
        Arc::new(Self {
            platform,
            quiescence,
            pool: Arc::new((
                Mutex::new(PoolState {
                    live: 0,
                    idle: Vec::new(),
                }),
                Condvar::new(),
            )),
            threads: Mutex::new(Vec::new()),
            mode,
            reuse_vcpu: Arc::new(AtomicBool::new(mode == TaskPoolMode::Default)),
        })
    }

    pub(crate) fn join_all(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.pool;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while state.live != 0 {
            let now = Instant::now();
            if now >= deadline {
                return state.live;
            }
            state = cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let idle = std::mem::take(&mut state.idle);
        drop(state);
        drop(idle);
        let handles = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for h in handles {
            let _ = h.join();
        }
        0
    }
}

impl<P: Platform + 'static> Drop for WardenSpawner<P> {
    fn drop(&mut self) {
        let idle = std::mem::take(&mut self.pool.0.lock().unwrap_or_else(|e| e.into_inner()).idle);
        drop(idle);
    }
}

struct LiveGuard(Weak<(Mutex<PoolState>, Condvar)>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if let Some(pool) = self.0.upgrade() {
            let (lock, cv) = &*pool;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.live -= 1;
            if state.live == 0 {
                cv.notify_all();
            }
        }
    }
}

struct TaskThread<P: Platform + 'static> {
    platform: Arc<P>,
    vcpu: Option<VcpuId>,
    // Declared before `kernel` so quiescence registration drops before `Arc<Kernel>`.
    thread: RegisteredThread,
    kernel: Arc<Kernel>,
}

impl<P: Platform + 'static> Drop for TaskThread<P> {
    fn drop(&mut self) {
        if let Some(v) = self.vcpu.take() {
            let _ = self.platform.destroy_vcpu(v);
        }
        if thread::panicking() {
            self.kernel.kill_all(&self.thread);
        }
    }
}

struct HeldVcpu<P: Platform + 'static> {
    platform: Arc<P>,
    vcpu: Option<VcpuId>,
}

impl<P: Platform + 'static> Drop for HeldVcpu<P> {
    fn drop(&mut self) {
        if let Some(v) = self.vcpu.take() {
            let _ = self.platform.destroy_vcpu(v);
        }
    }
}

fn worker_loop<P: Platform + 'static>(
    platform: Arc<P>,
    quiescence: Arc<QuiescenceDomain>,
    park: bool,
    reuse_vcpu: Arc<AtomicBool>,
    mut live_guard: LiveGuard,
    mut work: Work,
) {
    let pool = live_guard.0.clone();
    let mut held = HeldVcpu {
        platform: Arc::clone(&platform),
        vcpu: None,
    };
    loop {
        let completed_vcpu = {
            let mut t = TaskThread {
                platform: Arc::clone(&platform),
                vcpu: None,
                thread: quiescence.register(),
                kernel: work.kernel,
            };
            let vcpu = match held.vcpu.take() {
                Some(v) => Ok(v),
                None => platform.new_vcpu(&VcpuConfig {
                    id: next_vcpu_id(),
                    cpu_features: Default::default(),
                }),
            };
            match vcpu {
                Ok(vcpu) => {
                    t.vcpu = Some(vcpu);
                    let kernel = Arc::clone(&t.kernel);
                    match run_guest_task(&kernel, work.task, vcpu, &mut t.thread) {
                        Ok(_) => t.vcpu.take(),
                        Err(err) => {
                            if kernel.fatal_error().is_none() {
                                eprintln!(
                                    "rvisor-warden: guest run loop error after init exited: {err}"
                                );
                            }
                            None
                        }
                    }
                }
                Err(err) => {
                    eprintln!("rvisor-warden: no vCPU for a new guest task, killing it: {err}");
                    t.kernel.discard_task(work.task, &t.thread);
                    None
                }
            }
        };
        // Park before decrementing `live` so `live == 0` implies every worker is in `idle` or exiting.
        let rx = if park {
            pool.upgrade().and_then(|p| {
                let mut state = p.0.lock().unwrap_or_else(|e| e.into_inner());
                if state.idle.len() < MAX_IDLE_TASK_THREADS {
                    let (tx, rx) = mpsc::sync_channel(1);
                    state.idle.push(tx);
                    Some(rx)
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(v) = completed_vcpu {
            let keep = rx.is_some()
                && reuse_vcpu.load(Ordering::Acquire)
                && match platform.reset_vcpu(v) {
                    Ok(()) => true,
                    Err(PlatformError::Unsupported) => {
                        reuse_vcpu.store(false, Ordering::Release);
                        false
                    }
                    Err(_) => false,
                };
            if keep {
                held.vcpu = Some(v);
            } else {
                let _ = platform.destroy_vcpu(v);
            }
        }
        drop(live_guard);
        let Some(rx) = rx else { return };
        let Ok(next) = rx.recv() else { return };
        live_guard = LiveGuard(pool.clone());
        work = next;
    }
}

impl<P: Platform + 'static> TaskSpawner for WardenSpawner<P> {
    fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        let mut work = Work { kernel, task };
        let idle = {
            let mut state = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
            state.live += 1;
            state.idle.pop()
        };
        if let Some(tx) = idle {
            match tx.send(work) {
                Ok(()) => return Ok(()),
                Err(mpsc::SendError(w)) => work = w,
            }
        }

        let live_guard = LiveGuard(Arc::downgrade(&self.pool));
        let platform = Arc::clone(&self.platform);
        let quiescence = Arc::clone(&self.quiescence);
        let park = self.mode != TaskPoolMode::Off;
        let reuse_vcpu = Arc::clone(&self.reuse_vcpu);
        // The closure owns the task; a failed `spawn` hands it back through this slot.
        let slot = Arc::new(Mutex::new(Some(work)));
        let thread_slot = Arc::clone(&slot);
        let res = thread::Builder::new()
            .name("warden-task".into())
            .spawn(move || {
                let Some(work) = thread_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    return;
                };
                worker_loop(platform, quiescence, park, reuse_vcpu, live_guard, work);
            });
        match res {
            Ok(h) => {
                let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
                threads.retain(|t| !t.is_finished());
                threads.push(h);
                Ok(())
            }
            Err(_) => match slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                Some(work) => Err(work.task),
                None => Ok(()),
            },
        }
    }

    fn spawn_service(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool {
        thread::Builder::new().name(name.into()).spawn(f).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::ThreadId;

    use rvisor_kernel_abi::signal::{SIGKILL, SigSet};
    use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, CpuFeatures, Regs};
    use rvisor_kernel_core::{
        DirtyFrames, Exit, GuestRange, MapSource, PlatformCaps, PlatformError, Prot, SpaceId,
    };
    use rvisor_kernel_frames::ExtentPool;
    use rvisor_kernel_mm::{MmConfig, MmManager};
    use rvisor_kernel_sys::{GuestMm, KernelConfig};
    use rvisor_kernel_table::TableSet;
    use rvisor_kernel_task::{TaskHandleSet, TaskTables};

    use super::*;

    type RunHook = Arc<dyn Fn() + Send + Sync>;

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum ResetMode {
        Ok,
        Unsupported,
        FailOnceThenOk,
    }

    struct MockPlatform {
        new_vcpus: AtomicUsize,
        reset_vcpus: AtomicUsize,
        destroyed_vcpus: AtomicUsize,
        reset_mode: ResetMode,
        runs: Mutex<Vec<(ThreadId, VcpuId)>>,
        on_run: Mutex<Option<RunHook>>,
    }

    impl MockPlatform {
        fn new(reset_mode: ResetMode) -> Arc<Self> {
            Arc::new(Self {
                new_vcpus: AtomicUsize::new(0),
                reset_vcpus: AtomicUsize::new(0),
                destroyed_vcpus: AtomicUsize::new(0),
                reset_mode,
                runs: Mutex::new(Vec::new()),
                on_run: Mutex::new(None),
            })
        }

        fn set_on_run(&self, f: impl Fn() + Send + Sync + 'static) {
            *self.on_run.lock().unwrap() = Some(Arc::new(f));
        }

        fn unique_runs(&self) -> (usize, usize) {
            let runs = self.runs.lock().unwrap();
            let tids: HashSet<_> = runs.iter().map(|(t, _)| *t).collect();
            let vcpus: HashSet<_> = runs.iter().map(|(_, v)| *v).collect();
            (tids.len(), vcpus.len())
        }
    }

    fn set_exit_zero(regs: &mut Regs) {
        #[cfg(target_arch = "x86_64")]
        {
            regs.orig_rax = 60;
            regs.rax = 60;
            regs.rdi = 0;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            regs.pt.x[8] = rvisor_kernel_arch::arm64::syscall::SYS_EXIT;
            regs.pt.x[0] = 0;
        }
    }

    impl Platform for MockPlatform {
        fn caps(&self) -> PlatformCaps {
            #[cfg(target_arch = "x86_64")]
            let (arch, fp_state) = (
                ArchKind::X86_64,
                rvisor_kernel_arch::x86_64::FXSAVE_FP_LAYOUT,
            );
            #[cfg(not(target_arch = "x86_64"))]
            let (arch, fp_state) = (
                ArchKind::Arm64,
                rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
            );
            PlatformCaps {
                arch,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: false,
                device_mapping: false,
                vcpu_thread_movable: false,
                fp_state,
            }
        }
        fn layout(&self) -> AddressSpaceLayout {
            #[cfg(target_arch = "x86_64")]
            {
                rvisor_kernel_arch::x86_64::X86_64_LAYOUT
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                rvisor_kernel_arch::arm64::ARM64_LAYOUT
            }
        }
        fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
            static NEXT: AtomicUsize = AtomicUsize::new(1);
            Ok(SpaceId(NEXT.fetch_add(1, Ordering::Relaxed) as u64))
        }
        fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
            self.new_vcpus.fetch_add(1, Ordering::AcqRel);
            Ok(cfg.id)
        }
        fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
            self.destroyed_vcpus.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn reset_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
            let call = self.reset_vcpus.fetch_add(1, Ordering::AcqRel);
            match self.reset_mode {
                ResetMode::Ok => Ok(()),
                ResetMode::Unsupported => Err(PlatformError::Unsupported),
                ResetMode::FailOnceThenOk if call == 0 => Err(PlatformError::Backend(5)),
                ResetMode::FailOnceThenOk => Ok(()),
            }
        }
        fn map(
            &self,
            _: SpaceId,
            _: GuestRange,
            _: MapSource,
            _: Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
        fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
            Ok(())
        }
        fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
            Ok(())
        }
        fn run(&self, vcpu: VcpuId, _: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
            self.runs
                .lock()
                .unwrap()
                .push((thread::current().id(), vcpu));
            let hook = self.on_run.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook();
            }
            set_exit_zero(regs);
            Ok(Exit::Syscall)
        }
        fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
            out.fill(0);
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

    struct Harness {
        quiescence: Arc<QuiescenceDomain>,
        tasks: Arc<TaskTables>,
        mm: Arc<MmManager<MockPlatform>>,
        platform: Arc<MockPlatform>,
        spawner: Arc<WardenSpawner<MockPlatform>>,
        kernel: Arc<Kernel>,
        init_tg: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::ThreadGroup>,
        init_owner: rvisor_kernel_table::PrivateOwner<rvisor_kernel_core::kind::Task>,
    }

    impl Harness {
        fn new(mode: TaskPoolMode) -> Self {
            Self::with_reset(mode, ResetMode::Ok)
        }

        fn with_reset(mode: TaskPoolMode, reset_mode: ResetMode) -> Self {
            let _ = crate::runtime::ensure_host_initialized();
            let quiescence = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&quiescence));
            let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
            let platform = MockPlatform::new(reset_mode);
            let mm = Arc::new(
                MmManager::new(
                    &ts,
                    Arc::new(ExtentPool::new()),
                    Arc::clone(&platform),
                    MmConfig::default(),
                )
                .unwrap(),
            );
            let spawner =
                WardenSpawner::with_mode(Arc::clone(&platform), Arc::clone(&quiescence), mode);
            let kernel = Kernel::new(KernelConfig {
                platform: Arc::clone(&platform) as Arc<dyn Platform>,
                mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
                tasks: Arc::clone(&tasks),
                vfs: None,
                net: None,
                spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
                guest_cpu: CpuFeatures::default(),
            });
            let reg = quiescence.register();
            let init_as = mm.create_address_space(&reg).unwrap();
            let init = tasks
                .spawn_init_process(
                    &reg,
                    TaskHandleSet {
                        address_space: init_as,
                        ..TaskHandleSet::default()
                    },
                )
                .unwrap();
            drop(reg);
            Self {
                quiescence,
                tasks,
                mm,
                platform,
                spawner,
                kernel,
                init_tg: init.thread_group,
                init_owner: init.owner,
            }
        }

        fn spawn_child(&self) {
            let reg = self.quiescence.register();
            let child_as = self.mm.create_address_space(&reg).unwrap();
            let child = self
                .tasks
                .clone_process(
                    self.init_tg,
                    false,
                    SigSet::EMPTY,
                    &reg,
                    TaskHandleSet {
                        address_space: child_as,
                        ..TaskHandleSet::default()
                    },
                )
                .unwrap();
            drop(reg);
            self.spawner
                .spawn(
                    Arc::clone(&self.kernel),
                    NewTask {
                        owner: child.owner,
                        thread_group: child.thread_group,
                        address_space: child_as,
                        files: None,
                        fs_ctx: None,
                    },
                )
                .ok()
                .unwrap();
        }

        fn live(&self) -> usize {
            self.spawner.pool.0.lock().unwrap().live
        }

        fn idle(&self) -> usize {
            self.spawner.pool.0.lock().unwrap().idle.len()
        }

        fn wait_idle(&self) {
            let (lock, cv) = &*self.spawner.pool;
            let mut state = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while state.live != 0 {
                let rem = deadline.checked_duration_since(Instant::now());
                assert!(rem.is_some(), "timed out waiting for idle");
                state = cv.wait_timeout(state, rem.unwrap()).unwrap().0;
            }
        }
    }

    #[test]
    fn task_pool_parked_thread_holds_reset_vcpu_and_no_kernel_live_or_quiescence() {
        let h = Harness::with_reset(TaskPoolMode::Default, ResetMode::Ok);
        let base_strong = Arc::strong_count(&h.kernel);
        h.spawn_child();
        h.wait_idle();

        assert_eq!(h.live(), 0);
        assert_eq!(h.idle(), 1);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);
        assert_eq!(Arc::strong_count(&h.kernel), base_strong);
        assert_eq!(h.quiescence.registered_threads(), 0);
        let target = h.quiescence.capture_retire_epoch();
        h.quiescence.wait_until_safe(target);
        h.quiescence.request_park_all();
        assert!(
            h.quiescence
                .wait_all_parked(None, Duration::from_millis(50))
        );
        h.quiescence.unpark_all();

        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.idle(), 0);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);
    }

    #[test]
    fn task_pool_parked_thread_holds_no_vcpu_when_reset_unsupported() {
        let h = Harness::with_reset(TaskPoolMode::Default, ResetMode::Unsupported);
        let base_strong = Arc::strong_count(&h.kernel);
        h.spawn_child();
        h.wait_idle();

        assert_eq!(h.live(), 0);
        assert_eq!(h.idle(), 1);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(Arc::strong_count(&h.kernel), base_strong);
        assert_eq!(h.quiescence.registered_threads(), 0);

        for _ in 0..3 {
            h.spawn_child();
            h.wait_idle();
        }
        assert_eq!(h.platform.unique_runs(), (1, 4));
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 4);
    }

    #[test]
    fn task_pool_reuses_thread_and_vcpu() {
        let h = Harness::with_reset(TaskPoolMode::Default, ResetMode::Ok);
        for _ in 0..4 {
            h.spawn_child();
            h.wait_idle();
        }
        assert_eq!(h.platform.unique_runs(), (1, 1));
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);
        assert_eq!(h.idle(), 1);
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);
    }

    #[test]
    fn task_pool_threads_mode_reuses_thread_with_fresh_vcpu() {
        let h = Harness::with_reset(TaskPoolMode::Threads, ResetMode::Ok);
        for _ in 0..4 {
            h.spawn_child();
            h.wait_idle();
        }
        assert_eq!(h.platform.unique_runs(), (1, 4));
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.idle(), 1);
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 4);
    }

    #[test]
    fn task_pool_reset_error_destroys_vcpu_and_recreates_on_next_task() {
        let h = Harness::with_reset(TaskPoolMode::Default, ResetMode::FailOnceThenOk);
        h.spawn_child();
        h.wait_idle();
        assert_eq!(h.idle(), 1);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);

        h.spawn_child();
        h.wait_idle();
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 2);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 2);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);

        h.spawn_child();
        h.wait_idle();
        assert_eq!(h.platform.unique_runs(), (1, 2));
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 2);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 3);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 2);
    }

    #[test]
    fn task_pool_off_spawns_thread_and_vcpu_per_task() {
        let h = Harness::new(TaskPoolMode::Off);
        for _ in 0..4 {
            h.spawn_child();
            h.wait_idle();
            assert_eq!(h.idle(), 0);
        }
        assert_eq!(h.platform.unique_runs(), (4, 4));
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.platform.reset_vcpus.load(Ordering::Acquire), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 4);
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
    }

    #[test]
    fn task_pool_idle_list_is_bounded() {
        let total = MAX_IDLE_TASK_THREADS + 3;
        let h = Harness::new(TaskPoolMode::Default);
        let barrier = Arc::new(Barrier::new(total));
        h.platform.set_on_run(move || {
            barrier.wait();
        });
        for _ in 0..total {
            h.spawn_child();
        }
        h.wait_idle();

        assert_eq!(h.idle(), MAX_IDLE_TASK_THREADS);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), total);
        assert_eq!(
            h.platform.reset_vcpus.load(Ordering::Acquire),
            MAX_IDLE_TASK_THREADS
        );
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 3);
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), total);
    }

    #[test]
    fn task_pool_join_all_deadline_and_shutdown() {
        let h = Harness::new(TaskPoolMode::Default);
        let b2 = Arc::new(Barrier::new(2));
        h.platform.set_on_run(move || {
            b2.wait();
        });
        h.spawn_child();
        h.spawn_child();
        h.wait_idle();
        assert_eq!(h.idle(), 2);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 2);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);

        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let rel = Arc::clone(&release);
        let ent = Arc::clone(&entered);
        h.platform.set_on_run(move || {
            ent.store(true, Ordering::Release);
            let mut g = rel.0.lock().unwrap();
            while !*g {
                g = rel.1.wait(g).unwrap();
            }
        });
        h.spawn_child();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(h.idle(), 1);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 2);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);

        assert_eq!(h.spawner.join_all(Duration::from_millis(20)), 1);
        assert_eq!(h.idle(), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);

        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.idle(), 0);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 2);
    }

    #[test]
    fn task_pool_panic_on_reused_thread_destroys_vcpu_and_kills_sandbox() {
        let h = Harness::new(TaskPoolMode::Default);
        h.spawn_child();
        h.wait_idle();
        assert_eq!(h.idle(), 1);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);

        h.platform.set_on_run(|| panic!("intentional task panic"));
        h.spawn_child();
        assert_eq!(h.spawner.join_all(Duration::from_secs(5)), 0);
        assert_eq!(h.idle(), 0);
        assert_eq!(h.platform.new_vcpus.load(Ordering::Acquire), 1);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 1);

        let reg = h.quiescence.register();
        assert!(
            h.tasks
                .pending_signals(&h.init_owner, &reg)
                .contains(SIGKILL)
        );
    }

    #[test]
    fn task_pool_drop_without_join_lets_parked_threads_exit() {
        let h = Harness::new(TaskPoolMode::Default);
        let b2 = Arc::new(Barrier::new(2));
        h.platform.set_on_run(move || {
            b2.wait();
        });
        h.spawn_child();
        h.spawn_child();
        h.wait_idle();
        assert_eq!(h.idle(), 2);
        assert_eq!(h.platform.destroyed_vcpus.load(Ordering::Acquire), 0);

        let platform = Arc::clone(&h.platform);
        let handles = std::mem::take(&mut *h.spawner.threads.lock().unwrap());
        assert_eq!(handles.len(), 2);
        drop(h);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !handles.iter().all(JoinHandle::is_finished) {
            assert!(
                Instant::now() < deadline,
                "parked threads did not exit on drop"
            );
            thread::sleep(Duration::from_millis(1));
        }
        for jh in handles {
            jh.join().unwrap();
        }
        assert_eq!(platform.destroyed_vcpus.load(Ordering::Acquire), 2);
    }
}
