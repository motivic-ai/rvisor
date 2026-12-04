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
    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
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
