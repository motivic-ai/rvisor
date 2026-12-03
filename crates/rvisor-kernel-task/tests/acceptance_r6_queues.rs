#![forbid(unsafe_code)]

//! Acceptance tests for Package R6 (task half: signal queues, masks, and
//! shareable signal-handler sets in `rvisor-kernel-task`).

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    FIRST_RT_SIGNAL, KernelSigAction, SA_RESETHAND, SA_RESTART, SA_RESTORER, SIG_BLOCK, SIG_DFL,
    SIG_IGN, SIG_SETMASK, SIG_UNBLOCK, SIGKILL, SIGSTOP, SIGTERM, SIGUSR1, SIGUSR2, SigInfo,
    SigSet,
};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain};
use rvisor_kernel_task::{DefaultSignalAction, SignalDisposition, TaskHandleSet, TaskTables};

#[test]
fn r6_pending_queues_masks_and_uncatchable_signals() {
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

    // 1. Standard signals (1..=31): coalesce when queued twice, preserving first SigInfo.
    let info_first = SigInfo::fault(SIGUSR1, 10, 0x1000);
    let info_second = SigInfo::fault(SIGUSR1, 20, 0x2000);
    assert_eq!(
        tasks.queue_task_signal(task_h, SIGUSR1, info_first, &thread),
        Ok(true)
    );
    assert_eq!(
        tasks.queue_task_signal(task_h, SIGUSR1, info_second, &thread),
        Ok(false),
        "duplicate standard signal must coalesce"
    );

    let first_delivered = tasks
        .dequeue_deliverable_signal(&owner, &thread)
        .expect("SIGUSR1 must be deliverable");
    assert_eq!(first_delivered.signo, SIGUSR1);
    assert_eq!(first_delivered.info.code, 10);
    assert_eq!(first_delivered.info.addr(), 0x1000);
    assert_eq!(
        first_delivered.disposition,
        SignalDisposition::Default(DefaultSignalAction::Terminate)
    );
    assert!(
        tasks.dequeue_deliverable_signal(&owner, &thread).is_none(),
        "coalesced standard signal must deliver only once"
    );

    // 2. Real-time signals (32..=64): FIFO queuing preserving every SigInfo.
    let rt0 = FIRST_RT_SIGNAL;
    let rt1 = FIRST_RT_SIGNAL + 1;
    let mut rt_a = SigInfo::fault(rt0, 1, 0xAAA1);
    rt_a.errno = 11;
    let mut rt_b = SigInfo::fault(rt1, 2, 0xBBB2);
    rt_b.errno = 22;
    let mut rt_c = SigInfo::fault(rt0, 3, 0xCCC3);
    rt_c.errno = 33;

    assert_eq!(
        tasks.queue_task_signal(task_h, rt0, rt_a, &thread),
        Ok(true)
    );
    assert_eq!(
        tasks.queue_task_signal(task_h, rt1, rt_b, &thread),
        Ok(true)
    );
    assert_eq!(
        tasks.queue_task_signal(task_h, rt0, rt_c, &thread),
        Ok(true)
    );

    // Lowest RT signal number delivers first, in strict FIFO order within that signal number.
    let d1 = tasks.dequeue_deliverable_signal(&owner, &thread).unwrap();
    assert_eq!(
        (d1.signo, d1.info.code, d1.info.addr(), d1.info.errno),
        (rt0, 1, 0xAAA1, 11)
    );
    let d2 = tasks.dequeue_deliverable_signal(&owner, &thread).unwrap();
    assert_eq!(
        (d2.signo, d2.info.code, d2.info.addr(), d2.info.errno),
        (rt0, 3, 0xCCC3, 33)
    );
    let d3 = tasks.dequeue_deliverable_signal(&owner, &thread).unwrap();
    assert_eq!(
        (d3.signo, d3.info.code, d3.info.addr(), d3.info.errno),
        (rt1, 2, 0xBBB2, 22)
    );
    assert!(tasks.dequeue_deliverable_signal(&owner, &thread).is_none());

    // Bounded RT queue limit (`RLIMIT_SIGPENDING`) returns EAGAIN when full.
    tasks.set_max_rt_pending(2);
    assert_eq!(
        tasks.queue_group_signal(tg_h, rt0, SigInfo::fault(rt0, 1, 1), &thread),
        Ok(true)
    );
    assert_eq!(
        tasks.queue_group_signal(tg_h, rt0, SigInfo::fault(rt0, 2, 2), &thread),
        Ok(true)
    );
    assert_eq!(
        tasks.queue_group_signal(tg_h, rt0, SigInfo::fault(rt0, 3, 3), &thread),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        tasks
            .dequeue_deliverable_signal(&owner, &thread)
            .unwrap()
            .info
            .code,
        1
    );
    assert_eq!(
        tasks
            .dequeue_deliverable_signal(&owner, &thread)
            .unwrap()
            .info
            .code,
        2
    );
    tasks.set_max_rt_pending(1024);

    // 3. Masking keeps a signal pending without dequeueing; unmasking exposes it.
    let old = tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(SIGUSR2)))
        .unwrap();
    assert_eq!(old, SigSet::EMPTY);
    assert!(tasks.blocked_mask(&owner).contains(SIGUSR2));

    assert_eq!(
        tasks.queue_group_signal(tg_h, SIGUSR2, SigInfo::fault(SIGUSR2, 77, 0x7777), &thread),
        Ok(true)
    );
    assert!(tasks.pending_signals(&owner, &thread).contains(SIGUSR2));
    assert!(!tasks.has_deliverable_signal(&owner, &thread));
    assert!(tasks.dequeue_deliverable_signal(&owner, &thread).is_none());

    let prev = tasks
        .sigprocmask(&mut owner, SIG_UNBLOCK, Some(SigSet::of(SIGUSR2)))
        .unwrap();
    assert!(prev.contains(SIGUSR2));
    assert!(tasks.has_deliverable_signal(&owner, &thread));
    let unmasked = tasks
        .dequeue_deliverable_signal(&owner, &thread)
        .expect("unmasked signal must become deliverable");
    assert_eq!(unmasked.signo, SIGUSR2);
    assert_eq!(unmasked.info.code, 77);
    assert!(unmasked.from_group_queue);

    // 4. SIGKILL and SIGSTOP can NEVER be masked, caught, or ignored.
    let all_bits = SigSet(u64::MAX);
    tasks
        .sigprocmask(&mut owner, SIG_SETMASK, Some(all_bits))
        .unwrap();
    let actual_mask = tasks.blocked_mask(&owner);
    assert!(
        !actual_mask.contains(SIGKILL),
        "SIGKILL must be stripped from blocked mask"
    );
    assert!(
        !actual_mask.contains(SIGSTOP),
        "SIGSTOP must be stripped from blocked mask"
    );
    assert!(actual_mask.contains(SIGTERM));

    // Attempt to ignore or catch SIGKILL and SIGSTOP via sigaction -> EINVAL.
    let ign = KernelSigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let caught = KernelSigAction {
        handler: 0x40_4000,
        flags: SA_RESTART,
        restorer: 0,
        mask: all_bits,
    };
    assert_eq!(
        tasks.sigaction(tg_h, SIGKILL, Some(ign), &thread),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        tasks.sigaction(tg_h, SIGKILL, Some(caught), &thread),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        tasks.sigaction(tg_h, SIGSTOP, Some(ign), &thread),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        tasks.sigaction(tg_h, SIGSTOP, Some(caught), &thread),
        Err(Errno::EINVAL)
    );
    // Read-only query succeeds and returns SIG_DFL.
    assert_eq!(
        tasks
            .sigaction(tg_h, SIGKILL, None, &thread)
            .unwrap()
            .handler,
        SIG_DFL
    );
    assert_eq!(
        tasks
            .sigaction(tg_h, SIGSTOP, None, &thread)
            .unwrap()
            .handler,
        SIG_DFL
    );

    // Even with every other signal masked, SIGKILL and SIGSTOP remain deliverable!
    assert_eq!(
        tasks.queue_group_signal(tg_h, SIGSTOP, SigInfo::default(), &thread),
        Ok(true)
    );
    assert_eq!(
        tasks.queue_group_signal(tg_h, SIGKILL, SigInfo::default(), &thread),
        Ok(true)
    );
    assert!(tasks.has_deliverable_signal(&owner, &thread));
    // SIGKILL is prioritized first.
    let d_kill = tasks.dequeue_deliverable_signal(&owner, &thread).unwrap();
    assert_eq!(d_kill.signo, SIGKILL);
    assert_eq!(
        d_kill.disposition,
        SignalDisposition::Default(DefaultSignalAction::Terminate)
    );
    let d_stop = tasks.dequeue_deliverable_signal(&owner, &thread).unwrap();
    assert_eq!(d_stop.signo, SIGSTOP);
    assert_eq!(
        d_stop.disposition,
        SignalDisposition::Default(DefaultSignalAction::Stop)
    );

    // Clear mask and verify SA_RESETHAND + SIG_IGN discard semantics.
    tasks
        .sigprocmask(&mut owner, SIG_SETMASK, Some(SigSet::EMPTY))
        .unwrap();
    let one_shot = KernelSigAction {
        handler: 0x40_8000,
        flags: SA_RESETHAND,
        restorer: 0x40_9000,
        mask: SigSet::of(SIGKILL).union(SigSet::of(SIGTERM)),
    };
    tasks
        .sigaction(tg_h, SIGUSR1, Some(one_shot), &thread)
        .unwrap();
    // Uncatchable bits stripped from sa_mask too.
    let stored = tasks.sigaction(tg_h, SIGUSR1, None, &thread).unwrap();
    assert!(!stored.mask.contains(SIGKILL));
    assert!(stored.mask.contains(SIGTERM));

    tasks
        .queue_task_signal(task_h, SIGUSR1, SigInfo::default(), &thread)
        .unwrap();
    let d_caught = tasks.dequeue_deliverable_signal(&owner, &thread).unwrap();
    assert_eq!(d_caught.disposition, SignalDisposition::Caught);
    assert_eq!(d_caught.action.handler, 0x40_8000);
    // Handler automatically reset to SIG_DFL by SA_RESETHAND.
    assert_eq!(
        tasks
            .sigaction(tg_h, SIGUSR1, None, &thread)
            .unwrap()
            .handler,
        SIG_DFL
    );

    let _ = tasks.exit_task(owner, 0, &thread);
}

#[test]
fn r6_shared_handler_set_concurrent_sigaction_and_delivery() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let main_thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());

    // Create two thread groups sharing ONE SignalHandlers row (CLONE_SIGHAND).
    let p1 = tasks
        .spawn_init_process(&main_thread, TaskHandleSet::default())
        .unwrap();
    let p2 = tasks
        .clone_process(
            p1.thread_group,
            true, // CLONE_SIGHAND
            SigSet::EMPTY,
            &main_thread,
            TaskHandleSet::default(),
        )
        .unwrap();

    let tg1 = p1.thread_group;
    let tg2 = p2.thread_group;
    let task2 = p2.task;
    let owner1 = p1.owner;
    let owner2 = p2.owner;

    let sh1 = tasks.thread_group_signal_handlers(tg1).unwrap();
    let sh2 = tasks.thread_group_signal_handlers(tg2).unwrap();
    assert_eq!(
        sh1, sh2,
        "CLONE_SIGHAND groups must share one SignalHandlers row"
    );
    assert_eq!(tasks.signal_handlers_refcount(sh1), Some(2));

    // Define a fixed set of valid non-torn configurations to toggle concurrently.
    let valid_a = KernelSigAction {
        handler: 0x1000_A000,
        flags: SA_RESTART | SA_RESTORER,
        restorer: 0x1000_A999,
        mask: SigSet::of(SIGUSR2),
    };
    let valid_b = KernelSigAction {
        handler: 0x2000_B000,
        flags: SA_RESETHAND,
        restorer: 0x2000_B999,
        mask: SigSet::of(SIGTERM),
    };
    let valid_dfl = KernelSigAction {
        handler: SIG_DFL,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let valid_ign = KernelSigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };

    const ITERS: usize = 4_000;
    let barrier = Arc::new(Barrier::new(3));
    let updater_done = Arc::new(AtomicBool::new(false));
    let sender_done = Arc::new(AtomicBool::new(false));
    let delivered_count = Arc::new(AtomicUsize::new(0));

    // Thread 1: mutates shared SignalHandlers via sigaction on tg1.
    let t1_tasks = Arc::clone(&tasks);
    let t1_domain = Arc::clone(&domain);
    let t1_bar = Arc::clone(&barrier);
    let t1_done = Arc::clone(&updater_done);
    let h_updater = thread::spawn(move || {
        let reg = t1_domain.register();
        t1_bar.wait();
        let choices = [valid_a, valid_b, valid_dfl, valid_ign];
        for i in 0..ITERS {
            let act = choices[i % choices.len()];
            let prev = t1_tasks
                .sigaction(tg1, SIGUSR1, Some(act), &reg)
                .expect("sigaction on shared handler set must succeed");
            assert!(
                prev == valid_a || prev == valid_b || prev == valid_dfl || prev == valid_ign,
                "observed torn previous KernelSigAction: {prev:?}"
            );
            if (i & 0xff) == 0xff {
                thread::yield_now();
            }
        }
        // Leave SIGUSR1 caught before signalling completion so the final
        // post-barrier wave from `h_sender` is never discarded as SIG_IGN even
        // on heavily loaded 2-vCPU CI runners.
        let prev = t1_tasks
            .sigaction(tg1, SIGUSR1, Some(valid_a), &reg)
            .expect("final sigaction must succeed");
        assert!(
            prev == valid_a || prev == valid_b || prev == valid_dfl || prev == valid_ign,
            "observed torn previous KernelSigAction: {prev:?}"
        );
        t1_done.store(true, Ordering::Release);
    });

    // Thread 2: delivers signals on tg2 (LockLevel::ThreadGroupSignal -> SignalHandlers).
    let t2_tasks = Arc::clone(&tasks);
    let t2_domain = Arc::clone(&domain);
    let t2_bar = Arc::clone(&barrier);
    let t2_updater_done = Arc::clone(&updater_done);
    let t2_sender_done = Arc::clone(&sender_done);
    let t2_deliv = Arc::clone(&delivered_count);
    let h_deliver = thread::spawn(move || {
        let mut reg = t2_domain.register();
        t2_bar.wait();
        while !t2_updater_done.load(Ordering::Acquire)
            || !t2_sender_done.load(Ordering::Acquire)
            || t2_tasks.has_deliverable_signal(&owner2, &reg)
        {
            if let Some(d) = t2_tasks.dequeue_deliverable_signal(&owner2, &reg) {
                assert_eq!(d.signo, SIGUSR1);
                // Must NEVER see SIG_IGN returned as delivered, and must NEVER see torn fields!
                assert_ne!(d.action.handler, SIG_IGN);
                assert!(
                    d.action == valid_a || d.action == valid_b || d.action == valid_dfl,
                    "observed torn delivered KernelSigAction: {:?}",
                    d.action
                );
                t2_deliv.fetch_add(1, Ordering::Relaxed);
            } else {
                reg.quiesce();
                thread::yield_now();
            }
        }
        owner2
    });

    // Thread 3: queues signals into tg2/task2 concurrently.
    let t3_tasks = Arc::clone(&tasks);
    let t3_domain = Arc::clone(&domain);
    let t3_bar = Arc::clone(&barrier);
    let t3_updater_done = Arc::clone(&updater_done);
    let t3_sender_done = Arc::clone(&sender_done);
    let h_sender = thread::spawn(move || {
        let reg = t3_domain.register();
        t3_bar.wait();
        let mut i = 0usize;
        while i < ITERS || !t3_updater_done.load(Ordering::Acquire) {
            if (i & 1) == 0 {
                let _ = t3_tasks.queue_task_signal(task2, SIGUSR1, SigInfo::default(), &reg);
            } else {
                let _ = t3_tasks.queue_group_signal(tg2, SIGUSR1, SigInfo::default(), &reg);
            }
            i += 1;
            if (i & 0xff) == 0xff {
                thread::yield_now();
            }
        }
        // Queue a guaranteed non-ignored final wave after `h_updater` has
        // installed `valid_a`.
        for j in 0..16usize {
            if (j & 1) == 0 {
                let _ = t3_tasks.queue_task_signal(task2, SIGUSR1, SigInfo::default(), &reg);
            } else {
                let _ = t3_tasks.queue_group_signal(tg2, SIGUSR1, SigInfo::default(), &reg);
            }
        }
        t3_sender_done.store(true, Ordering::Release);
    });

    h_updater.join().unwrap();
    h_sender.join().unwrap();
    let owner2 = h_deliver.join().unwrap();
    assert!(
        delivered_count.load(Ordering::Acquire) > 0,
        "expected concurrent signal deliveries across shared handler set"
    );

    // Install caught SIGUSR1 + ignored SIGUSR2 on shared set before execve isolation test.
    tasks
        .sigaction(tg1, SIGUSR1, Some(valid_a), &main_thread)
        .unwrap();
    tasks
        .sigaction(tg1, SIGUSR2, Some(valid_ign), &main_thread)
        .unwrap();
    assert_eq!(
        tasks.sigaction(tg2, SIGUSR1, None, &main_thread).unwrap(),
        valid_a
    );
    assert_eq!(
        tasks
            .sigaction(tg2, SIGUSR2, None, &main_thread)
            .unwrap()
            .handler,
        SIG_IGN
    );

    // Swapping tg2's handler set on execve isolates it from tg1:
    // - caught handlers reset to SIG_DFL
    // - SIG_IGN handlers preserved
    let mut deferred = DeferredList::new();
    let new_sh2 = tasks
        .execve_reset_signal_handlers(tg2, &main_thread, &mut deferred)
        .unwrap();
    assert_ne!(
        new_sh2, sh1,
        "execve must allocate a fresh SignalHandlers row"
    );
    assert_eq!(tasks.thread_group_signal_handlers(tg1), Some(sh1));
    assert_eq!(tasks.thread_group_signal_handlers(tg2), Some(new_sh2));
    assert_eq!(tasks.signal_handlers_refcount(sh1), Some(1));
    assert_eq!(tasks.signal_handlers_refcount(new_sh2), Some(1));

    // tg2: SIGUSR1 reset to SIG_DFL, SIGUSR2 preserved as SIG_IGN.
    assert_eq!(
        tasks
            .sigaction(tg2, SIGUSR1, None, &main_thread)
            .unwrap()
            .handler,
        SIG_DFL
    );
    assert_eq!(
        tasks
            .sigaction(tg2, SIGUSR2, None, &main_thread)
            .unwrap()
            .handler,
        SIG_IGN
    );
    // tg1: unaffected, still holds valid_a for SIGUSR1.
    assert_eq!(
        tasks.sigaction(tg1, SIGUSR1, None, &main_thread).unwrap(),
        valid_a
    );

    // Mutating tg1 after execve does NOT affect tg2, and mutating tg2 does NOT affect tg1.
    tasks
        .sigaction(tg1, SIGTERM, Some(valid_b), &main_thread)
        .unwrap();
    assert_eq!(
        tasks
            .sigaction(tg2, SIGTERM, None, &main_thread)
            .unwrap()
            .handler,
        SIG_DFL
    );
    tasks
        .sigaction(tg2, SIGUSR1, Some(valid_b), &main_thread)
        .unwrap();
    assert_eq!(
        tasks.sigaction(tg1, SIGUSR1, None, &main_thread).unwrap(),
        valid_a
    );

    // Cleanup and verify deferred SignalHandlers release when refcount reaches 0.
    assert!(tasks.exit_task(owner2, 0, &main_thread));
    assert!(
        tasks
            .reap_thread_group(tg2, &main_thread, &mut deferred)
            .unwrap()
    );
    assert!(tasks.exit_task(owner1, 0, &main_thread));
    assert!(
        tasks
            .reap_thread_group(tg1, &main_thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &main_thread, |_| {});
    assert!(!tasks.signal_handlers_table().is_live(sh1));
    assert!(!tasks.signal_handlers_table().is_live(new_sh2));
}

#[test]
fn signal_handlers_signalfd_wq_lazy_alloc_and_pollfree_teardown() {
    use rvisor_kernel_abi::epoll::EPOLLHUP;
    use rvisor_kernel_task::{DeferredAction, WakeKind};

    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let mut deferred = DeferredList::new();

    // Spawn two thread groups sharing one SignalHandlers row (CLONE_SIGHAND).
    let p1 = tasks
        .spawn_init_process(&thread, TaskHandleSet::default())
        .unwrap();
    let p2 = tasks
        .clone_process(
            p1.thread_group,
            true, // CLONE_SIGHAND
            SigSet::EMPTY,
            &thread,
            TaskHandleSet::default(),
        )
        .unwrap();
    let (tg1, owner1) = (p1.thread_group, p1.owner);
    let (tg2, owner2) = (p2.thread_group, p2.owner);
    let sh1 = tasks.thread_group_signal_handlers(tg1).unwrap();
    assert_eq!(tasks.thread_group_signal_handlers(tg2), Some(sh1));
    assert_eq!(tasks.signal_handlers_refcount(sh1), Some(2));

    // Lazy allocation: normal processes without signalfd have no signalfd WaitQueue.
    assert_eq!(tasks.signalfd_wait_queue_if_present(sh1), None);

    let wq1 = tasks.ensure_signalfd_wait_queue(sh1, &thread).unwrap();
    assert_eq!(tasks.signalfd_wait_queue_if_present(sh1), Some(wq1));
    assert_eq!(
        tasks
            .ensure_task_signalfd_wait_queue(owner2.handle(), &thread)
            .unwrap(),
        wq1,
        "CLONE_SIGHAND siblings must share one signalfd WaitQueue"
    );

    // Attach an epoll watch on sh1's signalfd queue.
    let _we = tasks
        .wait_table()
        .attach(wq1, WakeKind::Epoll { target: 42, key: 7 }, 0, 0, &thread)
        .unwrap();
    assert_eq!(tasks.wait_table().queue_len(wq1), Some(1));

    // execve on tg2 allocates a new SignalHandlers row; sh1 still has refcount 1 (tg1)
    // so sh1's queue must remain live and must NOT emit pollfree yet.
    let new_sh2 = tasks
        .execve_reset_signal_handlers(tg2, &thread, &mut deferred)
        .unwrap();
    assert_ne!(new_sh2, sh1);
    assert_eq!(tasks.signalfd_wait_queue_if_present(new_sh2), None);
    let mut wakes = Vec::new();
    tasks.drain_deferred_list(&mut deferred, &thread, |a| wakes.push(a));
    assert!(wakes.is_empty());
    assert_eq!(tasks.wait_table().queue_len(wq1), Some(1));

    // Reaping tg1 drops sh1 refcount to 0 -> wake_up_pollfree (EPOLLHUP) + queue destroyed!
    assert!(tasks.exit_task(owner1, 0, &thread));
    assert!(
        tasks
            .reap_thread_group(tg1, &thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &thread, |a| wakes.push(a));
    assert_eq!(wakes.len(), 1);
    match wakes[0] {
        DeferredAction::EpollWake {
            target,
            key,
            events,
            ..
        } => {
            assert_eq!(target, 42);
            assert_eq!(key, 7);
            assert_ne!(events & EPOLLHUP, 0);
        }
        other => panic!("expected EpollWake with EPOLLHUP, got {other:?}"),
    }
    assert_eq!(
        tasks.wait_table().queue_len(wq1),
        None,
        "teardown must destroy sh1's signalfd WaitQueue"
    );
    assert!(!tasks.signal_handlers_table().is_live(sh1));

    // Cleanup tg2.
    assert!(tasks.exit_task(owner2, 0, &thread));
    assert!(
        tasks
            .reap_thread_group(tg2, &thread, &mut deferred)
            .unwrap()
    );
    tasks.drain_deferred_list(&mut deferred, &thread, |_| {});
    assert!(!tasks.signal_handlers_table().is_live(new_sh2));
}
