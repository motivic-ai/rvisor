#![forbid(unsafe_code)]

//! Package S3 & S5 tests: Stop-The-World coordinator, timeout/panic recovery, clock rebase, and epoch.

mod common;
mod futex_stw_common;

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use futex_stw_common::MockFutexMem;
use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_table::{DeferredList, Handle, OwnershipState, QuiescenceDomain};
use rvisor_kernel_task::{
    ClockId, ClockOffsets, ClockRebase, DeferredAction, FutexError, FutexKey, RestartKind,
    SleepResult, SnapshotClocks, StopTheWorldCoordinator, StopWorldError, TASK_FLAG_STOP_REQUESTED,
    TaskHandleSet, TaskTables, WaitKind, WaitResult, WakeKind, apply_signed_offset,
};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

// ============================================================================
// 7. Package S3: Stop-The-World 8-Thread 20-Cycle Stress Test
// ============================================================================

#[test]
fn stw_membership_exec_before_service_parks() {
    common::test_host();
    let domain = QuiescenceDomain::new();
    let coord = domain.register();
    let tasks = TaskTables::new(domain.clone()).unwrap();
    let parent = tasks
        .spawn_init_process(&coord, TaskHandleSet::default())
        .unwrap();
    let stw = StopTheWorldCoordinator::new();
    let timeout = Duration::from_secs(3);
    let ready = Barrier::new(2);

    thread::scope(|s| {
        let service = s.spawn(|| {
            let mut reg = domain.register();
            ready.wait();
            let deadline = Instant::now() + timeout;
            while !reg.is_park_requested() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let child = tasks
                .spawn_exec_process(&reg, TaskHandleSet::default())
                .unwrap();
            assert!(tasks.park_if_stop_requested(child.owner, &mut reg).1);
        });
        let (kick, kicked) = std::sync::mpsc::channel();
        let parent_domain = &domain;
        let parent_tasks = &tasks;
        let parent_worker = s.spawn(move || {
            let mut reg = parent_domain.register();
            kicked.recv_timeout(timeout).unwrap();
            assert!(
                parent_tasks
                    .park_if_stop_requested(parent.owner, &mut reg)
                    .1
            );
        });
        ready.wait();
        let guard = stw
            .stop_the_world_with_caller(&tasks, &domain, Some(&coord), timeout, |_| {
                let _ = kick.send(());
            })
            .unwrap();
        let alive = tasks.alive_tasks();
        assert_eq!(alive.len(), 2);
        for task in alive {
            assert!(
                tasks.is_task_stop_requested(task),
                "alive task {task:?} has no stop request"
            );
            assert!(tasks.waiters().is_parked_for_stop(task));
            assert_eq!(tasks.ownership_state(task), Some(OwnershipState::Parked));
            assert!(guard.parked_tasks().contains(&task));
        }
        assert!(!parent_worker.is_finished());
        assert!(!service.is_finished());
        guard.resume();
    });
    for task in tasks.alive_tasks() {
        assert!(!tasks.is_task_stop_requested(task));
        assert!(!tasks.waiters().is_parked_for_stop(task));
    }
}

#[test]
fn s3_stw_8_threads_20_cycles_mixed_workloads() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_reg = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mem = Arc::new(MockFutexMem::new());
    let stw = Arc::new(StopTheWorldCoordinator::new());

    let as_h = Handle::<AddressSpace>::from_raw_parts(99, 1);
    let futex_uaddr = 0x7000_4000u64;
    let futex_key = FutexKey::Private {
        address_space: as_h,
        uaddr: futex_uaddr,
    };
    mem.write_u32(futex_uaddr, 1);

    // Spawn 8 guest tasks in one process.
    let leader = tasks
        .spawn_init_process(
            &coord_reg,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = leader.thread_group;
    let mut spawned = vec![leader];
    for _ in 1..8 {
        spawned.push(
            tasks
                .clone_thread(
                    tg,
                    SigSet::EMPTY,
                    &coord_reg,
                    TaskHandleSet {
                        address_space: as_h,
                        ..TaskHandleSet::default()
                    },
                )
                .unwrap(),
        );
    }

    // Per-task simulated vCPU kick flag map.
    let kick_flags: Arc<HashMap<u64, Arc<AtomicBool>>> = Arc::new(
        spawned
            .iter()
            .map(|s| (s.task.to_u64(), Arc::new(AtomicBool::new(false))))
            .collect(),
    );
    let kick_count = Arc::new(AtomicUsize::new(0));
    let stop_test = Arc::new(AtomicBool::new(false));
    let work_counter = Arc::new(AtomicU64::new(0));
    let world_stopped_flag = Arc::new(AtomicBool::new(false));
    let ready_barrier = Arc::new(Barrier::new(9));

    let short_task_handles = [spawned[6].task, spawned[7].task];
    let mut workers = Vec::new();

    for (idx, sp) in spawned.into_iter().enumerate() {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_mem = Arc::clone(&mem);
        let t_stop = Arc::clone(&stop_test);
        let t_work = Arc::clone(&work_counter);
        let t_world_stopped = Arc::clone(&world_stopped_flag);
        let t_ready = Arc::clone(&ready_barrier);
        let my_kick = Arc::clone(&kick_flags[&sp.task.to_u64()]);

        workers.push(thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = sp.owner;
            let task = sp.task;
            let mut my_iters = 0u64;
            t_tasks.general_regs_mut(&mut owner).x[1] = idx as u64;

            t_ready.wait();

            while !t_stop.load(Ordering::Acquire) {
                // Invariant: NO worker may run work while WorldStoppedGuard is active!
                assert!(
                    !t_world_stopped.load(Ordering::Acquire),
                    "worker {idx} executed while WorldStoppedGuard was held!"
                );

                match idx {
                    0 | 1 => {
                        // Workload A: Running vCPU (offline for quiescence), exits when kicked!
                        my_kick.store(false, Ordering::Release);
                        reg.while_offline(|| {
                            let start = Instant::now();
                            while !my_kick.load(Ordering::Acquire)
                                && !t_stop.load(Ordering::Acquire)
                                && start.elapsed() < Duration::from_millis(2)
                            {
                                core::hint::spin_loop();
                            }
                        });
                        if !t_world_stopped.load(Ordering::Acquire) {
                            t_work.fetch_add(1, Ordering::Relaxed);
                            my_iters += 1;
                        }
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                    }
                    2 | 3 => {
                        // Workload B: Interruptible wait (sleep / readiness wait).
                        let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 15_000_000);
                        let res = t_tasks.sleep_interruptible(&mut owner, &mut reg, dl, 101);
                        if matches!(res, SleepResult::InterruptedByStop { .. }) {
                            assert!(t_tasks.restart_record(&owner).deadline().is_some());
                        }
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                        t_work.fetch_add(1, Ordering::Relaxed);
                        my_iters += 1;
                    }
                    4 | 5 => {
                        // Workload C: Blocked in futex_wait with armed deadline, restarting cleanly.
                        let dl = t_tasks
                            .restart_record(&owner)
                            .deadline()
                            .unwrap_or_else(|| {
                                ClockRebase::new().deadline_after(ClockId::Monotonic, 20_000_000)
                            });
                        let res = t_tasks.futex_table().futex_wait(
                            &t_tasks,
                            &mut owner,
                            futex_key,
                            1,
                            Some(dl),
                            t_mem.as_ref(),
                            &mut reg,
                        );
                        if res == Err(FutexError::InterruptedForStop) {
                            assert_eq!(
                                t_tasks.restart_record(&owner).kind(),
                                RestartKind::StopTheWorld
                            );
                            assert_eq!(t_tasks.restart_record(&owner).deadline(), Some(dl));
                        }
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                        t_work.fetch_add(1, Ordering::Relaxed);
                        my_iters += 1;
                    }
                    _ => {
                        // Workload D: Brief WaitKind::Short (simulated pager fetch, 1-2ms).
                        let ticket = t_tasks.prepare_wait(task);
                        let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000);
                        let res = t_tasks.wait_with_ticket(
                            &owner,
                            &mut reg,
                            ticket,
                            WaitKind::Short,
                            Some(dl),
                        );
                        assert!(matches!(res, WaitResult::Woken | WaitResult::TimedOut));
                        t_work.fetch_add(1, Ordering::Relaxed);
                        my_iters += 1;
                        let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                        owner = o;
                    }
                }
                reg.quiesce();
            }

            let _ = t_tasks.exit_task(owner, 0, &reg);
            my_iters
        }));
    }

    // Brief pager helper waking Short waiters cleanly.
    let p_tasks = Arc::clone(&tasks);
    let p_stop = Arc::clone(&stop_test);
    let pager = thread::spawn(move || {
        while !p_stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
            for &h in &short_task_handles {
                let _ = p_tasks.wake_task(h);
            }
        }
        for &h in &short_task_handles {
            let _ = p_tasks.wake_task(h);
        }
    });

    ready_barrier.wait();

    // Run 20 back-to-back stop_the_world + resume cycles!
    for round in 1..=20u64 {
        if round % 4 == 0 {
            // Let workers run briefly between bursts so all workloads interleave.
            thread::sleep(Duration::from_millis(3));
        }

        let guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(3), |task_h| {
                if let Some(flag) = kick_flags.get(&task_h.to_u64()) {
                    flag.store(true, Ordering::Release);
                    kick_count.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("stop_the_world must park all 8 mixed-workload tasks cleanly");

        assert!(stw.is_world_stopped());
        assert_eq!(guard.parked_count(), 8);

        // Verify ZERO worker execution occurs while WorldStoppedGuard is held!
        world_stopped_flag.store(true, Ordering::Release);
        let work_snapshot = work_counter.load(Ordering::Acquire);

        // Claim and inspect every single parked task safely!
        for &t in guard.parked_tasks() {
            assert_eq!(tasks.ownership_state(t), Some(OwnershipState::Parked));
            assert!(!tasks.waiters().is_in_short_wait(t));
            let claim = guard
                .claim_task(t)
                .expect("every parked task must be claimable under WorldStoppedGuard");
            assert_eq!(tasks.ownership_state(t), Some(OwnershipState::Claimed));
            assert!(tasks.general_regs_claimed(&claim).x[1] < 8);
        }

        if round % 5 == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            work_counter.load(Ordering::Acquire),
            work_snapshot,
            "zero tasks may execute while WorldStoppedGuard is held (round {round})"
        );
        world_stopped_flag.store(false, Ordering::Release);

        let epoch = guard.resume();
        assert_eq!(epoch, round);
        assert!(!stw.is_world_stopped());
    }

    // Stop workers and verify all 8 finish their work cleanly.
    stop_test.store(true, Ordering::Release);
    for flag in kick_flags.values() {
        flag.store(true, Ordering::Release);
    }
    let _ = tasks.futex_table().futex_wake(&tasks, futex_key, 16);
    for &h in &short_task_handles {
        let _ = tasks.wake_task(h);
    }

    let mut total_iters = 0u64;
    for w in workers {
        total_iters += w.join().unwrap();
    }
    pager.join().unwrap();

    assert_eq!(stw.stop_count(), 20);
    assert_eq!(stw.resume_epoch(), 20);
    assert!(kick_count.load(Ordering::Acquire) > 0);
    assert!(total_iters > 0);
    assert_eq!(tasks.futex_table().live_waiter_count(), 0);
}

// ============================================================================
// 8. Package S3: Stuck `WaitKind::Short` Timeout Rollback & Guard Drop Safety
// ============================================================================

#[test]
fn s3_stw_stuck_short_wait_times_out_and_resumes_others_unharmed() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_reg = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let stw = StopTheWorldCoordinator::new();

    let t_int = tasks
        .spawn_init_process(&coord_reg, TaskHandleSet::default())
        .unwrap();
    let tg = t_int.thread_group;
    let t_vcpu = tasks
        .clone_thread(tg, SigSet::EMPTY, &coord_reg, TaskHandleSet::default())
        .unwrap();
    let t_short = tasks
        .clone_thread(tg, SigSet::EMPTY, &coord_reg, TaskHandleSet::default())
        .unwrap();

    let int_h = t_int.task;
    let vcpu_h = t_vcpu.task;
    let short_h = t_short.task;

    let stop_workers = Arc::new(AtomicBool::new(false));
    let vcpu_kicked = Arc::new(AtomicBool::new(false));
    let vcpu_ticks = Arc::new(AtomicUsize::new(0));
    let short_completed = Arc::new(AtomicBool::new(false));

    // Worker 1: Interruptible waiter that parks on stop and resumes cleanly after rollback.
    let w_int = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_workers);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = t_int.owner;
            while !t_stop.load(Ordering::Acquire) {
                let ticket = t_tasks.prepare_wait(int_h);
                let res = t_tasks.wait_with_ticket(
                    &owner,
                    &mut reg,
                    ticket,
                    WaitKind::Interruptible,
                    Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 100_000_000)),
                );
                if res == WaitResult::InterruptedByStop {
                    let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                    owner = o;
                }
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Worker 2: Running vCPU kicked via kick_vcpu.
    let w_vcpu = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_workers);
        let t_kick = Arc::clone(&vcpu_kicked);
        let t_ticks = Arc::clone(&vcpu_ticks);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = t_vcpu.owner;
            while !t_stop.load(Ordering::Acquire) {
                t_kick.store(false, Ordering::Release);
                reg.while_offline(|| {
                    let s = Instant::now();
                    while !t_kick.load(Ordering::Acquire)
                        && !t_stop.load(Ordering::Acquire)
                        && s.elapsed() < Duration::from_millis(2)
                    {
                        core::hint::spin_loop();
                    }
                });
                t_ticks.fetch_add(1, Ordering::AcqRel);
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Worker 3: Stuck in WaitKind::Short until explicitly woken by simulated pager!
    let w_short = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_workers);
        let t_done = Arc::clone(&short_completed);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = t_short.owner;
            let ticket = t_tasks.prepare_wait(short_h);
            let res = t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Short, None);
            assert_eq!(
                res,
                WaitResult::Woken,
                "WaitKind::Short MUST NEVER be aborted by STW timeout"
            );
            t_done.store(true, Ordering::Release);

            // Continue running and parking normally after the Short wait finishes.
            while !t_stop.load(Ordering::Acquire) {
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
                thread::sleep(Duration::from_millis(1));
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Wait until Worker 3 is actively inside WaitKind::Short and Worker 1 is in Interruptible wait.
    while !tasks.waiters().is_in_short_wait(short_h)
        || !tasks.waiters().is_in_interruptible_wait(int_h)
    {
        thread::yield_now();
    }

    // Attempt STW with a 50ms timeout while Worker 3 holds WaitKind::Short -> MUST return TimedOut!
    let res = stw.stop_the_world(&tasks, &domain, Duration::from_millis(50), |h| {
        if h == vcpu_h {
            vcpu_kicked.store(true, Ordering::Release);
        }
    });
    assert!(matches!(res, Err(StopWorldError::TimedOut)));
    assert!(!stw.is_world_stopped());

    // Stop flags MUST be cleared on ALL tasks!
    assert!(!tasks.is_task_stop_requested(int_h));
    assert!(!tasks.is_task_stop_requested(vcpu_h));
    assert!(!tasks.is_task_stop_requested(short_h));
    for h in [int_h, vcpu_h, short_h] {
        let flags = tasks.tasks_table().is_live(h);
        assert!(flags);
        assert!(
            !tasks.is_task_stop_requested(h),
            "TASK_FLAG_STOP_REQUESTED ({TASK_FLAG_STOP_REQUESTED:#x}) must be cleared after rollback"
        );
    }

    // Worker 3's Short wait MUST still be alive & unharmed!
    assert!(!short_completed.load(Ordering::Acquire));
    assert!(tasks.waiters().is_in_short_wait(short_h));

    // Already-parked workers (like vcpu) MUST have resumed and continue making progress!
    let ticks_before = vcpu_ticks.load(Ordering::Acquire);
    let wait_start = Instant::now();
    while vcpu_ticks.load(Ordering::Acquire) <= ticks_before {
        assert!(
            wait_start.elapsed() < Duration::from_secs(2),
            "vCPU worker must resume after STW timeout rollback"
        );
        thread::sleep(Duration::from_millis(2));
    }

    // Now complete the Short wait -> Worker 3 completes unharmed!
    assert!(tasks.wake_task(short_h));
    while !short_completed.load(Ordering::Acquire) {
        thread::yield_now();
    }

    // Follow-up STW now SUCCEEDS, and dropping WorldStoppedGuard WITHOUT explicit `.resume()`
    // still cleanly resumes all tasks and bumps resume_epoch!
    {
        let guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(2), |h| {
                if h == vcpu_h {
                    vcpu_kicked.store(true, Ordering::Release);
                }
            })
            .expect("STW must succeed once Short wait has completed");
        assert_eq!(guard.parked_count(), 3);
        assert!(stw.is_world_stopped());
        // Drop guard directly (safety net!).
    }
    assert!(!stw.is_world_stopped());
    assert_eq!(stw.resume_epoch(), 1);

    stop_workers.store(true, Ordering::Release);
    vcpu_kicked.store(true, Ordering::Release);
    let _ = tasks.wake_task(int_h);
    w_int.join().unwrap();
    w_vcpu.join().unwrap();
    w_short.join().unwrap();
}

// ============================================================================
// 9. Package S5a Clock Rebase & Package S5b Clone `sandbox_epoch`
// ============================================================================

#[test]
fn s5a_clock_rebase_and_s5b_sandbox_epoch() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    // Verify signed offset arithmetic saturates cleanly without overflow.
    assert_eq!(apply_signed_offset(100, 50), 150);
    assert_eq!(apply_signed_offset(100, -40), 60);
    assert_eq!(apply_signed_offset(100, -500), 0);
    assert_eq!(apply_signed_offset(u64::MAX - 5, 100), u64::MAX);

    // 1. Positive monotonic offset (snapshot saved at 500s, restored on younger host):
    let saved_high = SnapshotClocks {
        monotonic_ns: 500_000_000_000,
        realtime_ns: 1_700_000_000_000_000_000,
        boottime_ns: 600_000_000_000,
    };
    let installed_pos = tasks.clock_rebase().rebase_from_snapshot(saved_high);
    assert!(installed_pos.monotonic_offset_ns > 0);
    assert_eq!(installed_pos.realtime_offset_ns, 0);

    let m1 = tasks.now_nanos(ClockId::Monotonic);
    let b1 = tasks.now_nanos(ClockId::Boottime);
    assert!(
        m1 >= saved_high.monotonic_ns,
        "rebased monotonic ({m1}) must never jump backwards below saved ({})",
        saved_high.monotonic_ns
    );
    assert!(
        b1 >= saved_high.boottime_ns,
        "rebased boottime ({b1}) must never jump backwards below saved ({})",
        saved_high.boottime_ns
    );
    thread::sleep(Duration::from_millis(10));
    let m2 = tasks.now_nanos(ClockId::Monotonic);
    assert!(
        m2 >= m1 + 8_000_000,
        "rebased monotonic must advance smoothly"
    );

    // Verify sleep_interruptible works accurately against the rebased monotonic clock!
    let mut sp = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let dl = tasks
        .clock_rebase()
        .deadline_after(ClockId::Monotonic, 20_000_000);
    assert!(dl.expiry_nanos >= saved_high.monotonic_ns);
    let start = Instant::now();
    assert_eq!(
        tasks.sleep_interruptible(&mut sp.owner, &mut thread, dl, 101),
        SleepResult::Completed
    );
    assert!(start.elapsed() >= Duration::from_millis(18));
    assert!(tasks.now_nanos(ClockId::Monotonic) >= dl.expiry_nanos);

    // 2. Negative monotonic offset (host monotonic jumped ahead of saved snapshot time):
    let cur_host_mono = ClockId::Monotonic.now_nanos();
    let saved_low = cur_host_mono.saturating_sub(5_000_000_000);
    let offsets_neg = ClockOffsets::for_restore(saved_low, saved_low, cur_host_mono, 0);
    assert!(offsets_neg.monotonic_offset_ns < 0);

    // Verify RestartRecord deadline adjustment on parked tasks during restore!
    let armed_dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 10_000_000_000);
    tasks
        .restart_record_mut(&mut sp.owner)
        .set_deadline(armed_dl);
    let parked = tasks.park_owner(sp.owner);
    let delta = ClockOffsets {
        monotonic_offset_ns: 2_000_000_000,
        realtime_offset_ns: 0,
        boottime_offset_ns: 3_000_000_000,
    };
    let adjusted_count = tasks.rebase_clocks_on_restore(offsets_neg, Some(delta));
    assert_eq!(adjusted_count, 1);
    let owner = tasks.resume_owner(parked);
    assert_eq!(
        tasks.restart_record(&owner).deadline(),
        Some(ClockRebase::adjust_deadline(armed_dl, delta))
    );

    // 3. S5b sandbox_epoch bump & clone-reset epoll notification:
    assert_eq!(tasks.sandbox_epoch(), 1);
    assert_eq!(tasks.bump_sandbox_epoch(), 2);
    assert_eq!(tasks.wait_table().sandbox_epoch(), 2);

    let q1 = tasks.wait_table().create_queue(&thread).unwrap();
    let q2 = tasks.wait_table().create_queue(&thread).unwrap();
    let e1 = tasks
        .wait_table()
        .attach(q1, WakeKind::Epoll { target: 1, key: 11 }, 0x1, 0, &thread)
        .unwrap();
    let e2 = tasks
        .wait_table()
        .attach(q2, WakeKind::Async { target: 2, key: 22 }, 0x1, 0, &thread)
        .unwrap();

    let mut deferred = DeferredList::new();
    let (new_epoch, notify_res) = tasks
        .bump_sandbox_epoch_and_notify_all(0x18, &thread, &mut deferred)
        .unwrap();
    assert_eq!(new_epoch, 3);
    assert_eq!(notify_res.deferred_wakes, 2);
    assert_eq!(tasks.wait_table().queue_sandbox_epoch(q1), Some(3));
    assert_eq!(tasks.wait_table().queue_sandbox_epoch(q2), Some(3));

    let mut seen = Vec::new();
    tasks.drain_deferred_list(&mut deferred, &thread, |act| seen.push(act));
    assert_eq!(seen.len(), 2);
    for act in &seen {
        match *act {
            DeferredAction::EpollWake {
                entry,
                sandbox_epoch,
                events,
                ..
            } => {
                assert_eq!(entry, e1);
                assert_eq!(sandbox_epoch, 3);
                assert_eq!(events, 0x18);
            }
            DeferredAction::AsyncWake {
                entry,
                sandbox_epoch,
                events,
                ..
            } => {
                assert_eq!(entry, e2);
                assert_eq!(sandbox_epoch, 3);
                assert_eq!(events, 0x18);
            }
            other => panic!("unexpected deferred action: {other:?}"),
        }
    }

    assert!(tasks.wait_table().destroy_queue(q1, &thread));
    assert!(tasks.wait_table().destroy_queue(q2, &thread));
    let _ = tasks.exit_task(owner, 0, &thread);
}

// ============================================================================
// 11. Audit Regressions: High #2 (`Duration::MAX` & Rule H1), High #3 (exiting
//     barrier), High #4 (STW panic rollback & mutex poison recovery)
// ============================================================================

#[test]
fn regression_stw_duration_max_panic_recovery_and_concurrent_exit() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_reg = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let stw = Arc::new(StopTheWorldCoordinator::new());

    let leader = tasks
        .spawn_init_process(&coord_reg, TaskHandleSet::default())
        .unwrap();
    let tg = leader.thread_group;
    let w_sp = tasks
        .clone_thread(tg, SigSet::EMPTY, &coord_reg, TaskHandleSet::default())
        .unwrap();

    let stop_flag = Arc::new(AtomicBool::new(false));
    let kick_flag = Arc::new(AtomicBool::new(false));
    let hold_in_guest = Arc::new(AtomicBool::new(false));
    let held_in_guest = Arc::new(AtomicBool::new(false));
    let ticks = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(Barrier::new(2));

    let worker = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_flag);
        let t_kick = Arc::clone(&kick_flag);
        let t_hold = Arc::clone(&hold_in_guest);
        let t_held = Arc::clone(&held_in_guest);
        let t_ticks = Arc::clone(&ticks);
        let t_ready = Arc::clone(&ready);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = w_sp.owner;
            t_ready.wait();
            while !t_stop.load(Ordering::Acquire) {
                t_kick.store(false, Ordering::Release);
                reg.while_offline(|| {
                    let s = Instant::now();
                    while !t_kick.load(Ordering::Acquire) && !t_stop.load(Ordering::Acquire) {
                        if t_hold.load(Ordering::Acquire) {
                            t_held.store(true, Ordering::Release);
                        } else if s.elapsed() >= Duration::from_millis(2) {
                            break;
                        }
                        core::hint::spin_loop();
                    }
                    t_held.store(false, Ordering::Release);
                });
                t_ticks.fetch_add(1, Ordering::AcqRel);
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    // Keep leader parked cleanly in its own thread so all tasks can participate in STW.
    let leader_kick = Arc::new(AtomicBool::new(false));
    let leader_worker = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&stop_flag);
        let t_kick = Arc::clone(&leader_kick);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = leader.owner;
            while !t_stop.load(Ordering::Acquire) {
                let ticket = t_tasks.prepare_wait(leader.task);
                let _ = t_tasks.wait_with_ticket(
                    &owner,
                    &mut reg,
                    ticket,
                    WaitKind::Interruptible,
                    Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 10_000_000)),
                );
                let _ = t_kick.swap(false, Ordering::AcqRel);
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        })
    };

    ready.wait();

    // 1. High #2: `Duration::MAX` MUST NOT panic with `Instant + Duration` overflow!
    {
        let guard = stw
            .stop_the_world_with_caller(&tasks, &domain, Some(&coord_reg), Duration::MAX, |_| {
                kick_flag.store(true, Ordering::Release);
                leader_kick.store(true, Ordering::Release);
            })
            .expect("stop_the_world_with_caller(Duration::MAX) must succeed cleanly");
        assert_eq!(guard.parked_count(), 2);
        guard.resume();
    }

    // Hold `worker` inside its simulated vCPU execution (`while_offline`) so it
    // cannot park voluntarily before `stop_the_world` reaches `kick_vcpu`,
    // making the `kick_vcpu` panic path 100% deterministic under any scheduling.
    hold_in_guest.store(true, Ordering::Release);
    while !held_in_guest.load(Ordering::Acquire) {
        thread::yield_now();
    }

    // 2. High #4a: Panic inside `kick_vcpu` triggers RAII rollback guard, clears
    //    stop flags, resumes parked tasks, and leaves `stw_mutex` usable!
    let panic_res = catch_unwind(AssertUnwindSafe(|| {
        let _ = stw.stop_the_world(&tasks, &domain, Duration::from_secs(2), |_| {
            panic!("simulated kick_vcpu panic");
        });
    }));
    hold_in_guest.store(false, Ordering::Release);
    assert!(panic_res.is_err());
    assert!(!stw.is_world_stopped());
    assert!(!tasks.is_task_stop_requested(w_sp.task));
    assert!(!tasks.is_task_stop_requested(leader.task));

    // Confirm worker was NOT left frozen after `kick_vcpu` panic!
    let before = ticks.load(Ordering::Acquire);
    let wait_s = Instant::now();
    while ticks.load(Ordering::Acquire) <= before {
        assert!(
            wait_s.elapsed() < Duration::from_secs(2),
            "worker must resume after kick_vcpu panic rollback"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // 3. High #4b: Panic while holding `WorldStoppedGuard` runs `Drop` resume AND
    //    does NOT poison `stw_mutex` for future stops!
    let guard_panic = catch_unwind(AssertUnwindSafe(|| {
        let _guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(2), |_| {
                kick_flag.store(true, Ordering::Release);
                leader_kick.store(true, Ordering::Release);
            })
            .unwrap();
        panic!("simulated panic while holding WorldStoppedGuard");
    }));
    assert!(guard_panic.is_err());
    assert!(!stw.is_world_stopped());

    // Subsequent STW call MUST recover from the poisoned mutex and succeed!
    {
        let guard = stw
            .stop_the_world(&tasks, &domain, Duration::from_secs(2), |_| {
                kick_flag.store(true, Ordering::Release);
                leader_kick.store(true, Ordering::Release);
            })
            .expect("STW must recover after prior panic while holding WorldStoppedGuard");
        assert_eq!(guard.parked_count(), 2);
        guard.resume();
    }

    // 4. High #3: Concurrent task exits racing STW must NEVER let STW return
    //    `WorldStoppedGuard` while an exiting task is still mutating tables!
    let exit_churn_stop = Arc::new(AtomicBool::new(false));
    let churn_thread = {
        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_stop = Arc::clone(&exit_churn_stop);
        thread::spawn(move || {
            let mut reg = t_domain.register();
            while !t_stop.load(Ordering::Acquire) {
                if let Ok(sp) =
                    t_tasks.clone_thread(tg, SigSet::EMPTY, &reg, TaskHandleSet::default())
                {
                    let _ = t_tasks.exit_task(sp.owner, 0, &reg);
                }
                let _ = reg.park_if_requested(|| {});
                reg.quiesce();
                thread::yield_now();
            }
        })
    };

    for _ in 0..10 {
        let guard = stw
            .stop_the_world_with_caller(
                &tasks,
                &domain,
                Some(&coord_reg),
                Duration::from_secs(2),
                |_| {
                    kick_flag.store(true, Ordering::Release);
                    leader_kick.store(true, Ordering::Release);
                },
            )
            .expect("STW must cleanly wait for any exiting_in_flight task");
        // While WorldStoppedGuard is held (and churn_thread parked or quiescent),
        // every parked task must be cleanly Parked and claimable!
        for &t in guard.parked_tasks() {
            assert_eq!(tasks.ownership_state(t), Some(OwnershipState::Parked));
            assert!(guard.claim_task(t).is_some());
        }
        guard.resume();
        thread::sleep(Duration::from_millis(1));
    }

    exit_churn_stop.store(true, Ordering::Release);
    churn_thread.join().unwrap();

    stop_flag.store(true, Ordering::Release);
    kick_flag.store(true, Ordering::Release);
    leader_kick.store(true, Ordering::Release);
    let _ = tasks.wake_task(leader.task);
    worker.join().unwrap();
    leader_worker.join().unwrap();
}

#[test]
fn clock_rebase_delegates_to_vvar_clock_source_and_falls_back_cleanly() {
    use core::sync::atomic::AtomicBool;
    use rvisor_kernel_task::VvarClockSource;

    let _host = common::test_host();

    struct MockVvar {
        active: AtomicBool,
        mono_ns: u64,
        real_ns: u64,
    }
    impl VvarClockSource for MockVvar {
        fn now_nanos(&self, clock: ClockId) -> Option<u64> {
            if !self.active.load(Ordering::Acquire) {
                return None;
            }
            match clock {
                ClockId::Monotonic | ClockId::MonotonicRaw | ClockId::MonotonicCoarse => {
                    Some(self.mono_ns)
                }
                ClockId::Realtime | ClockId::RealtimeCoarse => Some(self.real_ns),
                ClockId::Boottime => None,
            }
        }
    }

    let rebase = ClockRebase::from_offsets(ClockOffsets {
        monotonic_offset_ns: 100_000_000,
        realtime_offset_ns: 0,
        boottime_offset_ns: 350_000_000,
    });
    let mock = Arc::new(MockVvar {
        active: AtomicBool::new(true),
        mono_ns: 9_000_000_000,
        real_ns: 1_800_000_000_000_000_000,
    });
    assert!(rebase.set_vdso_clock_source(Arc::clone(&mock) as Arc<dyn VvarClockSource>));
    // OnceLock rejects a second installation.
    assert!(!rebase.set_vdso_clock_source(Arc::clone(&mock) as Arc<dyn VvarClockSource>));

    // Active: now_nanos serves from VvarClockSource, Boottime adds (boottime_off - mono_off).
    assert_eq!(rebase.now_nanos(ClockId::Monotonic), 9_000_000_000);
    assert_eq!(rebase.now_nanos(ClockId::MonotonicRaw), 9_000_000_000);
    assert_eq!(rebase.now_nanos(ClockId::MonotonicCoarse), 9_000_000_000);
    assert_eq!(
        rebase.now_nanos(ClockId::Realtime),
        1_800_000_000_000_000_000
    );
    assert_eq!(
        rebase.now_nanos(ClockId::RealtimeCoarse),
        1_800_000_000_000_000_000
    );
    assert_eq!(rebase.now_nanos(ClockId::Boottime), 9_250_000_000);

    // host_now_nanos always bypasses VvarClockSource.
    assert_ne!(rebase.host_now_nanos(ClockId::Monotonic), 9_000_000_000);

    // Frozen/fallback (returns None): seamlessly falls back to host_now_nanos.
    mock.active.store(false, Ordering::Release);
    let host_mono = rebase.host_now_nanos(ClockId::Monotonic);
    let fallback_mono = rebase.now_nanos(ClockId::Monotonic);
    assert!(
        fallback_mono >= host_mono && fallback_mono.saturating_sub(host_mono) < 1_000_000_000,
        "fallback monotonic {fallback_mono} must match host_now_nanos {host_mono}"
    );
    let host_boot = rebase.host_now_nanos(ClockId::Boottime);
    let fallback_boot = rebase.now_nanos(ClockId::Boottime);
    assert!(
        fallback_boot >= host_boot && fallback_boot.saturating_sub(host_boot) < 1_000_000_000,
        "fallback boottime {fallback_boot} must match host_now_nanos {host_boot}"
    );
}
