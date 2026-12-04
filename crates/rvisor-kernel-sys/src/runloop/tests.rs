use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::{
    KernelSigAction, SIGCONT, SIGKILL, SIGSTOP, SIGTRAP, SIGUSR2, SIGWINCH, SigInfo, SigSet,
};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, FpStateLayout, Regs as PlatformRegs};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use rvisor_kernel_task::{ForkOptions, GroupStop, SignalDisposition, TaskHandleSet, TaskTables};

use super::RunLoopStats;
use super::stop::{STOPPED_WAIT_ITERS, wait_while_stopped};

#[repr(C, align(4096))]
struct AtomicPage([AtomicU64; PAGE_SIZE / 8]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self(core::array::from_fn(|_| AtomicU64::new(0)))
    }
}

struct TestHost {
    start: Instant,
    next_region_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<AtomicPage>>>>,
}

impl TestHost {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            next_region_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for TestHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let page_count = len.div_ceil(PAGE_SIZE);
        let actual_len = page_count
            .checked_mul(PAGE_SIZE)
            .ok_or(HostError::OutOfMemory)?;
        let mut pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            pages.push(AtomicPage::new_zeroed());
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_region_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, arc);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _backing: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .map(|_| ())
            .ok_or(HostError::InvalidArgument)
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _offset: usize,
        _len: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _offset: usize,
        _len: usize,
        _out_bitmap: &mut [u64],
    ) -> Result<usize, HostError> {
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_700_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<TestHost> = OnceLock::new();
    let host = HOST.get_or_init(TestHost::new);
    let _ = init_host(host);
}

struct StubStoppedPlatform;

impl Platform for StubStoppedPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: FpStateLayout {
                size: 528,
                align: 16,
                feature_mask: 0,
            },
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(1))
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
        _source: MapSource,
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
        unreachable!("wait_while_stopped unit tests do not execute guest code")
    }

    fn get_fp_state(&self, _vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        out.fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

fn handles() -> TaskHandleSet {
    TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(1, 1),
        ..TaskHandleSet::default()
    }
}

#[test]
fn wait_while_stopped_no_spin_on_caught_unblocked_sigcont_in_ptrace_stop() {
    ensure_test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let mut child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;
    tasks.ptrace_traceme(tg).unwrap();

    let initial_mask = SigSet::of(SIGUSR2);
    tasks.set_blocked_mask(&mut child.owner, initial_mask);
    let cont_handler = 0x0040_6000u64;
    tasks
        .sigaction(
            tg,
            SIGCONT,
            Some(KernelSigAction {
                handler: cont_handler,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &thread,
        )
        .unwrap();

    // Queue caught, unblocked SIGCONT before entering a ptrace stop (which does not
    // consume SIGCONT and is not ended by it).
    tasks
        .queue_task_signal(child.task, SIGCONT, SigInfo::default(), &thread)
        .unwrap();
    assert!(
        tasks
            .pending_signals(&child.owner, &thread)
            .contains(SIGCONT)
    );

    let platform = StubStoppedPlatform;
    let vcpu = VcpuId(1);
    let mut stats = RunLoopStats::default();
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let init_tg = init.thread_group;
    let child_handle = child.task;

    STOPPED_WAIT_ITERS.with(|c| c.set(0));
    let (owner, iters) = thread::scope(|s| {
        let coord = s.spawn(move || {
            let coord_thread = domain_bg.register();
            let wait_blocked = || {
                let dl = Instant::now() + Duration::from_secs(5);
                while !tasks_bg.waiters().is_in_interruptible_wait(child_handle) {
                    assert!(
                        Instant::now() < dl,
                        "timed out waiting for ptrace-stopped task to block"
                    );
                    thread::yield_now();
                }
            };

            wait_blocked();
            assert!(tasks_bg.is_group_stopped(tg));

            // While stopped, the task's real `blocked_mask` / `held_mask` stays intact
            // (never overwritten with a synthetic `stop_wait_mask`), so an unblocked
            // default-ignored signal (`SIGWINCH`) is dropped (`Ok(false)`), not queued.
            assert!(
                !tasks_bg
                    .queue_group_signal(tg, SIGWINCH, SigInfo::default(), &coord_thread)
                    .unwrap(),
                "blocked_mask must remain intact while stopped so ignored SIGWINCH is not queued"
            );

            // STW park still works cleanly and observes the real `blocked_mask`.
            tasks_bg.request_stop_all();
            assert!(tasks_bg.wait_all_parked(Some(&coord_thread), Duration::from_secs(5)));
            {
                let claim = tasks_bg
                    .try_claim_task(child_handle)
                    .expect("stopped task claimable during STW");
                assert_eq!(
                    tasks_bg.private_state_claimed(&claim).blocked_sigset(),
                    initial_mask
                );
            }
            tasks_bg.unpark_all();
            wait_blocked();

            // Hold the task in the ptrace stop with caught, unblocked SIGCONT pending.
            thread::sleep(Duration::from_millis(30));
            assert!(tasks_bg.is_group_stopped(tg));

            // Resume via PTRACE_CONT.
            tasks_bg
                .ptrace_cont(init_tg, tg, 0, false, &coord_thread)
                .unwrap();
        });

        let returned_owner = wait_while_stopped(
            &platform,
            vcpu,
            &tasks,
            child.owner,
            tg,
            &mut thread,
            &mut stats,
            SIGTRAP,
            None,
            true,
        )
        .unwrap();
        let iters = STOPPED_WAIT_ITERS.with(|c| c.get());
        coord.join().unwrap();
        (returned_owner, iters)
    });

    assert!(
        iters <= 6,
        "wait_while_stopped must block instead of spinning on caught, unblocked SIGCONT (got {iters} iterations)"
    );
    assert!(stats.stop_parks >= 1);
    assert_eq!(tasks.blocked_mask(&owner), initial_mask);
    assert!(
        tasks.pending_signals(&owner, &thread).contains(SIGCONT),
        "caught, unblocked SIGCONT must remain pending after ptrace stop"
    );
    let delivered = tasks
        .dequeue_deliverable_signal(&owner, &thread)
        .expect("SIGCONT must be deliverable after PTRACE_CONT");
    assert_eq!(delivered.signo, SIGCONT);
    assert_eq!(delivered.disposition, SignalDisposition::Caught);
    assert_eq!(delivered.action.handler, cont_handler);

    tasks.exit_task(owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn wait_while_stopped_does_not_eat_caught_sigcont_when_sigstop_pending() {
    ensure_test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;
    tasks.ptrace_traceme(tg).unwrap();
    let t2 = tasks
        .clone_thread(tg, SigSet::EMPTY, &thread, handles())
        .unwrap();

    let cont_handler = 0x0040_6400u64;
    tasks
        .sigaction(
            tg,
            SIGCONT,
            Some(KernelSigAction {
                handler: cont_handler,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &thread,
        )
        .unwrap();

    // Queue caught, unblocked SIGCONT to sibling t2, then leader enters ptrace stop
    // (setting GROUP_STOPPED and queuing task-directed SIGSTOP on t2 without discarding SIGCONT).
    tasks
        .queue_task_signal(t2.task, SIGCONT, SigInfo::default(), &thread)
        .unwrap();
    assert_eq!(
        tasks.enter_task_group_stop(tg, child.task, SIGTRAP, false, &thread),
        GroupStop::Started
    );
    let pending = tasks.pending_signals(&t2.owner, &thread);
    assert!(pending.contains(SIGCONT));
    assert!(pending.contains(SIGSTOP));

    let platform = StubStoppedPlatform;
    let vcpu = VcpuId(2);
    let mut stats = RunLoopStats::default();
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let init_tg = init.thread_group;
    let t2_handle = t2.task;

    STOPPED_WAIT_ITERS.with(|c| c.set(0));
    let (owner, iters) = thread::scope(|s| {
        let coord = s.spawn(move || {
            let coord_thread = domain_bg.register();
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(t2_handle) {
                assert!(
                    Instant::now() < dl,
                    "timed out waiting for t2 to block in wait_while_stopped"
                );
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(30));
            tasks_bg
                .ptrace_cont(init_tg, tg, 0, false, &coord_thread)
                .unwrap();
        });

        let returned_owner = wait_while_stopped(
            &platform,
            vcpu,
            &tasks,
            t2.owner,
            tg,
            &mut thread,
            &mut stats,
            SIGSTOP,
            None,
            true,
        )
        .unwrap();
        let iters = STOPPED_WAIT_ITERS.with(|c| c.get());
        coord.join().unwrap();
        (returned_owner, iters)
    });

    assert!(
        iters <= 4,
        "wait_while_stopped must not spin when both SIGCONT and SIGSTOP are pending (got {iters})"
    );
    assert!(
        tasks.pending_signals(&owner, &thread).contains(SIGCONT),
        "SIGSTOP pending during stopped wait must NOT silently consume caught, unblocked SIGCONT"
    );
    let delivered = tasks
        .dequeue_deliverable_signal(&owner, &thread)
        .expect("SIGCONT must still be deliverable after PTRACE_CONT");
    assert_eq!(delivered.signo, SIGCONT);
    assert_eq!(delivered.disposition, SignalDisposition::Caught);
    assert_eq!(delivered.action.handler, cont_handler);

    tasks.exit_task(owner, 0, &thread);
    tasks.exit_task(child.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn wait_while_stopped_wakes_on_sigkill_and_job_control_sigcont() {
    ensure_test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let platform = StubStoppedPlatform;

    // 1. Job-control stop (`is_ptrace = false`) wakes immediately on SIGCONT.
    let child1 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg1 = child1.thread_group;
    let c1_handle = child1.task;
    tasks
        .queue_group_signal(tg1, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let stop_sig = tasks
        .dequeue_deliverable_signal(&child1.owner, &thread)
        .expect("SIGSTOP deliverable");
    assert_eq!(stop_sig.signo, SIGSTOP);
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let mut stats = RunLoopStats::default();
    let c1_owner = thread::scope(|s| {
        let coord = s.spawn(move || {
            let coord_thread = domain_bg.register();
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(c1_handle) {
                assert!(Instant::now() < dl);
                thread::yield_now();
            }
            tasks_bg
                .queue_group_signal(tg1, SIGCONT, SigInfo::default(), &coord_thread)
                .unwrap();
        });
        let owner = wait_while_stopped(
            &platform,
            VcpuId(3),
            &tasks,
            child1.owner,
            tg1,
            &mut thread,
            &mut stats,
            SIGSTOP,
            None,
            false,
        )
        .unwrap();
        coord.join().unwrap();
        owner
    });
    assert!(!tasks.is_group_stopped(tg1));

    // 2. Stopped wait wakes immediately on SIGKILL.
    let child2 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg2 = child2.thread_group;
    let c2_handle = child2.task;
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let c2_owner = thread::scope(|s| {
        let coord = s.spawn(move || {
            let coord_thread = domain_bg.register();
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(c2_handle) {
                assert!(Instant::now() < dl);
                thread::yield_now();
            }
            tasks_bg
                .queue_group_signal(tg2, SIGKILL, SigInfo::default(), &coord_thread)
                .unwrap();
        });
        let owner = wait_while_stopped(
            &platform,
            VcpuId(4),
            &tasks,
            child2.owner,
            tg2,
            &mut thread,
            &mut stats,
            SIGSTOP,
            None,
            true,
        )
        .unwrap();
        coord.join().unwrap();
        owner
    });
    assert!(tasks.pending_signals(&c2_owner, &thread).contains(SIGKILL));

    tasks.exit_task(c2_owner, 0, &thread);
    tasks.exit_task(c1_owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}
