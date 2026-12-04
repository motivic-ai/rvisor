use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_ONSTACK, SA_RESTORER, SA_SIGINFO, SIG_BLOCK, SIG_IGN, SIGPIPE, SIGTERM,
    SIGUSR1, SIGUSR2, SS_DISABLE, SS_ONSTACK, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, with_scoped_host};
use rvisor_kernel_table::{Handle, QuiescenceDomain};

use super::{TaskHandleSet, TaskTables};
use crate::process::ForkOptions;
use crate::resources::{RLIMIT_NOFILE, RLimit};
use crate::signal::{MINSIGSTKSZ_ARM64, SignalActionTable};

#[repr(C, align(4096))]
struct TestPage([AtomicU8; 4096]);

struct ScopedUnitHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<TestPage>>>>,
}

impl ScopedUnitHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for ScopedUnitHost {
    fn page_size(&self) -> usize {
        4096
    }
    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages = len.div_ceil(4096);
        let mut vec = Vec::with_capacity(pages);
        for _ in 0..pages {
            vec.push(TestPage([const { AtomicU8::new(0) }; 4096]));
        }
        let arc = Arc::new(vec);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, arc);
        Ok(HostRegion {
            id,
            base,
            len: pages * 4096,
        })
    }
    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }
    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }
    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }
    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }
    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        Ok(0)
    }
    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }
    fn monotonic_nanos(&self) -> u64 {
        1_000
    }
    fn boottime_nanos(&self) -> u64 {
        1_000
    }
    fn realtime_nanos(&self) -> u64 {
        1_000
    }
    fn write_console(&self, _: &[u8]) {}
}

#[test]
fn sigaltstack_linux_boundaries_and_ss_onstack_input() {
    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let spawned = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let mut owner = spawned.owner;

        let ss_sp = 0x5000_0000u64;
        let ss_size = MINSIGSTKSZ_ARM64 * 2;
        let ss_top = ss_sp + ss_size;

        // 1. Input `SS_ONSTACK` is accepted (ignored on input per Linux/POSIX) and enables the stack.
        let old = tasks
            .sigaltstack(
                &mut owner,
                Some(SignalStack {
                    sp: ss_sp,
                    flags: SS_ONSTACK,
                    _pad: 0,
                    size: ss_size,
                }),
                0x7000_0000,
            )
            .unwrap();
        assert_eq!(old.flags, SS_DISABLE);

        // Stored flags must NOT persist SS_ONSTACK when queried off-stack.
        let off_q = tasks.sigaltstack(&mut owner, None, 0x7000_0000).unwrap();
        assert_eq!(off_q.sp, ss_sp);
        assert_eq!(off_q.size, ss_size);
        assert_eq!(off_q.flags, 0);

        // 2. Descending-stack half-open boundary `(ss_sp, ss_sp + ss_size]`:
        //    - `sp == ss_sp` is NOT on stack.
        let at_base = tasks.sigaltstack(&mut owner, None, ss_sp).unwrap();
        assert_eq!(at_base.flags & SS_ONSTACK, 0, "sp == ss_sp is not on stack");

        //    - `sp == ss_sp + 1` IS on stack.
        let above_base = tasks.sigaltstack(&mut owner, None, ss_sp + 1).unwrap();
        assert_eq!(above_base.flags & SS_ONSTACK, SS_ONSTACK);

        //    - `sp == ss_sp + ss_size` IS on stack (initial top of descending stack).
        let at_top = tasks.sigaltstack(&mut owner, None, ss_top).unwrap();
        assert_eq!(
            at_top.flags & SS_ONSTACK,
            SS_ONSTACK,
            "sp == ss_sp + ss_size must report SS_ONSTACK"
        );

        //    - `sp == ss_sp + ss_size + 1` is NOT on stack.
        let past_top = tasks.sigaltstack(&mut owner, None, ss_top + 1).unwrap();
        assert_eq!(past_top.flags & SS_ONSTACK, 0);

        // 3. Modifying (including `SS_DISABLE`) while at `sp == ss_sp + ss_size` fails with EPERM.
        assert_eq!(
            tasks.sigaltstack(
                &mut owner,
                Some(SignalStack {
                    sp: 0,
                    flags: SS_DISABLE,
                    _pad: 0,
                    size: 0,
                }),
                ss_top,
            ),
            Err(Errno::EPERM)
        );

        // 4. `SS_DISABLE | SS_ONSTACK` is invalid (`EINVAL`); undersized `SS_ONSTACK` -> `ENOMEM`.
        assert_eq!(
            tasks.sigaltstack(
                &mut owner,
                Some(SignalStack {
                    sp: ss_sp,
                    flags: SS_DISABLE | SS_ONSTACK,
                    _pad: 0,
                    size: ss_size,
                }),
                ss_sp,
            ),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            tasks.sigaltstack(
                &mut owner,
                Some(SignalStack {
                    sp: ss_sp,
                    flags: SS_ONSTACK,
                    _pad: 0,
                    size: MINSIGSTKSZ_ARM64 - 1,
                }),
                ss_sp,
            ),
            Err(Errno::ENOMEM)
        );

        // 5. Disabling at `sp == ss_sp` (off-stack boundary) succeeds.
        let prev = tasks
            .sigaltstack(
                &mut owner,
                Some(SignalStack {
                    sp: 0,
                    flags: SS_DISABLE,
                    _pad: 0,
                    size: 0,
                }),
                ss_sp,
            )
            .unwrap();
        assert_eq!(prev.flags, 0);
        let after_disable = tasks.sigaltstack(&mut owner, None, ss_top).unwrap();
        assert_eq!(after_disable.flags, SS_DISABLE);
    });
}

#[test]
fn process_snapshot_state_round_trips_and_refuses_what_it_cannot_describe() {
    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let init = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let mut owner = init.owner;
        let tg = init.thread_group;

        let term = KernelSigAction {
            handler: 0x40_1000,
            flags: SA_RESTORER | SA_ONSTACK | SA_SIGINFO,
            restorer: 0x40_2000,
            mask: SigSet::of(SIGUSR1),
        };
        tasks.sigaction(tg, SIGTERM, Some(term), &thread).unwrap();
        let ignore = KernelSigAction {
            handler: SIG_IGN,
            ..KernelSigAction::default()
        };
        tasks.sigaction(tg, SIGPIPE, Some(ignore), &thread).unwrap();

        let blocked = SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0 | SigSet::of(40).0);
        tasks
            .sigprocmask(&mut owner, SIG_BLOCK, Some(blocked))
            .unwrap();
        tasks
            .queue_task_signal(init.task, SIGUSR1, SigInfo::default(), &thread)
            .unwrap();
        let payload = |byte: u8| SigInfo {
            code: -1,
            fields: [byte; 112],
            ..SigInfo::default()
        };
        tasks
            .queue_group_signal(tg, SIGUSR2, payload(1), &thread)
            .unwrap();
        tasks
            .queue_group_signal(tg, 40, payload(2), &thread)
            .unwrap();
        tasks
            .queue_group_signal(tg, 40, payload(3), &thread)
            .unwrap();
        let nofile = RLimit { cur: 77, max: 99 };
        tasks.set_rlimit(tg, RLIMIT_NOFILE, nofile).unwrap();
        tasks.set_dumpable(tg, 0).unwrap();
        tasks.set_comm(init.task, b"snapshotted");
        tasks.set_pdeathsig(init.task, SIGUSR1).unwrap();
        tasks.set_child_subreaper(tg, true).unwrap();

        let state = tasks
            .capture_process_snapshot_state(&thread, init.task)
            .unwrap();
        assert_eq!(state.actions.len(), 2);
        assert_eq!(state.task_pending.len(), 1);
        assert_eq!(state.group_pending.len(), 3);

        let restored = TaskTables::new(Arc::clone(&domain)).unwrap();
        let init2 = restored
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let mut owner2 = init2.owner;
        restored.set_blocked_mask(&mut owner2, blocked);
        restored
            .restore_process_snapshot_state(&owner2, &thread, &state)
            .unwrap();
        assert_eq!(
            restored.capture_process_snapshot_state(&thread, init2.task),
            Ok(state.clone())
        );

        let tg2 = init2.thread_group;
        assert_eq!(restored.sigaction(tg2, SIGTERM, None, &thread), Ok(term));
        assert_eq!(restored.rlimit(tg2, RLIMIT_NOFILE), Ok(nofile));
        assert_eq!(&restored.comm(init2.task)[..12], b"snapshotted\0");
        assert_eq!(restored.pending_signals(&owner2, &thread), blocked);
        assert!(!restored.has_deliverable_signal(&owner2, &thread));

        restored.set_blocked_mask(&mut owner2, SigSet::EMPTY);
        let mut delivered = Vec::new();
        while let Some(sig) = restored.dequeue_deliverable_signal(&owner2, &thread) {
            delivered.push((sig.signo, sig.info.fields[0], sig.from_group_queue));
        }
        assert_eq!(
            delivered,
            [
                (SIGUSR1, 0, false),
                (SIGUSR2, 1, true),
                (40, 2, true),
                (40, 3, true)
            ]
        );

        let corrupt = |f: fn(&mut crate::snapshot::ProcessSnapshotState)| {
            let mut bad = state.clone();
            f(&mut bad);
            restored.restore_process_snapshot_state(&owner2, &thread, &bad)
        };
        assert_eq!(
            corrupt(|s| s.limits[RLIMIT_NOFILE as usize].cur = 100),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            corrupt(|s| s.limits[RLIMIT_NOFILE as usize].max = u64::MAX),
            Err(Errno::EINVAL)
        );
        assert_eq!(corrupt(|s| s.dumpable = 3), Err(Errno::EINVAL));
        assert_eq!(corrupt(|s| s.next_tid = u32::MAX), Err(Errno::EINVAL));

        let child = tasks
            .fork_process(&owner, ForkOptions::default(), &thread)
            .unwrap();
        tasks.exit_task(child.owner, 0, &thread);
        assert_eq!(
            tasks.capture_process_snapshot_state(&thread, init.task),
            Err("the process has child processes it has not reaped")
        );
    });
}

#[test]
fn signalfd_wq_teardown_tombstone_prevents_concurrent_alloc_leak() {
    assert!(!TaskTables::SIGNALFD_WQ_CLOSED.is_valid());
    assert_ne!(TaskTables::SIGNALFD_WQ_CLOSED, Handle::INVALID);

    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    let host = HOST.get_or_init(ScopedUnitHost::new);
    with_scoped_host(host, || {
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let baseline_queues = tasks.wait_table().queues_table().stats().live_rows;

        // Deterministic check: once `teardown_signal_handlers` swaps the cell, a
        // concurrent caller holding the cell (or re-entering before row reclamation)
        // observes `SIGNALFD_WQ_CLOSED`, fails its `Handle::INVALID` CAS, and
        // cannot publish a leaked `WaitQueue`.
        let sh = tasks
            .alloc_signal_handlers(SignalActionTable::default(), &thread)
            .unwrap();
        let cell = tasks
            .sh_signalfd_wq
            .get_guarded(&tasks.signal_handlers, sh)
            .expect("fresh SignalHandlers cell");
        tasks.teardown_signal_handlers(sh, &thread, &mut |_| {});
        assert_eq!(cell.load(Ordering::Acquire), TaskTables::SIGNALFD_WQ_CLOSED);
        let leaked_wq = tasks.wait_table().create_queue(&thread).unwrap();
        assert_eq!(
            cell.compare_exchange(
                Handle::INVALID,
                leaked_wq,
                Ordering::AcqRel,
                Ordering::Acquire
            ),
            Err(TaskTables::SIGNALFD_WQ_CLOSED)
        );
        assert!(tasks.wait_table().destroy_queue(leaked_wq, &thread));
        assert_eq!(
            tasks.ensure_signalfd_wait_queue(sh, &thread),
            Err(HostError::NotFound)
        );
        assert_eq!(
            tasks.wait_table().queues_table().stats().live_rows,
            baseline_queues
        );

        // Multi-threaded race: hammer `ensure_signalfd_wait_queue` concurrently with
        // `teardown_signal_handlers` across many rows and verify zero leaked queues.
        for _ in 0..200 {
            let sh = tasks
                .alloc_signal_handlers(SignalActionTable::default(), &thread)
                .unwrap();
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let tasks_ref = &tasks;
                let domain_ref = &domain;
                let barrier_ref = &barrier;
                s.spawn(move || {
                    with_scoped_host(host, || {
                        let t2 = domain_ref.register();
                        barrier_ref.wait();
                        let _ = tasks_ref.ensure_signalfd_wait_queue(sh, &t2);
                    });
                });
                barrier.wait();
                tasks.teardown_signal_handlers(sh, &thread, &mut |_| {});
            });
        }
        assert_eq!(
            tasks.wait_table().queues_table().stats().live_rows,
            baseline_queues,
            "concurrent ensure_signalfd_wait_queue vs teardown must never leak a WaitQueue"
        );
    });
}

#[test]
fn sigcont_sig_ign_during_continue_report_discards_in_flight_sigcont() {
    use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP};
    use rvisor_kernel_table::held_lock_count;

    use crate::process::GroupStop;

    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    let host = HOST.get_or_init(ScopedUnitHost::new);
    with_scoped_host(host, || {
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let init = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let mut child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        let child_tg = child.thread_group;

        // Install a caught SIGCONT handler and block SIGCONT on the child so that
        // even after SIG_IGN is installed, `queue_group_signal_locked` would still
        // queue SIGCONT (for `sigwait`) unless `discarded_since` caught the flush.
        let caught = KernelSigAction {
            handler: 0x40_1000,
            ..KernelSigAction::default()
        };
        tasks
            .sigaction(child_tg, SIGCONT, Some(caught), &thread)
            .unwrap();
        tasks
            .sigprocmask(&mut child.owner, SIG_BLOCK, Some(SigSet::of(SIGCONT)))
            .unwrap();

        assert_eq!(
            tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
            GroupStop::Started
        );
        assert!(tasks.is_group_stopped(child_tg));

        // Hold right after `report_group_continued` and install `SIG_IGN` for `SIGCONT`
        // from a second thread before the sender re-acquires `tg_guard`.
        let tasks_clone = Arc::clone(&tasks);
        let domain_clone = Arc::clone(&domain);
        super::AFTER_CONTINUE_REPORT_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move || {
                std::thread::scope(|s| {
                    s.spawn(move || {
                        with_scoped_host(host, || {
                            let t2 = domain_clone.register();
                            let ign = KernelSigAction {
                                handler: SIG_IGN,
                                ..KernelSigAction::default()
                            };
                            tasks_clone
                                .sigaction(child_tg, SIGCONT, Some(ign), &t2)
                                .unwrap();
                        });
                    });
                });
            }));
        });

        let queued = tasks
            .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread)
            .unwrap();
        assert!(
            !queued,
            "in-flight SIGCONT must be discarded when sigaction installs SIG_IGN between report and queue"
        );
        assert!(!tasks.is_group_stopped(child_tg));
        assert!(
            !tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGCONT),
            "SIGCONT must not be left pending after sigaction(SIGCONT, SIG_IGN)"
        );
        assert_eq!(held_lock_count(), 0);
    });
}

#[test]
fn stop_signal_to_exiting_group_preserves_pending_sigcont_and_stop_generation() {
    use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP, SIGTSTP};
    use rvisor_kernel_table::held_lock_count;

    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let init = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let mut child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        let child_tg = child.thread_group;

        let caught = KernelSigAction {
            handler: 0x40_1000,
            ..KernelSigAction::default()
        };
        tasks
            .sigaction(child_tg, SIGCONT, Some(caught), &thread)
            .unwrap();
        tasks
            .sigprocmask(&mut child.owner, SIG_BLOCK, Some(SigSet::of(SIGCONT)))
            .unwrap();

        assert_eq!(
            tasks.queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread),
            Ok(true)
        );
        assert!(
            tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGCONT)
        );

        let stop_gen_before = tasks.stop_generation(child_tg);
        tasks.initiate_group_exit(child_tg, 0);

        assert_eq!(
            tasks.queue_group_signal(child_tg, SIGTSTP, SigInfo::default(), &thread),
            Ok(false)
        );
        assert_eq!(
            tasks.queue_group_signal(child_tg, SIGSTOP, SigInfo::default(), &thread),
            Ok(false)
        );

        let pending = tasks.pending_signals(&child.owner, &thread);
        assert!(
            pending.contains(SIGCONT),
            "stop signals to an exiting group must not discard pending SIGCONT"
        );
        assert!(!pending.contains(SIGTSTP));
        assert!(!pending.contains(SIGSTOP));
        assert_eq!(
            tasks.stop_generation(child_tg),
            stop_gen_before,
            "stop signals to an exiting group must not advance stop_generation"
        );
        assert_eq!(held_lock_count(), 0);
    });
}

#[test]
fn force_task_signal_runs_job_control_preparation() {
    use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP, SIGTSTP};
    use rvisor_kernel_table::{DeferredList, held_lock_count};

    use crate::process::{GroupStop, WCONTINUED, WNOHANG, wifcontinued};

    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
        let domain = QuiescenceDomain::new();
        let mut thread = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let init = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let mut child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        let child_tg = child.thread_group;

        // 1. Forcing SIGTSTP must flush pending SIGCONT.
        let caught = KernelSigAction {
            handler: 0x40_1000,
            ..KernelSigAction::default()
        };
        tasks
            .sigaction(child_tg, SIGCONT, Some(caught), &thread)
            .unwrap();
        tasks
            .sigprocmask(&mut child.owner, SIG_BLOCK, Some(SigSet::of(SIGCONT)))
            .unwrap();
        assert_eq!(
            tasks.queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread),
            Ok(true)
        );
        assert!(
            tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGCONT)
        );

        assert_eq!(
            tasks.force_task_signal(&mut child.owner, SIGTSTP, SigInfo::default(), &thread),
            Ok(true)
        );
        let pending = tasks.pending_signals(&child.owner, &thread);
        assert!(
            !pending.contains(SIGCONT),
            "forced SIGTSTP must discard pending SIGCONT"
        );
        assert!(pending.contains(SIGTSTP));
        let dequeued = tasks
            .dequeue_deliverable_signal(&child.owner, &thread)
            .expect("forced SIGTSTP deliverable");
        assert_eq!(dequeued.signo, SIGTSTP);

        // 2. Forcing SIGCONT on a stopped group with pending SIGTSTP must end the
        //    group stop, discard pending SIGTSTP, and report WCONTINUED to parent.
        assert_eq!(
            tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
            GroupStop::Started
        );
        assert_eq!(
            tasks.queue_group_signal(child_tg, SIGTSTP, SigInfo::default(), &thread),
            Ok(true)
        );
        assert!(
            tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGTSTP)
        );

        assert_eq!(
            tasks.force_task_signal(&mut child.owner, SIGCONT, SigInfo::default(), &thread),
            Ok(true)
        );
        assert!(
            !tasks.is_group_stopped(child_tg),
            "forced SIGCONT must end active group stop"
        );
        assert!(
            !tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGTSTP),
            "forced SIGCONT must discard pending SIGTSTP"
        );
        let mut deferred = DeferredList::new();
        let waited = tasks
            .wait_for_child(
                &init.owner,
                -1,
                WNOHANG | WCONTINUED,
                &mut thread,
                &mut deferred,
            )
            .unwrap()
            .expect("parent must observe WCONTINUED after forced SIGCONT");
        assert!(wifcontinued(waited.wstatus));
        assert_eq!(held_lock_count(), 0);
    });
}

#[test]
fn stale_delayed_continue_report_does_not_resurrect_wcontinued_or_sigchld() {
    use rvisor_kernel_abi::signal::{SIGCHLD, SIGCONT, SIGSTOP};
    use rvisor_kernel_table::{DeferredList, held_lock_count};

    use crate::process::{GroupStop, WCONTINUED, WNOHANG, wifcontinued};

    static HOST: OnceLock<ScopedUnitHost> = OnceLock::new();
    with_scoped_host(HOST.get_or_init(ScopedUnitHost::new), || {
        let domain = QuiescenceDomain::new();
        let mut thread = domain.register();
        let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
        let init = tasks
            .spawn_init_process(&thread, TaskHandleSet::default())
            .unwrap();
        let child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        let child_tg = child.thread_group;

        // Install a caught SIGCHLD handler on parent so SIGCHLD is queued and inspectable.
        let caught = KernelSigAction {
            handler: 0x40_2000,
            ..KernelSigAction::default()
        };
        tasks
            .sigaction(init.thread_group, SIGCHLD, Some(caught), &thread)
            .unwrap();

        // Cycle 1: stop (epoch 1) -> continue (epoch 2).
        assert_eq!(
            tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
            GroupStop::Started
        );
        let _ = tasks
            .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread)
            .unwrap();
        let epoch_period_1 = tasks
            .tg_signal_lock
            .read(&tasks.thread_groups, child_tg)
            .unwrap()
            .read(&tasks.tg_sig_state)
            .stop_continue_epoch;
        assert_eq!(epoch_period_1, 2);

        // Cycle 2: stop (epoch 3) -> continue (epoch 4).
        assert_eq!(
            tasks.enter_group_stop(child_tg, SIGSTOP, false, &thread),
            GroupStop::Started
        );
        let _ = tasks
            .queue_group_signal(child_tg, SIGCONT, SigInfo::default(), &thread)
            .unwrap();
        let epoch_period_2 = tasks
            .tg_signal_lock
            .read(&tasks.thread_groups, child_tg)
            .unwrap()
            .read(&tasks.tg_sig_state)
            .stop_continue_epoch;
        assert_eq!(epoch_period_2, 4);

        // Parent consumes both WCONTINUED and SIGCHLD from cycle 2.
        let mut deferred = DeferredList::new();
        let waited = tasks
            .wait_for_child(
                &init.owner,
                -1,
                WNOHANG | WCONTINUED,
                &mut thread,
                &mut deferred,
            )
            .unwrap()
            .expect("parent must observe cycle-2 WCONTINUED");
        assert!(wifcontinued(waited.wstatus));
        let sig = tasks
            .dequeue_deliverable_signal(&init.owner, &thread)
            .expect("parent must receive SIGCHLD");
        assert_eq!(sig.signo, SIGCHLD);
        assert!(
            !tasks
                .pending_signals(&init.owner, &thread)
                .contains(SIGCHLD)
        );
        assert!(
            tasks
                .wait_for_child(
                    &init.owner,
                    -1,
                    WNOHANG | WCONTINUED,
                    &mut thread,
                    &mut deferred,
                )
                .unwrap()
                .is_none()
        );

        // Delayed continue report from running period 1 arrives now: child is
        // currently running (`stopped == 0`), but its epoch has moved on to 4.
        tasks.report_group_continued(child_tg, epoch_period_1, &thread);

        assert!(
            tasks
                .wait_for_child(
                    &init.owner,
                    -1,
                    WNOHANG | WCONTINUED,
                    &mut thread,
                    &mut deferred,
                )
                .unwrap()
                .is_none(),
            "stale delayed continue report must not resurrect WAIT_EVENT_CONTINUED"
        );
        assert!(
            !tasks
                .pending_signals(&init.owner, &thread)
                .contains(SIGCHLD),
            "stale delayed continue report must not queue an extra SIGCHLD"
        );
        assert_eq!(held_lock_count(), 0);
    });
}
