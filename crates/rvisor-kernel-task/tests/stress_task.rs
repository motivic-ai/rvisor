#![forbid(unsafe_code)]

//! Multi-threaded stress and edge-case tests for `rvisor-kernel-task` (R4 + R6).

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    FIRST_RT_SIGNAL, KernelSigAction, SA_RESTART, SEGV_MAPERR, SIG_BLOCK, SIG_DFL, SIG_IGN,
    SIGCHLD, SIGKILL, SIGSEGV, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, SS_DISABLE, SS_ONSTACK,
    SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_arch::arm64::{FpState, Regs, UserPtRegs};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, FdTable, FsContext, Namespace, Task, ThreadGroup,
};
use rvisor_kernel_table::{
    DeferredList, GlobalLock, Handle, OwnershipState, Plain, QuiescenceDomain, RegisteredThread,
};
use rvisor_kernel_task::{
    ClockId, DefaultSignalAction, DeferredAction, SignalDisposition, StopTheWorldCoordinator,
    TaskFpState, TaskGeneralRegs, TaskHandleSet, TaskTables, WAIT_FLAG_EXCLUSIVE, WaitKind,
    WaitResult, WakeKind,
};

/// Multi-threaded group signal delivery: when two threads in one thread group
/// block SIGUSR1 and one unblocked thread sleeps in an interruptible wait,
/// `queue_group_signal` wakes the unblocked thread; `SIGKILL` wakes ALL threads.
#[test]
fn stress_multithreaded_group_signal_routing_and_sigkill_broadcast() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    let t0 = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let tg = t0.thread_group;
    let t1 = tasks
        .clone_thread(
            tg,
            SigSet::of(SIGUSR1),
            &main_thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    let t2 = tasks
        .clone_thread(
            tg,
            SigSet::of(SIGUSR1),
            &main_thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    assert_eq!(tasks.thread_group_live_tasks(tg), Some(3));

    let unblocked_h = t0.task;
    let blocked1_h = t1.task;
    let blocked2_h = t2.task;

    let spawn_sleeper = |owner, task_h| {
        let tasks = Arc::clone(&tasks);
        let domain = Arc::clone(&domain);
        thread::spawn(move || {
            let mut reg = domain.register();
            let ticket = tasks.prepare_wait(task_h);
            let res =
                tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Interruptible, None);
            assert_eq!(res, WaitResult::InterruptedBySignal);
            let delivered = tasks
                .dequeue_deliverable_signal(&owner, &reg)
                .expect("woken task must see deliverable signal");
            let signo = delivered.signo;
            let _ = tasks.exit_task(owner, 0, &reg);
            signo
        })
    };

    // Waiters: t0 has SIGUSR1 unblocked; t1 and t2 block SIGUSR1.
    let h0 = spawn_sleeper(t0.owner, unblocked_h);
    let h1 = spawn_sleeper(t1.owner, blocked1_h);
    let h2 = spawn_sleeper(t2.owner, blocked2_h);

    let start = Instant::now();
    while !tasks.waiters().is_in_interruptible_wait(unblocked_h)
        || !tasks.waiters().is_in_interruptible_wait(blocked1_h)
        || !tasks.waiters().is_in_interruptible_wait(blocked2_h)
    {
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::yield_now();
    }

    // Queue SIGUSR1 -> wakes ONLY unblocked t0!
    tasks
        .queue_group_signal(tg, SIGUSR1, SigInfo::default(), &main_thread)
        .unwrap();
    assert_eq!(h0.join().unwrap(), SIGUSR1);

    // t1 and t2 must still be sleeping because they masked SIGUSR1.
    assert!(tasks.waiters().is_in_interruptible_wait(blocked1_h));
    assert!(tasks.waiters().is_in_interruptible_wait(blocked2_h));

    // Queue SIGKILL to each remaining thread (or group SIGKILL wakes both).
    // Give each its own task-directed SIGKILL so both dequeue SIGKILL deterministically
    // after group SIGKILL wakes all.
    tasks
        .queue_task_signal(blocked1_h, SIGKILL, SigInfo::default(), &main_thread)
        .unwrap();
    tasks
        .queue_task_signal(blocked2_h, SIGKILL, SigInfo::default(), &main_thread)
        .unwrap();
    assert_eq!(h1.join().unwrap(), SIGKILL);
    assert_eq!(h2.join().unwrap(), SIGKILL);
    assert_eq!(tasks.thread_group_live_tasks(tg), Some(0));
}

/// Concurrent CLONE_SIGHAND stress with 4 thread groups doing simultaneous
/// sigaction, group/task RT & standard signal delivery, AND mid-flight execve
/// handler-set isolation + deferred release.
#[test]
fn stress_four_group_clone_sighand_execve_and_delivery() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    let p0 = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let mut groups = vec![p0];
    for _ in 0..3 {
        let child = tasks
            .clone_process(
                groups[0].thread_group,
                true, // CLONE_SIGHAND
                SigSet::EMPTY,
                &main_thread,
                TaskHandleSet::default(),
            )
            .unwrap();
        groups.push(child);
    }

    let shared_sh = tasks
        .thread_group_signal_handlers(groups[0].thread_group)
        .unwrap();
    assert_eq!(tasks.signal_handlers_refcount(shared_sh), Some(4));

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();

    for (idx, spawned) in groups.into_iter().enumerate() {
        let tasks = Arc::clone(&tasks);
        let domain = Arc::clone(&domain);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut reg = domain.register();
            let mut deferred = DeferredList::new();
            let tg = spawned.thread_group;
            let task = spawned.task;
            let owner = spawned.owner;

            bar.wait();

            for iter in 0..1000u64 {
                // Mid-flight execve on groups 2 and 3 to test isolation under contention.
                if (idx == 2 && iter == 300) || (idx == 3 && iter == 600) {
                    let new_sh = tasks
                        .execve_reset_signal_handlers(tg, &reg, &mut deferred)
                        .unwrap();
                    assert_ne!(new_sh, shared_sh);
                    tasks.drain_deferred_list(&mut deferred, &reg, |_| {});
                }

                // Update action on SIGUSR1 or SIGRTMIN.
                let act = KernelSigAction {
                    handler: if (iter & 1) == 0 {
                        0x5000 + (idx as u64) * 0x100
                    } else {
                        SIG_DFL
                    },
                    flags: SA_RESTART,
                    restorer: 0,
                    mask: SigSet::of(SIGUSR2),
                };
                let _ = tasks.sigaction(tg, SIGUSR1, Some(act), &reg);

                // Queue and dequeue both standard and RT signals.
                let _ = tasks.queue_task_signal(
                    task,
                    FIRST_RT_SIGNAL + (idx as i32),
                    SigInfo::fault(FIRST_RT_SIGNAL + (idx as i32), iter as i32, iter),
                    &reg,
                );
                let _ = tasks.queue_group_signal(tg, SIGUSR1, SigInfo::default(), &reg);

                while let Some(d) = tasks.dequeue_deliverable_signal(&owner, &reg) {
                    assert!(d.signo == SIGUSR1 || d.signo == FIRST_RT_SIGNAL + (idx as i32));
                }

                if (iter & 63) == 0 {
                    reg.quiesce();
                }
            }

            assert!(tasks.exit_task(owner, 0, &reg));
            assert!(tasks.reap_thread_group(tg, &reg, &mut deferred).unwrap());
            tasks.drain_deferred_list(&mut deferred, &reg, |_| {});
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    tasks.flush_for_snapshot(&mut main_thread);
    assert!(
        !tasks.signal_handlers_table().is_live(shared_sh),
        "shared SignalHandlers must be freed once all 4 thread groups release it"
    );
    assert_eq!(tasks.tasks_table().stats().live_rows, 0);
    assert_eq!(tasks.thread_groups_table().stats().live_rows, 0);
    assert_eq!(tasks.signal_handlers_table().stats().live_rows, 0);
}

/// Repeated stop-the-world cycles racing concurrent Interruptible tasks,
/// Short pager-fetch tasks, and wait-queue notifiers holding PipeOrSocket locks.
#[test]
fn stress_stop_the_world_vs_interruptible_short_and_wait_queues() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let wait_table = tasks.wait_table();

    let queue = wait_table.create_queue(&coord_thread).unwrap();
    let epoll_e = wait_table
        .attach(
            queue,
            WakeKind::Epoll {
                target: 77,
                key: 88,
            },
            0,
            0,
            &coord_thread,
        )
        .unwrap();

    let t_int = tasks
        .spawn_init_process(&coord_thread, TaskHandleSet::default())
        .unwrap();
    let t_short = tasks
        .clone_process(
            t_int.thread_group,
            false,
            SigSet::EMPTY,
            &coord_thread,
            TaskHandleSet::default(),
        )
        .unwrap();

    let stop_all_done = Arc::new(AtomicBool::new(false));
    let int_stops = Arc::new(AtomicUsize::new(0));
    let short_completions = Arc::new(AtomicUsize::new(0));
    let epoll_drains = Arc::new(AtomicUsize::new(0));

    // Worker 1: loops in WaitKind::Interruptible on the WaitQueue and parks on stop.
    let w1_tasks = Arc::clone(&tasks);
    let w1_domain = Arc::clone(&domain);
    let w1_done = Arc::clone(&stop_all_done);
    let w1_stops = Arc::clone(&int_stops);
    let w1 = thread::spawn(move || {
        let mut reg = w1_domain.register();
        let mut owner = t_int.owner;
        let task_h = t_int.task;
        let entry = w1_tasks
            .wait_table()
            .attach(
                queue,
                WakeKind::Task { task: task_h },
                0,
                WAIT_FLAG_EXCLUSIVE,
                &reg,
            )
            .unwrap();
        while !w1_done.load(Ordering::Acquire) {
            let ticket = w1_tasks.prepare_wait(task_h);
            let res =
                w1_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Interruptible, None);
            if res == WaitResult::InterruptedByStop {
                w1_stops.fetch_add(1, Ordering::Relaxed);
                let (o, parked) = w1_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
                assert!(parked);
            }
            reg.quiesce();
        }
        w1_tasks.wait_table().detach(queue, entry, &reg);
        let _ = w1_tasks.exit_task(owner, 0, &reg);
    });

    // Worker 2: simulates short pager fetches (WaitKind::Short) and parks only between fetches.
    let w2_tasks = Arc::clone(&tasks);
    let w2_domain = Arc::clone(&domain);
    let w2_done = Arc::clone(&stop_all_done);
    let w2_comp = Arc::clone(&short_completions);
    let short_h = t_short.task;
    let w2 = thread::spawn(move || {
        let mut reg = w2_domain.register();
        let mut owner = t_short.owner;
        while !w2_done.load(Ordering::Acquire) {
            let ticket = w2_tasks.prepare_wait(short_h);
            let res = w2_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Short, None);
            assert_eq!(res, WaitResult::Woken);
            w2_comp.fetch_add(1, Ordering::Relaxed);

            // Safe point after commit.
            let (o, _) = w2_tasks.park_if_stop_requested(owner, &mut reg);
            owner = o;
            reg.quiesce();
        }
        let _ = w2_tasks.exit_task(owner, 0, &reg);
    });

    // Helper thread: simulates pager completions + PipeOrSocket wait-queue notifications.
    let p_tasks = Arc::clone(&tasks);
    let p_domain = Arc::clone(&domain);
    let p_done = Arc::clone(&stop_all_done);
    let p_ep = Arc::clone(&epoll_drains);
    let pager = thread::spawn(move || {
        let mut reg = p_domain.register();
        let pipe_lock = GlobalLock::new(LockLevel::PipeOrSocket);
        let mut deferred = DeferredList::new();
        while !p_done.load(Ordering::Acquire) {
            // Complete any in-flight short wait.
            let _ = p_tasks.wake_task(short_h);

            // Notify wait queue under PipeOrSocket lock and drain unlocked.
            {
                let _g = pipe_lock.write();
                let _ = p_tasks.wait_table().notify(queue, 1, &reg, &mut deferred);
            }
            p_tasks.drain_deferred_list(&mut deferred, &reg, |act| {
                if let DeferredAction::EpollWake { target: 77, .. } = act {
                    p_ep.fetch_add(1, Ordering::Relaxed);
                }
            });

            // Park cleanly when coordinator requests stop.
            let _ = reg.park_if_requested(|| {});
            thread::sleep(Duration::from_millis(2));
        }
        // Final wake so w2 doesn't hang on shutdown.
        let _ = p_tasks.wake_task(short_h);
    });

    // Drive 10 full two-phase stop-the-world snapshot safe-point rounds!
    // Phase 1 stops w1 (Interruptible) and w2 (after completing its Short wait)
    // while `pager` keeps running to complete any in-flight `WaitKind::Short`
    // wait; Phase 2 then parks `pager` cleanly with zero inversion deadlock.
    let stw = StopTheWorldCoordinator::new();
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(5));
        let guard = stw
            .stop_the_world_with_caller(
                &tasks,
                &domain,
                Some(&coord_thread),
                Duration::from_secs(2),
                |_| {},
            )
            .expect("all workers (including Short after completion) and pager must park cleanly");
        // Verify both tasks are Parked and claimable during the stop!
        assert_eq!(
            tasks.ownership_state(t_int.task),
            Some(OwnershipState::Parked)
        );
        assert_eq!(tasks.ownership_state(short_h), Some(OwnershipState::Parked));
        let c1 = guard.claim_task(t_int.task).unwrap();
        let c2 = guard.claim_task(short_h).unwrap();
        drop(c1);
        drop(c2);
        guard.resume();
    }

    stop_all_done.store(true, Ordering::Release);
    let _ = tasks.wake_task(t_int.task);
    let _ = tasks.wake_task(short_h);
    w1.join().unwrap();
    w2.join().unwrap();
    pager.join().unwrap();

    assert!(short_completions.load(Ordering::Acquire) > 0);
    assert!(epoll_drains.load(Ordering::Acquire) > 0);
    assert!(wait_table.detach(queue, epoll_e, &coord_thread));
    assert!(wait_table.destroy_queue(queue, &coord_thread));
}

/// Verify sigaltstack validation, saved sigmask swap/restore, SIGCHLD default
/// ignore, and SIG_IGN flushing already-pending signals.
#[test]
fn unit_sigaltstack_saved_mask_and_ignore_flush() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    let spawned = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let task_h = spawned.task;
    let tg_h = spawned.thread_group;
    let mut owner = spawned.owner;

    // Default sigaltstack is SS_DISABLE.
    let initial = tasks.sigaltstack(&mut owner, None, 0x7000_0000).unwrap();
    assert_eq!(initial.flags, SS_DISABLE);

    // Too small stack rejected with ENOMEM; unknown flag rejected with EINVAL.
    assert_eq!(
        tasks.sigaltstack(
            &mut owner,
            Some(SignalStack {
                sp: 0x5000_0000,
                flags: 0,
                _pad: 0,
                size: 1024,
            }),
            0x7000_0000,
        ),
        Err(Errno::ENOMEM)
    );
    assert_eq!(
        tasks.sigaltstack(
            &mut owner,
            Some(SignalStack {
                sp: 0x5000_0000,
                flags: 0x10,
                _pad: 0,
                size: 8192,
            }),
            0x7000_0000,
        ),
        Err(Errno::EINVAL)
    );

    // Install valid altstack.
    let valid_ss = SignalStack {
        sp: 0x5000_0000,
        flags: 0,
        _pad: 0,
        size: 8192,
    };
    tasks
        .sigaltstack(&mut owner, Some(valid_ss), 0x7000_0000)
        .unwrap();

    // While SP is inside altstack, query reports SS_ONSTACK and modification fails with EPERM.
    let on_ss = tasks.sigaltstack(&mut owner, None, 0x5000_1000).unwrap();
    assert_eq!(on_ss.flags & SS_ONSTACK, SS_ONSTACK);
    assert_eq!(
        tasks.sigaltstack(&mut owner, Some(valid_ss), 0x5000_1000),
        Err(Errno::EPERM)
    );

    // Saved signal mask swap & restore (rt_sigsuspend / ppoll).
    tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(SIGUSR1)))
        .unwrap();
    let prev =
        tasks.enter_saved_sigmask(&mut owner, SigSet::of(SIGUSR2).union(SigSet::of(SIGKILL)));
    assert_eq!(prev, SigSet::of(SIGUSR1));
    assert_eq!(tasks.blocked_mask(&owner), SigSet::of(SIGUSR2));
    assert_eq!(
        tasks.restart_record(&owner).saved_sigmask(),
        Some(SigSet::of(SIGUSR1))
    );
    assert_eq!(
        tasks.restore_saved_sigmask(&mut owner),
        Some(SigSet::of(SIGUSR1))
    );
    assert_eq!(tasks.blocked_mask(&owner), SigSet::of(SIGUSR1));

    // SIGCHLD default action is Ignore: dropped immediately if unblocked.
    assert_eq!(
        tasks.queue_group_signal(tg_h, SIGCHLD, SigInfo::default(), &thread),
        Ok(false)
    );
    assert!(!tasks.has_deliverable_signal(&owner, &thread));

    // Pending signal flushed when sigaction sets it to SIG_IGN.
    tasks
        .queue_task_signal(task_h, SIGUSR1, SigInfo::default(), &thread)
        .unwrap();
    assert!(tasks.pending_signals(&owner, &thread).contains(SIGUSR1));
    tasks
        .sigaction(
            tg_h,
            SIGUSR1,
            Some(KernelSigAction {
                handler: SIG_IGN,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &thread,
        )
        .unwrap();
    assert!(
        !tasks.pending_signals(&owner, &thread).contains(SIGUSR1),
        "setting SIG_IGN must flush already-pending instances in the thread group"
    );

    // Group exit status & process tree info.
    let child = tasks
        .clone_process(
            tg_h,
            false,
            SigSet::EMPTY,
            &thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    assert_eq!(
        tasks.thread_group_tree_info(tg_h),
        Some((rvisor_kernel_table::Handle::INVALID, 1))
    );
    assert_eq!(
        tasks.thread_group_tree_info(child.thread_group),
        Some((tg_h, 0))
    );
    tasks.initiate_group_exit(child.thread_group, 42);
    assert!(tasks.is_group_exiting(child.thread_group));
    assert_eq!(
        tasks.thread_group_exit_status(child.thread_group),
        Some((true, 42))
    );

    let mut deferred = DeferredList::new();
    assert!(tasks.exit_task(child.owner, 42, &thread));
    assert!(
        tasks
            .reap_thread_group(child.thread_group, &thread, &mut deferred)
            .unwrap()
    );
    assert_eq!(
        tasks.thread_group_tree_info(tg_h),
        Some((rvisor_kernel_table::Handle::INVALID, 0))
    );
    assert!(tasks.exit_task(owner, 0, &thread));
    assert!(
        tasks
            .reap_thread_group(tg_h, &thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});

    // Verify default_signal_action classification.
    assert_eq!(
        rvisor_kernel_task::default_signal_action(SIGTERM),
        DefaultSignalAction::Terminate
    );
    assert_eq!(
        rvisor_kernel_task::default_signal_action(SIGCHLD),
        DefaultSignalAction::Ignore
    );
    assert_eq!(
        SignalDisposition::Default(DefaultSignalAction::Ignore),
        SignalDisposition::Default(rvisor_kernel_task::default_signal_action(SIGCHLD))
    );
}

/// Verify `exit_group` wakes sibling threads blocked in `WaitKind::Interruptible`.
#[test]
fn stress_exit_group_wakes_blocked_siblings() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    let leader = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let tg = leader.thread_group;
    let sibling = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let sib_h = sibling.task;

    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let sib_thread = thread::spawn(move || {
        let mut reg = t_domain.register();
        let ticket = t_tasks.prepare_wait(sib_h);
        let res = t_tasks.wait_with_ticket(
            &sibling.owner,
            &mut reg,
            ticket,
            WaitKind::Interruptible,
            None,
        );
        assert_eq!(res, WaitResult::InterruptedBySignal);
        assert!(t_tasks.is_group_exiting(tg));
        let _ = t_tasks.exit_task(sibling.owner, 7, &reg);
    });

    let start = Instant::now();
    while !tasks.waiters().is_in_interruptible_wait(sib_h) {
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::yield_now();
    }

    tasks.initiate_group_exit(tg, 7);
    sib_thread.join().unwrap();
    assert!(tasks.exit_task(leader.owner, 7, &main_thread));
    let mut deferred = DeferredList::new();
    assert!(
        tasks
            .reap_thread_group(tg, &main_thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &main_thread, |_| {});
}

/// Verify `wait_on_queue` auto-detach, `WAIT_FLAG_EXCLUSIVE`, `notify_n`,
/// `interest_mask` filtering, and task-private `drain_task_deferred`.
#[test]
fn unit_wait_on_queue_exclusive_filter_and_task_deferred() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let wt = tasks.wait_table();

    let q = wt.create_queue(&thread).unwrap();
    let p0 = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let p1 = tasks
        .clone_process(
            p0.thread_group,
            false,
            SigSet::EMPTY,
            &thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    let p2 = tasks
        .clone_process(
            p0.thread_group,
            false,
            SigSet::EMPTY,
            &thread,
            TaskHandleSet::default(),
        )
        .unwrap();

    // 1. interest_mask filtering & WAIT_FLAG_EXCLUSIVE single wake.
    let e_in = wt
        .attach(
            q,
            WakeKind::Task { task: p0.task },
            0x1,
            WAIT_FLAG_EXCLUSIVE,
            &thread,
        )
        .unwrap();
    let e_in2 = wt
        .attach(
            q,
            WakeKind::Task { task: p1.task },
            0x1,
            WAIT_FLAG_EXCLUSIVE,
            &thread,
        )
        .unwrap();
    let e_out = wt
        .attach(q, WakeKind::Task { task: p2.task }, 0x4, 0, &thread)
        .unwrap();
    let e_ep = wt
        .attach(q, WakeKind::Epoll { target: 9, key: 10 }, 0x1, 0, &thread)
        .unwrap();

    let mut owner0 = p0.owner;
    // Push deferred wake directly into owner0's task-private DeferredList under PipeOrSocket!
    {
        let pipe_lock = GlobalLock::new(LockLevel::PipeOrSocket);
        let _g = pipe_lock.write();
        // Event 0x4 matches ONLY e_out (not 0x1 entries).
        let res_out = wt
            .notify(
                q,
                0x4,
                &thread,
                &mut tasks.private_state_mut(&mut owner0).deferred,
            )
            .unwrap();
        assert_eq!(res_out.task_wakes, 1);
        assert_eq!(res_out.deferred_wakes, 0);

        // Event 0x1 wakes at most ONE exclusive task (e_in) + defers e_ep!
        let res_in = wt
            .notify(
                q,
                0x1,
                &thread,
                &mut tasks.private_state_mut(&mut owner0).deferred,
            )
            .unwrap();
        assert_eq!(res_in.task_wakes, 1);
        assert_eq!(res_in.deferred_wakes, 1);
    }

    let mut epoll_seen = Vec::new();
    let drained = tasks.drain_task_deferred(&mut owner0, &thread, |act| epoll_seen.push(act));
    assert_eq!(drained, 1);
    assert_eq!(
        epoll_seen,
        vec![DeferredAction::EpollWake {
            entry: e_ep,
            queue: q,
            target: 9,
            key: 10,
            sandbox_epoch: 1,
            events: 0x1,
        }]
    );

    assert!(wt.detach(q, e_in, &thread));
    assert!(wt.detach(q, e_in2, &thread));
    assert!(wt.detach(q, e_out, &thread));
    assert!(wt.detach(q, e_ep, &thread));
    assert_eq!(wt.queue_len(q), Some(0));

    // 2. wait_on_queue wakes on event and auto-detaches WaitEntry.
    let ready = Arc::new(AtomicBool::new(false));
    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let t_ready = Arc::clone(&ready);
    let notifier = thread::spawn(move || {
        let reg = t_domain.register();
        while t_tasks.wait_table().queue_len(q) != Some(1) {
            thread::yield_now();
        }
        t_ready.store(true, Ordering::Release);
        let mut d = DeferredList::new();
        t_tasks.wait_table().notify(q, 0x1, &reg, &mut d).unwrap();
    });

    let res = tasks
        .wait_on_queue(
            &owner0,
            &mut thread,
            q,
            0x1,
            0,
            WaitKind::Interruptible,
            Some(
                tasks
                    .clock_rebase()
                    .deadline_after(ClockId::Monotonic, 2_000_000_000),
            ),
            || ready.load(Ordering::Acquire),
        )
        .unwrap();
    notifier.join().unwrap();
    assert_eq!(res, WaitResult::Woken);
    assert_eq!(
        wt.queue_len(q),
        Some(0),
        "wait_on_queue must auto-detach WaitEntry"
    );

    // 3. notify_n bounds task wakes to N.
    let _a = wt
        .attach(q, WakeKind::Task { task: p0.task }, 0, 0, &thread)
        .unwrap();
    let _b = wt
        .attach(q, WakeKind::Task { task: p1.task }, 0, 0, &thread)
        .unwrap();
    let _c = wt
        .attach(q, WakeKind::Task { task: p2.task }, 0, 0, &thread)
        .unwrap();
    let mut d = DeferredList::new();
    let nres = wt.notify_n(q, 1, 2, &thread, &mut d).unwrap();
    assert_eq!(nres.task_wakes, 2);

    assert!(wt.destroy_queue(q, &thread));
    let _ = tasks.exit_task(owner0, 0, &thread);
    let _ = tasks.exit_task(p1.owner, 0, &thread);
    let _ = tasks.exit_task(p2.owner, 0, &thread);
}

/// Verify separate `Regs`/`FpState` columns, `TaskHandles` atomic swaps,
/// fork (non-shared) `SignalHandlers` copy, and forced `SIGSEGV` delivery.
#[test]
fn unit_regs_fp_handles_fork_copy_and_forced_fault() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    let p = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let mut owner = p.owner;

    // Separate TaskGeneralRegs (288B) and TaskFpState (528B) zero-padding & round-trip.
    assert_eq!(TaskGeneralRegs::PLAIN_SIZE, 288);
    assert_eq!(TaskFpState::PLAIN_SIZE, 528);

    let mut regs = Regs {
        pt: UserPtRegs {
            x: [0; 31],
            sp: 0x7eff_fe00,
            pc: 0x40_0004,
            pstate: 0x6000_0000,
        },
        tpidr_el0: 0x5555_0000,
        orig_x0: 0,
    };
    let mut fp = FpState {
        vregs: [[0; 2]; 32],
        fpsr: 0x11,
        fpcr: 0x22,
        _reserved: [0, 0],
    };
    regs.pt.x[0] = 0x99;
    fp.vregs[31] = [0x1234_5678, 0x9ABC_DEF0];
    tasks.store_regs(&mut owner, regs, fp);
    assert_eq!(tasks.load_regs(&owner), (regs, fp));

    tasks.general_regs_mut(&mut owner).save_orig_x0();
    tasks.general_regs_mut(&mut owner).x[0] = 0xDEAD;
    tasks.general_regs_mut(&mut owner).prepare_syscall_restart();
    assert_eq!(tasks.general_regs(&owner).pc, 0x40_0000);
    assert_eq!(tasks.general_regs(&owner).x[0], 0x99);
    // FP column stayed untouched!
    assert_eq!(tasks.fp_state(&owner).vregs[31], [0x1234_5678, 0x9ABC_DEF0]);

    // Deterministic Plain byte round-trip for both columns.
    let g_bytes = tasks.general_regs(&owner).to_plain_bytes();
    assert_eq!(
        TaskGeneralRegs::read_plain(&g_bytes),
        *tasks.general_regs(&owner)
    );
    let fp_bytes = tasks.fp_state(&owner).to_plain_bytes();
    assert_eq!(TaskFpState::read_plain(&fp_bytes), *tasks.fp_state(&owner));

    // Atomic higher-kind handle swaps.
    let as_h = Handle::<AddressSpace>::from_raw_parts(1, 3);
    let fd_h = Handle::<FdTable>::from_raw_parts(2, 5);
    let fs_h = Handle::<FsContext>::from_raw_parts(3, 7);
    let cr_h = Handle::<Credentials>::from_raw_parts(4, 9);
    let ns_h = Handle::<Namespace>::from_raw_parts(5, 11);
    assert_eq!(
        tasks.swap_address_space(p.task, as_h),
        Some(Handle::INVALID)
    );
    assert_eq!(tasks.swap_fd_table(p.task, fd_h), Some(Handle::INVALID));
    assert_eq!(tasks.swap_fs_context(p.task, fs_h), Some(Handle::INVALID));
    assert_eq!(tasks.swap_credentials(p.task, cr_h), Some(Handle::INVALID));
    assert_eq!(tasks.swap_namespace(p.task, ns_h), Some(Handle::INVALID));
    assert_eq!(
        tasks.task_handles(&thread, p.task),
        Some(TaskHandleSet {
            address_space: as_h,
            fd_table: fd_h,
            fs_context: fs_h,
            credentials: cr_h,
            namespace: ns_h,
        })
    );

    // Fork without CLONE_SIGHAND copies SignalHandlers into an independent row.
    let act = KernelSigAction {
        handler: 0xABCD_0000,
        flags: SA_RESTART,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(p.thread_group, SIGUSR1, Some(act), &thread)
        .unwrap();
    let child = tasks
        .clone_process(
            p.thread_group,
            false,
            SigSet::EMPTY,
            &thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    assert_ne!(
        tasks.thread_group_signal_handlers(p.thread_group),
        tasks.thread_group_signal_handlers(child.thread_group)
    );
    assert_eq!(
        tasks
            .sigaction(child.thread_group, SIGUSR1, None, &thread)
            .unwrap(),
        act
    );
    // Mutating child does not affect parent.
    tasks
        .sigaction(
            child.thread_group,
            SIGUSR1,
            Some(KernelSigAction {
                handler: SIG_DFL,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &thread,
        )
        .unwrap();
    assert_eq!(
        tasks
            .sigaction(p.thread_group, SIGUSR1, None, &thread)
            .unwrap(),
        act
    );

    // Forced synchronous fault (SIGSEGV) overrides SIG_IGN and unblocks if masked!
    tasks
        .sigaction(
            p.thread_group,
            SIGSEGV,
            Some(KernelSigAction {
                handler: SIG_IGN,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &thread,
        )
        .unwrap();
    tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(SIGSEGV)))
        .unwrap();
    assert_eq!(
        tasks.force_task_signal(
            &mut owner,
            SIGSEGV,
            SigInfo::fault(SIGSEGV, SEGV_MAPERR, 0xDEAD_0000),
            &thread
        ),
        Ok(true)
    );
    assert!(!tasks.blocked_mask(&owner).contains(SIGSEGV));
    let fault_deliv = tasks
        .dequeue_deliverable_signal(&owner, &thread)
        .expect("forced SIGSEGV must deliver even if previously ignored and blocked");
    assert_eq!(fault_deliv.signo, SIGSEGV);
    assert_eq!(fault_deliv.info.addr(), 0xDEAD_0000);
    assert_eq!(
        fault_deliv.disposition,
        SignalDisposition::Default(DefaultSignalAction::CoreDump)
    );

    let _ = tasks.exit_task(child.owner, 0, &thread);
    let _ = tasks.exit_task(owner, 0, &thread);
}

/// One thread waits for `SIGUSR1` and another sends it. The sender spins on the
/// round counter, so the send lands anywhere between the waiter opening the
/// round and its sleep. With `unblock_in_round` the waiter starts each round
/// with the signal blocked and unblocks it just before waiting, the way
/// `rt_sigtimedwait`, `rt_sigsuspend` and `ppoll` do. A lost wake-up ends the
/// round at the deadline, where the wait still reports the signal, so the test
/// times each round.
fn signal_races_waiter(
    unblock_in_round: bool,
    send: impl Fn(&TaskTables, Handle<Task>, Handle<ThreadGroup>, &RegisteredThread),
) {
    const ROUNDS: usize = 10_000;
    const DEADLINE: Duration = Duration::from_secs(20);
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let init = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let (task, tg) = (init.task, init.thread_group);
    let mut owner = init.owner;
    let opened = Arc::new(AtomicUsize::new(0));

    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let t_opened = Arc::clone(&opened);
    let waiter = thread::spawn(move || {
        let mut reg = t_domain.register();
        for round in 0..ROUNDS {
            if unblock_in_round {
                t_tasks.set_blocked_mask(&mut owner, SigSet::of(SIGUSR1));
            }
            let began = Instant::now();
            t_opened.store(round + 1, Ordering::Release);
            for _ in 0..(round / 64) % 64 {
                core::hint::spin_loop();
            }
            t_tasks.set_blocked_mask(&mut owner, SigSet::EMPTY);
            let ticket = t_tasks.prepare_wait(task);
            let deadline = t_tasks
                .clock_rebase()
                .deadline_after(ClockId::Monotonic, DEADLINE.as_nanos() as u64);
            let res = t_tasks.wait_with_ticket(
                &owner,
                &mut reg,
                ticket,
                WaitKind::Interruptible,
                Some(deadline),
            );
            assert_eq!(res, WaitResult::InterruptedBySignal, "round {round}");
            assert!(began.elapsed() < DEADLINE, "round {round}: wake-up lost");
            let delivered = t_tasks.dequeue_deliverable_signal(&owner, &reg);
            assert_eq!(delivered.map(|d| d.signo), Some(SIGUSR1), "round {round}");
        }
        let _ = t_tasks.exit_task(owner, 0, &reg);
    });

    'rounds: for round in 0..ROUNDS {
        let mut spins = 0u32;
        while opened.load(Ordering::Acquire) <= round {
            if waiter.is_finished() {
                break 'rounds;
            }
            spins += 1;
            if spins.is_multiple_of(256) {
                thread::yield_now();
            }
            core::hint::spin_loop();
        }
        for _ in 0..round % 64 {
            core::hint::spin_loop();
        }
        send(&tasks, task, tg, &main_thread);
    }
    waiter.join().unwrap();
}

#[test]
fn stress_task_signal_is_not_lost_against_a_waiter_going_to_sleep() {
    for unblock_in_round in [false, true] {
        signal_races_waiter(unblock_in_round, |tasks, task, _, thread| {
            tasks
                .queue_task_signal(task, SIGUSR1, SigInfo::default(), thread)
                .unwrap();
        });
    }
}

#[test]
fn stress_group_signal_is_not_lost_against_a_waiter_going_to_sleep() {
    for unblock_in_round in [false, true] {
        signal_races_waiter(unblock_in_round, |tasks, _, tg, thread| {
            tasks
                .queue_group_signal(tg, SIGUSR1, SigInfo::default(), thread)
                .unwrap();
        });
    }
}

/// Two threads sleep with `SIGUSR1` unblocked and a group-directed send wakes one of
/// them. When that one blocks the signal instead of taking it, the other is woken. The
/// first stays alive until then, so that nothing but the mask change can wake the other.
#[test]
fn group_signal_blocked_by_the_woken_thread_reaches_the_other_sleeper() {
    group_signal_declined_by_the_woken_thread(false);
}

/// The same when the woken thread exits without taking the signal.
#[test]
fn group_signal_reaches_the_other_sleeper_when_the_woken_thread_exits() {
    group_signal_declined_by_the_woken_thread(true);
}

fn group_signal_declined_by_the_woken_thread(exits: bool) {
    const DEADLINE: Duration = Duration::from_secs(20);
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let t0 = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let tg = t0.thread_group;
    let t1 = tasks
        .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
        .unwrap();
    let sleepers = [t0.task, t1.task];
    let blocked_it = Arc::new(AtomicBool::new(false));
    let taken = Arc::new(AtomicBool::new(false));

    let spawn_sleeper = |mut owner, task| {
        let tasks = Arc::clone(&tasks);
        let domain = Arc::clone(&domain);
        let blocked_it = Arc::clone(&blocked_it);
        let taken = Arc::clone(&taken);
        thread::spawn(move || {
            let mut reg = domain.register();
            let began = Instant::now();
            let ticket = tasks.prepare_wait(task);
            let deadline = tasks
                .clock_rebase()
                .deadline_after(ClockId::Monotonic, DEADLINE.as_nanos() as u64);
            let res = tasks.wait_with_ticket(
                &owner,
                &mut reg,
                ticket,
                WaitKind::Interruptible,
                Some(deadline),
            );
            assert_eq!(res, WaitResult::InterruptedBySignal);
            assert!(
                began.elapsed() < DEADLINE,
                "left asleep with the signal pending"
            );
            let took = if blocked_it.swap(true, Ordering::AcqRel) {
                taken.store(true, Ordering::Release);
                tasks
                    .dequeue_deliverable_signal(&owner, &reg)
                    .map(|d| d.signo)
            } else if exits {
                None
            } else {
                tasks.set_blocked_mask(&mut owner, SigSet::of(SIGUSR1));
                while !taken.load(Ordering::Acquire) && began.elapsed() < 2 * DEADLINE {
                    thread::yield_now();
                }
                None
            };
            let _ = tasks.exit_task(owner, 0, &reg);
            took
        })
    };
    let first = spawn_sleeper(t0.owner, t0.task);
    let second = spawn_sleeper(t1.owner, t1.task);

    let start = Instant::now();
    while !sleepers
        .iter()
        .all(|&t| tasks.waiters().is_in_interruptible_wait(t))
    {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::yield_now();
    }
    // The flag is set before a waiter parks; one that has not parked yet sees the signal itself.
    thread::sleep(Duration::from_millis(100));
    tasks
        .queue_group_signal(tg, SIGUSR1, SigInfo::default(), &main_thread)
        .unwrap();
    let mut took = [first.join().unwrap(), second.join().unwrap()];
    took.sort();
    assert_eq!(took, [None, Some(SIGUSR1)]);
}

/// A thread's exit does not change what the group discards: `SIGWINCH`, ignored by default
/// and blocked by nobody, is dropped by every send that races the exit of a sibling.
#[test]
fn stress_ignored_group_signal_sent_while_a_sibling_exits_is_discarded() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let t0 = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let tg = t0.thread_group;
    for round in 0..2000 {
        let t1 = tasks
            .clone_thread(tg, SigSet::EMPTY, &main_thread, TaskHandleSet::default())
            .unwrap();
        let start = Barrier::new(2);
        let gone = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                let reg = domain.register();
                start.wait();
                let _ = tasks.exit_task(t1.owner, 0, &reg);
                gone.store(true, Ordering::Release);
            });
            start.wait();
            while !gone.load(Ordering::Acquire) {
                let queued = tasks
                    .queue_group_signal(tg, SIGWINCH, SigInfo::default(), &main_thread)
                    .unwrap();
                assert!(!queued, "round {round}: kept an ignored signal");
            }
        });
        let left = tasks.dequeue_signal_in_set(&t0.owner, &main_thread, SigSet::of(SIGWINCH));
        assert!(left.is_none(), "round {round}: {left:?}");
    }
    let _ = tasks.exit_task(t0.owner, 0, &main_thread);
}
