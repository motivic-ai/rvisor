#![forbid(unsafe_code)]

//! Acceptance tests for Package R4 (`rvisor-kernel-task` v0).

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGTERM, SIGUSR1, SigInfo, SigSet};
use rvisor_kernel_abi::time::{CLOCK_MONOTONIC, CLOCK_REALTIME, Timespec};
use rvisor_kernel_arch::arm64::syscall::SYS_NANOSLEEP;
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, FdTable, FileDescription, FsContext, Namespace, WaitQueue,
};
use rvisor_kernel_table::{
    DeferredList, GlobalLock, Handle, OwnershipState, Plain, QuiescenceDomain, held_lock_count,
};
use rvisor_kernel_task::{
    ClockId, ClockRebase, DeferredAction, RESTART_FLAG_ACTIVE, RESTART_FLAG_BYPASS_SECCOMP,
    RESTART_FLAG_DEADLINE_ARMED, RESTART_FLAG_SAVED_SIGMASK, RestartKind, RestartRecord,
    SleepResult, TaskHandleSet, TaskTables, WaitKind, WaitResult, WakeKind, timespec_to_nanos,
};

#[test]
fn r4_task_ownership_word_mediates_private_row() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    let spawned = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let task_h = spawned.task;
    let mut owner = spawned.owner;

    // Populate both general registers and the separate FP-state column.
    tasks.general_regs_mut(&mut owner).x[0] = 0x1111_2222_3333_4444;
    tasks.general_regs_mut(&mut owner).pc = 0x40_1000;
    tasks.fp_state_mut(&mut owner).vregs[3] = [0xDEAD_BEEF, 0xCAFE_BABE];
    tasks.fp_state_mut(&mut owner).fpsr = 0x1234;
    tasks.private_state_mut(&mut owner).clear_child_tid = 0x7000_0008;

    assert_eq!(tasks.ownership_state(task_h), Some(OwnershipState::Running));

    // (1) While Running (both online AND offline for quiescence / guest execution),
    //     another thread MUST NOT be able to claim the private row.
    {
        let tasks_other = Arc::clone(&tasks);
        let claimed = thread::spawn(move || tasks_other.try_claim_task(task_h).is_some())
            .join()
            .unwrap();
        assert!(!claimed, "running online task must not be claimable");
    }

    thread.while_offline(|| {
        assert_eq!(tasks.ownership_state(task_h), Some(OwnershipState::Running));
        let tasks_other = Arc::clone(&tasks);
        let claimed = thread::spawn(move || tasks_other.try_claim_task(task_h).is_some())
            .join()
            .unwrap();
        assert!(
            !claimed,
            "offline quiescence transition must NOT relinquish private row ownership"
        );
        // Owner retains private access while offline (e.g. Platform::run).
        assert_eq!(tasks.general_regs(&owner).pc, 0x40_1000);
        assert_eq!(tasks.fp_state(&owner).vregs[3], [0xDEAD_BEEF, 0xCAFE_BABE]);
    });

    // (2) Once parked, another thread can claim, inspect/mutate, and release the private row.
    let parked = tasks.park_owner(owner);
    assert_eq!(tasks.ownership_state(task_h), Some(OwnershipState::Parked));

    let claim_acquired = Arc::new(Barrier::new(2));
    let allow_release = Arc::new(Barrier::new(2));
    let claim_done = Arc::new(AtomicBool::new(false));

    let t_tasks = Arc::clone(&tasks);
    let t_acq = Arc::clone(&claim_acquired);
    let t_rel = Arc::clone(&allow_release);
    let t_done = Arc::clone(&claim_done);
    let claimer = thread::spawn(move || {
        let mut claim = t_tasks
            .try_claim_task(task_h)
            .expect("parked task must be claimable");
        assert_eq!(
            t_tasks.ownership_state(task_h),
            Some(OwnershipState::Claimed)
        );
        // Double claim while Claimed must fail.
        assert!(t_tasks.try_claim_task(task_h).is_none());

        // Inspect existing values written by owner.
        assert_eq!(
            t_tasks.general_regs_claimed(&claim).x[0],
            0x1111_2222_3333_4444
        );
        assert_eq!(
            t_tasks.fp_state_claimed(&claim).vregs[3],
            [0xDEAD_BEEF, 0xCAFE_BABE]
        );
        assert_eq!(
            t_tasks.private_state_claimed(&claim).clear_child_tid,
            0x7000_0008
        );

        // Mutate private columns while holding exclusive ClaimedPrivateGuard.
        t_tasks.general_regs_claimed_mut(&mut claim).pc = 0x40_2000;
        t_tasks.fp_state_claimed_mut(&mut claim).vregs[3] = [0xAAAA_BBBB, 0xCCCC_DDDD];
        t_tasks.fp_state_claimed_mut(&mut claim).fpcr = 0x5678;
        t_tasks.restart_record_claimed_mut(&mut claim).phase = 7;

        t_acq.wait();
        t_rel.wait();
        // Hold briefly while owner tests blocking resume, then release.
        thread::sleep(Duration::from_millis(15));
        t_done.store(true, Ordering::Release);
        drop(claim);
    });

    claim_acquired.wait();

    // (3) While Claimed, owner CANNOT win ownership back.
    let parked = tasks
        .try_resume_owner(parked)
        .err()
        .expect("owner must not resume while another thread holds ClaimedPrivateGuard");

    // Blocking resume must wait until the claimer releases its guard.
    allow_release.wait();
    let owner = tasks.resume_owner(parked);
    assert!(
        claim_done.load(Ordering::Acquire),
        "owner must not resume before claimer releases ClaimedPrivateGuard"
    );
    claimer.join().unwrap();

    assert_eq!(tasks.ownership_state(task_h), Some(OwnershipState::Running));
    assert_eq!(tasks.general_regs(&owner).pc, 0x40_2000);
    assert_eq!(tasks.fp_state(&owner).vregs[3], [0xAAAA_BBBB, 0xCCCC_DDDD]);
    assert_eq!(tasks.fp_state(&owner).fpcr, 0x5678);
    assert_eq!(tasks.restart_record(&owner).phase, 7);
}

#[test]
fn r4_restart_record_column_stores_pins_progress_and_absolute_expiry() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    // Fixed-layout, zero-padding verification.
    assert_eq!(
        core::mem::size_of::<RestartRecord>(),
        RestartRecord::PLAIN_SIZE
    );
    assert_eq!(RestartRecord::PLAIN_SIZE, 128);

    // Higher-kind handles stored via core markers (zero upward crate deps).
    let initial_handles = TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(10, 3),
        fd_table: Handle::<FdTable>::from_raw_parts(11, 5),
        fs_context: Handle::<FsContext>::from_raw_parts(12, 7),
        credentials: Handle::<Credentials>::from_raw_parts(13, 9),
        namespace: Handle::<Namespace>::from_raw_parts(14, 11),
    };
    let spawned = tasks.spawn_init_process(&thread, initial_handles).unwrap();
    let task_h = spawned.task;
    let mut owner = spawned.owner;

    assert_eq!(tasks.task_handles(&thread, task_h), Some(initial_handles));

    let pinned_fd0 = Handle::<FileDescription>::from_raw_parts(42, 17);
    let pinned_fd1 = Handle::<FileDescription>::from_raw_parts(99, 23);
    let pinned_wq = Handle::<WaitQueue>::from_raw_parts(7, 3);
    let deadline = ClockRebase::new().deadline_after(ClockId::Monotonic, 5_000_000_000);
    let saved_mask = SigSet::of(SIGUSR1).union(SigSet::of(SIGTERM));

    // Arm restart record before blocking.
    {
        let rec = tasks.restart_record_mut(&mut owner);
        rec.arm(64, RestartKind::StopTheWorld, 3);
        rec.pinned_fd0 = pinned_fd0;
        rec.pinned_fd1 = pinned_fd1;
        rec.pinned_wait_queue = pinned_wq;
        rec.pinned_aux = 0xCAFE_0001;
        rec.bytes_transferred = 16_384;
        rec.args = [3, 0x2000_0000, 65_536, 0, 0x3000_0000, 1];
        rec.set_deadline(deadline);
        rec.set_saved_sigmask(saved_mask);
        rec.set_bypass_seccomp(true);
    }

    let expected = *tasks.restart_record(&owner);
    let bytes_before = expected.to_plain_bytes();
    assert_eq!(bytes_before.len(), 128);
    assert_eq!(RestartRecord::read_plain(&bytes_before), expected);

    // Simulate unwind -> park -> snapshot claim -> restore -> resume.
    let parked = tasks.park_owner(owner);
    {
        let claim = tasks.try_claim_task(task_h).unwrap();
        let snap_rec = *tasks.restart_record_claimed(&claim);
        assert_eq!(snap_rec, expected);
        assert_eq!(snap_rec.to_plain_bytes(), bytes_before);
    }
    let mut owner = tasks.resume_owner(parked);

    // Round-trip retrieval on syscall restart.
    let resumed = *tasks.restart_record(&owner);
    assert!(resumed.is_active());
    assert_eq!(
        resumed.flags,
        RESTART_FLAG_ACTIVE
            | RESTART_FLAG_DEADLINE_ARMED
            | RESTART_FLAG_SAVED_SIGMASK
            | RESTART_FLAG_BYPASS_SECCOMP
    );
    assert_eq!(resumed.kind(), RestartKind::StopTheWorld);
    assert_eq!(resumed.syscall_nr, 64);
    assert_eq!(resumed.phase, 3);
    assert_eq!(resumed.pinned_fd0, pinned_fd0);
    assert_eq!(resumed.pinned_fd1, pinned_fd1);
    assert_eq!(resumed.pinned_wait_queue, pinned_wq);
    assert_eq!(resumed.pinned_aux, 0xCAFE_0001);
    assert_eq!(resumed.bytes_transferred, 16_384);
    assert_eq!(resumed.deadline(), Some(deadline));
    assert_eq!(resumed.saved_sigmask(), Some(saved_mask));
    assert!(resumed.bypass_seccomp());
    assert_eq!(resumed.args, [3, 0x2000_0000, 65_536, 0, 0x3000_0000, 1]);

    // Clearing resets cleanly to zeroed inactive state.
    tasks.restart_record_mut(&mut owner).clear();
    assert!(!tasks.restart_record(&owner).is_active());
    assert_eq!(tasks.restart_record(&owner).deadline(), None);
}

#[test]
fn r4_two_wait_kinds_interruptible_vs_short() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let coord_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    // Enforce no-lock-across-blocking invariant via go_offline().
    {
        let mut t = domain.register();
        let spawned = tasks
            .spawn_init_process(&t, TaskHandleSet::default())
            .unwrap();
        let lock = GlobalLock::new(LockLevel::PipeOrSocket);
        let _g = lock.write();
        let ticket = tasks.prepare_wait(spawned.task);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = tasks.wait_with_ticket(
                &spawned.owner,
                &mut t,
                ticket,
                WaitKind::Interruptible,
                None,
            );
        }));
        assert!(
            panicked.is_err(),
            "blocking while holding a kernel lock guard must panic"
        );
        drop(_g);
        let _ = tasks.exit_task(spawned.owner, 0, &t);
    }

    // (1a) Interruptible wait wakes early on stop-the-world, unwinds, and parks.
    {
        let spawned = tasks
            .spawn_init_process(&coord_thread, TaskHandleSet::default())
            .unwrap();
        let task_h = spawned.task;
        let owner = spawned.owner;

        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let worker = thread::spawn(move || {
            let mut reg = t_domain.register();
            let mut owner = owner;
            t_tasks
                .restart_record_mut(&mut owner)
                .arm(63, RestartKind::Sys, 1);

            let ticket = t_tasks.prepare_wait(task_h);
            let res =
                t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Interruptible, None);
            assert_eq!(res, WaitResult::InterruptedByStop);

            // RestartRecord survives unwind.
            assert_eq!(t_tasks.restart_record(&owner).phase, 1);

            // Park at safe point for stop-the-world.
            let (owner, did_park) = t_tasks.park_if_stop_requested(owner, &mut reg);
            assert!(did_park);
            let _ = t_tasks.exit_task(owner, 0, &reg);
        });

        // Wait until worker is actively blocked in Interruptible wait.
        let spin_start = Instant::now();
        while !tasks.waiters().is_in_interruptible_wait(task_h) {
            assert!(
                spin_start.elapsed() < Duration::from_secs(2),
                "worker did not enter Interruptible wait"
            );
            thread::yield_now();
        }

        // Offline for quiescence during wait does NOT surrender PrivateOwner!
        assert_eq!(tasks.ownership_state(task_h), Some(OwnershipState::Running));
        assert!(tasks.try_claim_task(task_h).is_none());

        // Stop-the-world wakes the interruptible waiter so it parks cleanly.
        tasks.request_stop_all();
        assert!(
            tasks.wait_all_parked(Some(&coord_thread), Duration::from_secs(2)),
            "interruptible task must unwind and park on stop-the-world"
        );
        assert_eq!(tasks.ownership_state(task_h), Some(OwnershipState::Parked));
        {
            let claim = tasks
                .try_claim_task(task_h)
                .expect("parked task must be claimable during stop");
            assert_eq!(tasks.restart_record_claimed(&claim).phase, 1);
        }
        tasks.unpark_all();
        worker.join().unwrap();
    }

    // (1b) Interruptible wait wakes early on an unblocked pending signal.
    {
        let spawned = tasks
            .spawn_init_process(&coord_thread, TaskHandleSet::default())
            .unwrap();
        let task_h = spawned.task;
        let tg_h = spawned.thread_group;
        let owner = spawned.owner;

        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let worker = thread::spawn(move || {
            let mut reg = t_domain.register();
            let ticket = t_tasks.prepare_wait(task_h);
            let res =
                t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Interruptible, None);
            assert_eq!(res, WaitResult::InterruptedBySignal);
            let _ = t_tasks.exit_task(owner, 0, &reg);
        });

        let spin_start = Instant::now();
        while !tasks.waiters().is_in_interruptible_wait(task_h) {
            assert!(spin_start.elapsed() < Duration::from_secs(2));
            thread::yield_now();
        }
        tasks
            .queue_group_signal(tg_h, SIGTERM, SigInfo::default(), &coord_thread)
            .unwrap();
        worker.join().unwrap();
    }

    // (2) Short wait (pager fetch) IGNORES stop-the-world and signals until completion.
    {
        let spawned = tasks
            .spawn_init_process(&coord_thread, TaskHandleSet::default())
            .unwrap();
        let task_h = spawned.task;
        let tg_h = spawned.thread_group;
        let owner = spawned.owner;
        let short_completed = Arc::new(AtomicBool::new(false));

        let t_tasks = Arc::clone(&tasks);
        let t_domain = Arc::clone(&domain);
        let t_done = Arc::clone(&short_completed);
        let worker = thread::spawn(move || {
            let mut reg = t_domain.register();
            let ticket = t_tasks.prepare_wait(task_h);
            let res = t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Short, None);
            assert_eq!(
                res,
                WaitResult::Woken,
                "Short wait must ignore stop-the-world and signals until event completes"
            );
            t_done.store(true, Ordering::Release);

            // After finishing the short wait and committing, reach safe point and park.
            let (owner, did_park) = t_tasks.park_if_stop_requested(owner, &mut reg);
            assert!(did_park);
            let _ = t_tasks.exit_task(owner, 0, &reg);
        });

        let spin_start = Instant::now();
        while !tasks.waiters().is_in_short_wait(task_h) {
            assert!(spin_start.elapsed() < Duration::from_secs(2));
            thread::yield_now();
        }

        // Issue BOTH a stop-the-world request AND an unblocked signal while in Short wait.
        tasks.request_stop_all();
        tasks
            .queue_group_signal(tg_h, SIGTERM, SigInfo::default(), &coord_thread)
            .unwrap();

        // Stop coordinator times out because the Short wait refuses to abort mid-commit!
        let parked_early = tasks.wait_all_parked(Some(&coord_thread), Duration::from_millis(60));
        assert!(
            !parked_early,
            "stop-the-world must time out rather than aborting a Short wait"
        );
        assert!(
            !short_completed.load(Ordering::Acquire),
            "Short wait must still be blocked until pager event completes"
        );
        assert!(tasks.waiters().is_in_short_wait(task_h));

        // Now complete the simulated pager fetch -> task finishes Short wait and parks!
        assert!(tasks.wake_task(task_h));
        assert!(
            tasks.wait_all_parked(Some(&coord_thread), Duration::from_secs(2)),
            "once Short wait completes, task must park at its safe point"
        );
        assert!(short_completed.load(Ordering::Acquire));

        tasks.unpark_all();
        worker.join().unwrap();
    }
}

#[test]
fn r4_wait_table_wakes_tasks_inline_and_defers_epoll_async() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let notifier_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let wait_table = tasks.wait_table();

    let queue = wait_table.create_queue(&notifier_thread).unwrap();
    assert_eq!(wait_table.sandbox_epoch(), 1);
    assert_eq!(wait_table.queue_sandbox_epoch(queue), Some(1));

    // Spawn a real task that blocks waiting on this queue.
    let spawned = tasks
        .spawn_init_process(&notifier_thread, TaskHandleSet::default())
        .unwrap();
    let task_h = spawned.task;
    let owner = spawned.owner;

    let task_entry = wait_table
        .attach(
            queue,
            WakeKind::Task { task: task_h },
            0x1,
            0,
            &notifier_thread,
        )
        .unwrap();
    let epoll_entry = wait_table
        .attach(
            queue,
            WakeKind::Epoll {
                target: 0xE001,
                key: 101,
            },
            0x1,
            0,
            &notifier_thread,
        )
        .unwrap();
    let async_entry = wait_table
        .attach(
            queue,
            WakeKind::Async {
                target: 0xA002,
                key: 202,
            },
            0x1,
            0,
            &notifier_thread,
        )
        .unwrap();

    // Verify Guard Form 2 ownership tracking.
    assert_eq!(wait_table.owner_of(task_entry), Some(queue));
    assert_eq!(wait_table.owner_of(epoll_entry), Some(queue));
    assert_eq!(wait_table.owner_of(async_entry), Some(queue));
    assert_eq!(wait_table.queue_len(queue), Some(3));

    let ticket = tasks.prepare_wait(task_h);
    let task_woke = Arc::new(AtomicBool::new(false));
    let t_tasks = Arc::clone(&tasks);
    let t_domain = Arc::clone(&domain);
    let t_woke = Arc::clone(&task_woke);
    let waiter_thread = thread::spawn(move || {
        let mut reg = t_domain.register();
        let res = t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Interruptible, None);
        assert_eq!(res, WaitResult::Woken);
        t_woke.store(true, Ordering::Release);
        let _ = t_tasks.exit_task(owner, 0, &reg);
    });

    let spin_start = Instant::now();
    while !tasks.waiters().is_in_interruptible_wait(task_h) {
        assert!(spin_start.elapsed() < Duration::from_secs(2));
        thread::yield_now();
    }

    // Hold a simulated subsystem lock (LockLevel::PipeOrSocket = 120 < WaitQueue = 150).
    let pipe_lock = GlobalLock::new(LockLevel::PipeOrSocket);
    let mut deferred = DeferredList::new();
    let epoll_ran = AtomicUsize::new(0);
    let async_ran = AtomicUsize::new(0);

    {
        let _pipe_guard = pipe_lock.write();
        assert_eq!(held_lock_count(), 1);

        let mut inline_woken = Vec::new();
        let notify_res = wait_table
            .notify_with_inline_observer(queue, 0x1, &notifier_thread, &mut deferred, |t| {
                inline_woken.push(t)
            })
            .unwrap();

        assert_eq!(notify_res.task_wakes, 1);
        assert_eq!(notify_res.deferred_wakes, 2);
        assert_eq!(inline_woken, vec![task_h]);
        assert_eq!(deferred.len(), 2);

        // The blocked Task thread MUST wake immediately while the subsystem lock is STILL held.
        let wake_wait = Instant::now();
        while !task_woke.load(Ordering::Acquire) {
            assert!(
                wake_wait.elapsed() < Duration::from_secs(2),
                "Task entry was not woken inline under WaitQueue lock"
            );
            thread::yield_now();
        }

        // Epoll and Async MUST NOT have executed while the subsystem lock is held.
        assert_eq!(epoll_ran.load(Ordering::Acquire), 0);
        assert_eq!(async_ran.load(Ordering::Acquire), 0);

        // Attempting to drain deferred wakes while STILL holding PipeOrSocket MUST panic!
        let drain_panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = tasks.drain_deferred_list(&mut deferred, &notifier_thread, |_| {});
        }));
        assert!(
            drain_panicked.is_err(),
            "draining deferred wakes while holding a subsystem lock must panic"
        );
    }

    // Subsystem lock dropped (`held_lock_count() == 0`): now drain deferred wakes in FIFO order.
    assert_eq!(held_lock_count(), 0);
    let mut observed = Vec::new();
    let drained = tasks.drain_deferred_list(&mut deferred, &notifier_thread, |action| {
        assert_eq!(held_lock_count(), 0);
        match action {
            DeferredAction::EpollWake { .. } => {
                epoll_ran.fetch_add(1, Ordering::Relaxed);
            }
            DeferredAction::AsyncWake { .. } => {
                async_ran.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        observed.push(action);
    });
    assert_eq!(drained, 2);
    assert_eq!(epoll_ran.load(Ordering::Acquire), 1);
    assert_eq!(async_ran.load(Ordering::Acquire), 1);
    assert_eq!(
        observed,
        vec![
            DeferredAction::EpollWake {
                entry: epoll_entry,
                queue,
                target: 0xE001,
                key: 101,
                sandbox_epoch: 1,
                events: 0x1,
            },
            DeferredAction::AsyncWake {
                entry: async_entry,
                queue,
                target: 0xA002,
                key: 202,
                sandbox_epoch: 1,
                events: 0x1,
            },
        ]
    );

    waiter_thread.join().unwrap();

    // Clone sandbox_epoch bump distinguishes pre-clone vs post-clone wakes (Issue #13).
    assert_eq!(wait_table.bump_sandbox_epoch(), 2);
    let clone_res = wait_table
        .notify_clone_reset(queue, 0x18, &notifier_thread, &mut deferred)
        .unwrap();
    assert_eq!(clone_res.deferred_wakes, 2);
    assert_eq!(wait_table.queue_sandbox_epoch(queue), Some(2));
    let mut clone_epochs = Vec::new();
    tasks.drain_deferred_list(&mut deferred, &notifier_thread, |action| match action {
        DeferredAction::EpollWake {
            sandbox_epoch,
            events,
            ..
        }
        | DeferredAction::AsyncWake {
            sandbox_epoch,
            events,
            ..
        } => clone_epochs.push((sandbox_epoch, events)),
        _ => {}
    });
    assert_eq!(clone_epochs, vec![(2, 0x18), (2, 0x18)]);

    assert!(wait_table.destroy_queue(queue, &notifier_thread));
}

#[test]
fn r4_clocks_and_interruptible_sleep_via_host() {
    let host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    // 1. Verify monotonic and realtime clocks read strictly through rvisor_kernel_core::host().
    assert_eq!(ClockId::from_raw(CLOCK_MONOTONIC), Ok(ClockId::Monotonic));
    assert_eq!(ClockId::from_raw(CLOCK_REALTIME), Ok(ClockId::Realtime));
    assert_eq!(ClockId::from_raw(999), Err(Errno::EINVAL));
    assert_eq!(
        timespec_to_nanos(Timespec {
            tv_sec: -1,
            tv_nsec: 0
        }),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        timespec_to_nanos(Timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000_000
        }),
        Err(Errno::EINVAL)
    );

    let mono_before = host.monotonic_reads();
    let t_mono = ClockId::Monotonic.now_nanos();
    assert!(
        host.monotonic_reads() > mono_before,
        "CLOCK_MONOTONIC must read through Host::monotonic_nanos"
    );
    assert!(
        t_mono >= 10_000_000_000,
        "CLOCK_MONOTONIC must reflect Host base offset"
    );

    let rt_before = host.realtime_reads();
    let t_rt = ClockId::Realtime.now_nanos();
    assert!(
        host.realtime_reads() > rt_before,
        "CLOCK_REALTIME must read through Host::realtime_nanos"
    );
    assert!(
        t_rt >= 1_700_000_000_000_000_000,
        "CLOCK_REALTIME must reflect Host base offset"
    );

    // 2. Normal completion on deadline (CLOCK_MONOTONIC).
    let spawned = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let mut owner = spawned.owner;
    let start_ns = ClockId::Monotonic.now_nanos();
    let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 25_000_000); // 25 ms
    let res = tasks.sleep_interruptible(&mut owner, &mut thread, dl, SYS_NANOSLEEP);
    assert_eq!(res, SleepResult::Completed);
    let end_ns = ClockId::Monotonic.now_nanos();
    assert!(
        end_ns >= dl.expiry_nanos && end_ns.saturating_sub(start_ns) >= 25_000_000,
        "sleep must not return before its armed absolute deadline"
    );
    assert!(
        !tasks.restart_record(&owner).is_active(),
        "completed sleep must clear RestartRecord"
    );

    // 3. Early signal wakeup computes exact remaining time from stored absolute deadline.
    {
        let task_h = spawned.task;
        let tg_h = spawned.thread_group;
        let dl_long = ClockRebase::new().deadline_after(ClockId::Monotonic, 3_000_000_000); // 3 s

        let s_tasks = Arc::clone(&tasks);
        let s_domain = Arc::clone(&domain);
        let sender = thread::spawn(move || {
            let reg = s_domain.register();
            while !s_tasks.waiters().is_in_interruptible_wait(task_h) {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(20));
            s_tasks
                .queue_group_signal(tg_h, SIGUSR1, SigInfo::default(), &reg)
                .unwrap();
        });

        let sleep_res = tasks.sleep_interruptible(&mut owner, &mut thread, dl_long, SYS_NANOSLEEP);
        sender.join().unwrap();

        match sleep_res {
            SleepResult::InterruptedBySignal { remaining_nanos } => {
                // Stored absolute deadline in RestartRecord matches exact expiry.
                assert_eq!(tasks.restart_record(&owner).deadline(), Some(dl_long));
                let now_after = ClockId::Monotonic.now_nanos();
                let upper = dl_long.expiry_nanos.saturating_sub(start_ns);
                let lower = dl_long.expiry_nanos.saturating_sub(now_after);
                assert!(
                    remaining_nanos >= lower && remaining_nanos <= upper,
                    "remaining_nanos ({remaining_nanos}) must derive from stored absolute deadline [{lower}..={upper}]"
                );
                assert!(
                    remaining_nanos > 2_000_000_000 && remaining_nanos < 3_000_000_000,
                    "expected ~2.98s remaining, got {remaining_nanos}"
                );
            }
            other => panic!("expected InterruptedBySignal, got {other:?}"),
        }
        // Dequeue the pending SIGUSR1 before next test phase.
        let delivered = tasks
            .dequeue_deliverable_signal(&owner, &thread)
            .expect("SIGUSR1 must be deliverable");
        assert_eq!(delivered.signo, SIGUSR1);
        tasks.restart_record_mut(&mut owner).clear();
    }

    // 4. Stop-the-world interruption preserves exact absolute expiry and resumes without drift.
    {
        let task_h = spawned.task;
        let s_tasks = Arc::clone(&tasks);
        let stopper = thread::spawn(move || {
            while !s_tasks.waiters().is_in_interruptible_wait(task_h) {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(15));
            s_tasks.request_stop_all();
        });

        let first_res = tasks.sleep_interruptible_resumable(
            &mut owner,
            &mut thread,
            ClockId::Monotonic,
            60_000_000, // 60 ms
            SYS_NANOSLEEP,
        );
        stopper.join().unwrap();

        let saved_dl = tasks
            .restart_record(&owner)
            .deadline()
            .expect("stop interruption must keep armed absolute deadline");
        assert!(matches!(first_res, SleepResult::InterruptedByStop { .. }));
        assert!(tasks.restart_record(&owner).bypass_seccomp());

        // Clear stop and resume: must reuse saved_dl (NOT arm a brand new 60 ms duration).
        tasks.unpark_all();
        let resumed_res = tasks.sleep_interruptible_resumable(
            &mut owner,
            &mut thread,
            ClockId::Monotonic,
            10_000_000_000, // huge fallback that MUST be ignored because RestartRecord has saved_dl!
            SYS_NANOSLEEP,
        );
        assert_eq!(resumed_res, SleepResult::Completed);
        assert!(ClockId::Monotonic.now_nanos() >= saved_dl.expiry_nanos);
    }

    // 5. CLOCK_REALTIME jump immediately satisfies an armed CLOCK_REALTIME absolute deadline.
    {
        let task_h = spawned.task;
        let rt_dl = ClockRebase::new().deadline_after(ClockId::Realtime, 10_000_000_000); // +10 s wall clock
        let s_tasks = Arc::clone(&tasks);
        let jumper = thread::spawn(move || {
            while !s_tasks.waiters().is_in_interruptible_wait(task_h) {
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(15));
            host.advance_realtime_nanos(11_000_000_000); // jump wall clock +11 s
            s_tasks.waiters().wake_all_for_clock_change();
        });

        let started = Instant::now();
        let rt_res = tasks.sleep_interruptible(&mut owner, &mut thread, rt_dl, SYS_NANOSLEEP);
        jumper.join().unwrap();

        assert_eq!(rt_res, SleepResult::Completed);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "CLOCK_REALTIME jump past absolute deadline must complete immediately"
        );
    }

    let _ = tasks.exit_task(owner, 0, &thread);
}
