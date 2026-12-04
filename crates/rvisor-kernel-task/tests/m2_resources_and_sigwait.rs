#![forbid(unsafe_code)]

//! Resource limits, task identity, `dequeue_signal_in_set` and the futex
//! `still_current` revalidation hook.

mod common;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SI_KERNEL, SIG_IGN, SIGCHLD, SIGCONT, SIGHUP, SIGKILL, SIGSTOP, SIGTERM,
    SIGTRAP, SIGTSTP, SIGTTOU, SIGUSR1, SIGUSR2, SIGWINCH, SigInfo, SigSet,
};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{
    ClockId, Deadline, ExitStatus, FUTEX_BITSET_MATCH_ANY, ForkOptions, FutexError, FutexKey,
    FutexMemError, GroupResources, GroupStop, GuestFutexMemory, RLIM_INFINITY, RLIMIT_NOFILE,
    RLIMIT_STACK, RLimit, SignalFdNotifier, SpawnedTask, TaskHandleSet, TaskTables,
    ThreadCloneOptions, WCONTINUED, WNOHANG, WUNTRACED, WaitResult, wifcontinued, wifstopped,
};

fn handles() -> TaskHandleSet {
    TaskHandleSet {
        address_space: Handle::<AddressSpace>::from_raw_parts(1, 1),
        ..TaskHandleSet::default()
    }
}

#[test]
fn rlimits_default_inherit_and_validate() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let tg = init.thread_group;

    assert_eq!(
        tasks.rlimit(tg, RLIMIT_NOFILE).unwrap(),
        RLimit {
            cur: 1024,
            max: 4096
        }
    );
    assert_eq!(
        tasks.rlimit(tg, RLIMIT_STACK).unwrap(),
        GroupResources::linux_default().limits[RLIMIT_STACK as usize]
    );
    assert_eq!(tasks.rlimit(tg, 16), Err(Errno::EINVAL));
    assert_eq!(
        tasks.set_rlimit(tg, RLIMIT_STACK, RLimit { cur: 2, max: 1 }),
        Err(Errno::EINVAL)
    );
    let new = RLimit {
        cur: 1 << 20,
        max: RLIM_INFINITY,
    };
    let old = tasks.set_rlimit(tg, RLIMIT_STACK, new).unwrap();
    assert_eq!(old.cur, 8 << 20);
    tasks.set_dumpable(tg, 0).unwrap();
    assert_eq!(tasks.set_dumpable(tg, 2), Err(Errno::EINVAL));

    let child = tasks
        .clone_process(tg, false, SigSet::EMPTY, &thread, handles())
        .unwrap();
    assert_eq!(tasks.rlimit(child.thread_group, RLIMIT_STACK).unwrap(), new);
    assert_eq!(tasks.dumpable(child.thread_group).unwrap(), 0);
    tasks
        .set_rlimit(child.thread_group, RLIMIT_STACK, RLimit { cur: 1, max: 1 })
        .unwrap();
    assert_eq!(
        tasks.rlimit(tg, RLIMIT_STACK).unwrap(),
        new,
        "child copy is private"
    );

    tasks.exit_task(child.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn comm_truncates_and_pdeathsig_validates() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();

    assert_eq!(tasks.comm(init.task), [0u8; 16]);
    tasks.set_comm(init.task, b"0123456789abcdefXYZ");
    assert_eq!(&tasks.comm(init.task), b"0123456789abcde\0");
    tasks.set_comm(init.task, b"sh\0junk");
    assert_eq!(&tasks.comm(init.task)[..3], b"sh\0");

    assert_eq!(tasks.set_pdeathsig(init.task, 65), Err(Errno::EINVAL));
    tasks.set_pdeathsig(init.task, SIGUSR1).unwrap();
    assert_eq!(tasks.pdeathsig(init.task), SIGUSR1);
    tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn dequeue_signal_in_set_ignores_mask_and_never_takes_sigkill() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let mut init = tasks.spawn_init_process(&thread, handles()).unwrap();
    tasks.set_blocked_mask(
        &mut init.owner,
        SigSet::of(SIGUSR1).union(SigSet::of(SIGUSR2)),
    );

    tasks
        .queue_task_signal(init.task, SIGUSR2, SigInfo::default(), &thread)
        .unwrap();
    tasks
        .queue_group_signal(init.thread_group, SIGUSR1, SigInfo::default(), &thread)
        .unwrap();
    let only_usr1 = SigSet::of(SIGUSR1);
    let got = tasks
        .dequeue_signal_in_set(&init.owner, &thread, only_usr1)
        .unwrap();
    assert_eq!(got.signo, SIGUSR1, "group queue searched too");
    assert!(
        tasks
            .dequeue_signal_in_set(&init.owner, &thread, only_usr1)
            .is_none()
    );
    assert!(
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGUSR2)
    );

    tasks
        .queue_task_signal(init.task, SIGKILL, SigInfo::default(), &thread)
        .unwrap();
    let all = SigSet(u64::MAX);
    assert!(
        tasks
            .dequeue_signal_in_set(&init.owner, &thread, all)
            .is_none()
    );
    assert!(
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGKILL)
    );
    tasks.exit_task(init.owner, 0, &thread);
}

/// Memory whose backing "changes" after the value check, as a CoW break would.
struct StaleAfterCheck {
    word: AtomicU32,
    current: bool,
}

impl GuestFutexMemory for StaleAfterCheck {
    fn load_u32_nonfaulting(&self, _uaddr: u64) -> Result<u32, FutexMemError> {
        Ok(self.word.load(Ordering::Acquire))
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        _uaddr: u64,
        _expected: u32,
        _desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        Err(FutexMemError::Fault)
    }

    fn still_current(&self) -> bool {
        self.current
    }
}

#[test]
fn ignored_signal_is_dropped_only_while_neither_blocked_nor_waited_for() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let (task, tg, mut owner) = (init.task, init.thread_group, init.owner);
    let set = SigSet::of(SIGWINCH);
    let info = SigInfo::default();
    // Whether a `SIGWINCH` (ignored by default) sent now is kept, to the task and to the group.
    let kept = |owner: &_| {
        [
            tasks.queue_task_signal(task, SIGWINCH, info, &thread),
            tasks.queue_group_signal(tg, SIGWINCH, info, &thread),
        ]
        .map(|queued| {
            let taken = tasks.dequeue_signal_in_set(owner, &thread, set).is_some();
            assert_eq!(queued, Ok(taken));
            taken
        })
    };

    assert_eq!(kept(&owner), [false, false]);
    let old = tasks.begin_sigwait(&mut owner, set);
    assert_eq!(kept(&owner), [true, true], "waited for");
    tasks.end_sigwait(&mut owner, old);
    assert_eq!(kept(&owner), [false, false]);

    tasks.set_blocked_mask(&mut owner, set);
    for wait in 0..2 {
        assert_eq!(kept(&owner), [true, true], "blocked, before wait {wait}");
        let old = tasks.begin_sigwait(&mut owner, set);
        assert_eq!(old, set);
        assert_eq!(tasks.blocked_mask(&owner), SigSet::EMPTY);
        assert_eq!(kept(&owner), [true, true], "in wait {wait}");
        tasks.end_sigwait(&mut owner, old);
        assert_eq!(tasks.blocked_mask(&owner), set);
    }
    assert_eq!(kept(&owner), [true, true], "blocked, after the waits");
    tasks.exit_task(owner, 0, &thread);
}

#[test]
fn futex_wait_unqueues_and_retries_when_backing_went_stale() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let mut init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let key = FutexKey::Private {
        address_space: Handle::<AddressSpace>::from_raw_parts(1, 1),
        uaddr: 0x1000,
    };
    let mem = StaleAfterCheck {
        word: AtomicU32::new(0),
        current: false,
    };
    let res = tasks.futex_table().futex_wait_bitset(
        &tasks,
        &mut init.owner,
        key,
        0,
        FUTEX_BITSET_MATCH_ANY,
        None,
        &mem,
        &mut thread,
    );
    assert_eq!(res, Err(FutexError::WouldFault(0x1000)));
    assert_eq!(
        tasks.futex_table().live_waiter_count(),
        0,
        "waiter unqueued"
    );
    tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn comm_is_inherited_by_clone_and_fork_and_set_from_exec_path() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    tasks.set_comm_from_exec_path(init.task, b"/usr/bin/busybox");
    assert_eq!(&tasks.comm(init.task)[..8], b"busybox\0");
    tasks.set_pdeathsig(init.task, SIGUSR1).unwrap();

    let th = tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    for t in [th.task, child.task] {
        assert_eq!(tasks.comm(t), tasks.comm(init.task));
        assert_eq!(tasks.pdeathsig(t), 0, "pdeathsig is never inherited");
    }
    tasks.exit_task(th.owner, 0, &thread);
    tasks.exit_task(child.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

/// Review of #290, non-blocking 6: `setsid` is `EPERM` whenever any process
/// group already has `pgid == caller pid`, not only the caller's own.
#[test]
fn setsid_rejects_a_pid_that_still_names_a_process_group() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let a = tasks
        .clone_process(init.thread_group, false, SigSet::EMPTY, &thread, handles())
        .unwrap();
    tasks.set_pgid(a.thread_group, 0).unwrap();
    let b = tasks
        .clone_process(a.thread_group, false, SigSet::EMPTY, &thread, handles())
        .unwrap();
    assert_eq!(
        tasks.thread_group_pgid_sid(b.thread_group).unwrap().0,
        a.tgid
    );
    // A leaves its own group for init's; B keeps group `a.tgid` alive.
    tasks.set_pgid(a.thread_group, init.tgid).unwrap();
    assert_eq!(tasks.set_sid(a.thread_group), Err(Errno::EPERM));
    // Once B leaves too, nothing names group `a.tgid` and A may start a session.
    tasks.set_pgid(b.thread_group, init.tgid).unwrap();
    assert_eq!(tasks.set_sid(a.thread_group), Ok(a.tgid));
    tasks.exit_task(b.owner, 0, &thread);
    tasks.exit_task(a.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

/// Linux `prepare_signal`: generating `SIGCONT` ends a group stop and discards
/// pending stop signals of the group and of every thread, task-directed ones
/// included; generating a stop signal discards a pending `SIGCONT`.
#[test]
fn sigcont_generation_continues_the_group_and_cancels_pending_stops() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let th = tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg = init.thread_group;
    let info = SigInfo::default();
    let pending = |owner| tasks.pending_signals(owner, &thread);

    assert_eq!(
        tasks.enter_task_group_stop(tg, init.task, SIGSTOP, false, &thread),
        GroupStop::Started
    );
    assert!(tasks.is_group_stopped(tg));
    assert!(pending(&th.owner).contains(SIGSTOP));
    tasks
        .queue_group_signal(tg, SIGTSTP, info, &thread)
        .unwrap();
    tasks
        .queue_task_signal(init.task, SIGTTOU, info, &thread)
        .unwrap();

    tasks
        .queue_group_signal(tg, SIGCONT, info, &thread)
        .unwrap();
    assert!(!tasks.is_group_stopped(tg));
    for owner in [&init.owner, &th.owner] {
        let p = pending(owner);
        for s in [SIGSTOP, SIGTSTP, SIGTTOU, SIGCONT] {
            assert!(!p.contains(s), "signal {s} still pending");
        }
    }

    // Task-directed: `tgkill(SIGSTOP)` then `tgkill(SIGCONT)` leaves nothing.
    tasks
        .queue_task_signal(th.task, SIGSTOP, info, &thread)
        .unwrap();
    tasks
        .queue_task_signal(th.task, SIGCONT, info, &thread)
        .unwrap();
    assert!(!pending(&th.owner).contains(SIGSTOP));

    // A caught `SIGCONT` stays queued for its handler until a stop signal.
    let handler = KernelSigAction {
        handler: 0x4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(tg, SIGCONT, Some(handler), &thread)
        .unwrap();
    tasks
        .queue_task_signal(th.task, SIGCONT, info, &thread)
        .unwrap();
    assert!(pending(&th.owner).contains(SIGCONT));
    tasks
        .queue_group_signal(tg, SIGTSTP, info, &thread)
        .unwrap();
    assert!(!pending(&th.owner).contains(SIGCONT));
}

#[test]
fn job_control_continue_cancels_sibling_stop() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let sibling = tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg = init.thread_group;
    tasks
        .queue_task_signal(init.task, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let stop = tasks
        .dequeue_deliverable_signal(&init.owner, &thread)
        .unwrap();
    assert_eq!(stop.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg, init.task, stop.signo, true, &thread),
        GroupStop::Started
    );
    assert!(
        tasks
            .pending_signals(&sibling.owner, &thread)
            .contains(SIGSTOP)
    );
    tasks
        .queue_group_signal(tg, SIGCONT, SigInfo::default(), &thread)
        .unwrap();
    assert!(
        !tasks
            .pending_signals(&sibling.owner, &thread)
            .contains(SIGSTOP),
        "sibling still has SIGSTOP after SIGCONT"
    );
    assert!(
        tasks
            .dequeue_deliverable_signal(&sibling.owner, &thread)
            .is_none()
    );
    assert!(!tasks.is_group_stopped(tg));
}

#[test]
fn job_control_opposite_senders_leave_only_the_later_signal() {
    struct StopOnSigchld {
        tasks: Arc<TaskTables>,
        group: Handle<ThreadGroup>,
        target: Option<Handle<Task>>,
    }
    impl SignalFdNotifier for StopOnSigchld {
        fn on_signal_queued(
            &self,
            _: Handle<ThreadGroup>,
            _: Option<Handle<Task>>,
            signo: i32,
            thread: &RegisteredThread,
        ) {
            if signo == SIGCHLD {
                let info = SigInfo::default();
                if let Some(task) = self.target {
                    self.tasks
                        .queue_task_signal(task, SIGSTOP, info, thread)
                        .unwrap();
                } else {
                    self.tasks
                        .queue_group_signal(self.group, SIGSTOP, info, thread)
                        .unwrap();
                }
            }
        }
    }

    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let stop_and_cont_pending = [true, false].map(|task_directed| {
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let mut parent = tasks.spawn_init_process(&thread, handles()).unwrap();
        let mut child = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &thread)
            .unwrap();
        let tg = child.thread_group;
        let sibling = tasks
            .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        tasks.notify_group_stopped(tg, SIGSTOP, &thread);
        tasks.set_blocked_mask(&mut child.owner, SigSet::of(SIGCONT));
        tasks.set_blocked_mask(&mut parent.owner, SigSet::of(SIGCHLD));
        let notifier: Arc<dyn SignalFdNotifier> = Arc::new(StopOnSigchld {
            tasks: Arc::clone(&tasks),
            group: tg,
            target: (!task_directed).then_some(sibling.task),
        });
        tasks.set_signalfd_notifier(Arc::downgrade(&notifier));

        // The continue report sends a stop before the outer send queues its signal: the
        // continue came first, so the stop discards it.
        let info = SigInfo::default();
        if task_directed {
            tasks
                .queue_task_signal(child.task, SIGCONT, info, &thread)
                .unwrap();
        } else {
            tasks
                .queue_group_signal(tg, SIGCONT, info, &thread)
                .unwrap();
        }
        [
            tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGCONT),
        ]
    });
    assert_eq!(
        stop_and_cont_pending,
        [[true, false]; 2],
        "a SIGCONT was queued after the stop that followed its continue"
    );
}

fn wait_status(
    tasks: &TaskTables,
    parent: &SpawnedTask,
    child: &SpawnedTask,
    options: u32,
    thread: &mut RegisteredThread,
) -> Option<i32> {
    tasks
        .wait_for_child(
            &parent.owner,
            child.tgid as i32,
            options | WNOHANG,
            thread,
            &mut DeferredList::new(),
        )
        .unwrap()
        .map(|r| r.wstatus)
}

/// What a `SIGCONT` sender left behind: a `SIGCONT` pending for the child, the group
/// stopped, a continue for the parent to collect beyond the first.
type Left = (bool, bool, bool);

/// A stopped child that blocks `SIGCONT` is sent one, group-directed. The sender is held
/// after it has reported the continue and before it queues the signal; the parent
/// collects the continue, `between` runs, and the sender is released.
fn continue_held_after_its_report(
    between: impl FnOnce(&TaskTables, &SpawnedTask, &mut SpawnedTask, &mut RegisteredThread),
) -> Left {
    struct HoldAtSigchld {
        armed: AtomicBool,
        held: mpsc::SyncSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl SignalFdNotifier for HoldAtSigchld {
        fn on_signal_queued(
            &self,
            _: Handle<ThreadGroup>,
            _: Option<Handle<Task>>,
            signo: i32,
            _: &RegisteredThread,
        ) {
            if signo == SIGCHLD && self.armed.swap(false, Ordering::SeqCst) {
                self.held.send(()).unwrap();
                let release = self.release.lock().unwrap();
                release.recv_timeout(Duration::from_secs(10)).unwrap();
            }
        }
    }

    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let mut parent = tasks.spawn_init_process(&thread, handles()).unwrap();
    let mut child = tasks
        .fork_process(&parent.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;
    tasks.set_blocked_mask(&mut child.owner, SigSet::of(SIGCONT));
    tasks.notify_group_stopped(tg, SIGSTOP, &thread);
    tasks.set_blocked_mask(&mut parent.owner, SigSet::of(SIGCHLD));
    assert!(wait_status(&tasks, &parent, &child, WUNTRACED, &mut thread).is_some_and(wifstopped));
    let (held, is_held) = mpsc::sync_channel(1);
    let (release, released) = mpsc::sync_channel(1);
    let notifier: Arc<dyn SignalFdNotifier> = Arc::new(HoldAtSigchld {
        armed: AtomicBool::new(true),
        held,
        release: Mutex::new(released),
    });
    tasks.set_signalfd_notifier(Arc::downgrade(&notifier));

    std::thread::scope(|s| {
        let sender = s.spawn(|| {
            let sender = domain.register();
            tasks
                .queue_group_signal(tg, SIGCONT, SigInfo::default(), &sender)
                .unwrap();
        });
        is_held.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            wait_status(&tasks, &parent, &child, WCONTINUED, &mut thread).is_some_and(wifcontinued)
        );
        between(&tasks, &parent, &mut child, &mut thread);
        release.send(()).unwrap();
        sender.join().unwrap();
    });
    (
        tasks
            .pending_signals(&child.owner, &thread)
            .contains(SIGCONT),
        tasks.is_group_stopped(tg),
        wait_status(&tasks, &parent, &child, WCONTINUED, &mut thread).is_some_and(wifcontinued),
    )
}

fn stop_child(
    tasks: &TaskTables,
    parent: &SpawnedTask,
    child: &SpawnedTask,
    thread: &mut RegisteredThread,
) {
    let tg = child.thread_group;
    tasks
        .queue_group_signal(tg, SIGSTOP, SigInfo::default(), thread)
        .unwrap();
    let stop = tasks
        .dequeue_deliverable_signal(&child.owner, thread)
        .unwrap();
    assert_eq!(stop.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg, child.task, stop.signo, true, thread),
        GroupStop::Started
    );
    assert!(wait_status(tasks, parent, child, WUNTRACED, thread).is_some_and(wifstopped));
}

fn second_continue(
    tasks: &TaskTables,
    parent: &SpawnedTask,
    child: &SpawnedTask,
    thread: &mut RegisteredThread,
) {
    let stopped = tasks.is_group_stopped(child.thread_group);
    tasks
        .queue_group_signal(child.thread_group, SIGCONT, SigInfo::default(), thread)
        .unwrap();
    let taken = tasks.dequeue_signal_in_set(&child.owner, thread, SigSet::of(SIGCONT));
    assert!(taken.is_some());
    let continued = wait_status(tasks, parent, child, WCONTINUED, thread);
    assert_eq!(continued.is_some_and(wifcontinued), stopped);
}

/// One `SIGCONT` ends one stop: a stop that the child entered and the parent collected
/// after the continue was reported is still there when the sender finishes. From the
/// kernel lead's reviewer.
#[test]
fn job_control_one_continue_does_not_end_a_later_stop() {
    let left = continue_held_after_its_report(|tasks, parent, child, thread| {
        stop_child(tasks, parent, child, thread);
    });
    assert_eq!(left, (false, true, false));
}

/// Generating a stop signal discards a pending `SIGCONT` whatever becomes of the stop
/// signal, so one generated after the continue was reported leaves the sender nothing to
/// queue: an ignored one, one taken by `sigwait`, one that stopped the group until a
/// second `SIGCONT`, one that a second `SIGCONT` discarded. Schedules from the kernel
/// lead's reviewer.
#[test]
fn job_control_stop_signal_after_the_continue_discards_its_sigcont() {
    let ignore = KernelSigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let tstp = |tasks: &TaskTables, child: &SpawnedTask, thread: &RegisteredThread| {
        tasks
            .queue_group_signal(child.thread_group, SIGTSTP, SigInfo::default(), thread)
            .unwrap()
    };
    let block_tstp = |tasks: &TaskTables, child: &mut SpawnedTask| {
        let mask = SigSet::of(SIGCONT).union(SigSet::of(SIGTSTP));
        tasks.set_blocked_mask(&mut child.owner, mask);
    };
    let left = [
        continue_held_after_its_report(|tasks, _, child, thread| {
            tasks
                .sigaction(child.thread_group, SIGTSTP, Some(ignore), thread)
                .unwrap();
            assert!(!tstp(tasks, child, thread));
        }),
        continue_held_after_its_report(|tasks, _, child, thread| {
            block_tstp(tasks, child);
            assert!(tstp(tasks, child, thread));
            let taken = tasks.dequeue_signal_in_set(&child.owner, thread, SigSet::of(SIGTSTP));
            assert!(taken.is_some());
        }),
        continue_held_after_its_report(|tasks, parent, child, thread| {
            stop_child(tasks, parent, child, thread);
            second_continue(tasks, parent, child, thread);
        }),
        continue_held_after_its_report(|tasks, parent, child, thread| {
            block_tstp(tasks, child);
            assert!(tstp(tasks, child, thread));
            second_continue(tasks, parent, child, thread);
        }),
    ];
    assert_eq!(left, [(false, false, false); 4]);
}

/// A ptrace stop is not a stop signal: one entered after the continue was reported
/// stays, and the `SIGCONT` is queued beside it.
#[test]
fn job_control_ptrace_stop_after_the_continue_keeps_its_sigcont() {
    let left = continue_held_after_its_report(|tasks, _, child, thread| {
        let tg = child.thread_group;
        tasks.ptrace_traceme(tg).unwrap();
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, child.task, trap, false, thread),
            GroupStop::Started
        );
    });
    assert_eq!(left, (true, true, false));
}

/// Issue #2544: tracee-side substitution for a stop signal supplied on
/// `PTRACE_CONT` while an ordinary `SIGCONT` sender is held between its
/// continue report and queueing:
/// - Unblocked, ignored `SIGTSTP`: taken directly and dropped with no
///   job-control side effects, so the delayed `SIGCONT` is still queued.
/// - Blocked `SIGTSTP`: requeued thread-directed with `stop_generation`
///   incremented, so the delayed `SIGCONT` is discarded and only `SIGTSTP`
///   remains pending.
#[test]
fn job_control_stop_signal_from_the_tracer_substitutes_by_tracee_mask() {
    let resumed_with_tstp = |blocked: bool| {
        let mut tstp_pending_after = false;
        let left = continue_held_after_its_report(|tasks, parent, child, thread| {
            let tg = child.thread_group;
            let ignore = KernelSigAction {
                handler: SIG_IGN,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            };
            tasks.sigaction(tg, SIGTSTP, Some(ignore), thread).unwrap();
            if blocked {
                let mask = SigSet::of(SIGCONT).union(SigSet::of(SIGTSTP));
                tasks.set_blocked_mask(&mut child.owner, mask);
            }
            tasks.ptrace_traceme(tg).unwrap();
            let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
            assert_eq!(
                tasks.enter_task_group_stop(tg, child.task, trap, false, thread),
                GroupStop::Started
            );
            tasks
                .ptrace_cont(parent.thread_group, tg, SIGTSTP, false, thread)
                .unwrap();
            // Tracee consumes the recorded substitute signal on stop exit.
            assert!(
                tasks
                    .resolve_ptrace_substitute_signal(&child.owner, thread)
                    .is_none()
            );
            let pending = tasks.pending_signals(&child.owner, thread);
            tstp_pending_after = pending.contains(SIGTSTP);
            assert_eq!(tstp_pending_after, blocked);
        });
        (left, tstp_pending_after)
    };
    assert_eq!(resumed_with_tstp(false), ((true, false, false), false));
    assert_eq!(resumed_with_tstp(true), ((false, false, false), true));
}

/// Issue #2544: `PTRACE_CONT` / `PTRACE_DETACH` with `SIGCONT` does not emit
/// `WCONTINUED` / `SIGCHLD`, preserves a pending blocked `SIGTSTP` when
/// `SIGCONT` is unblocked, and discards pending `SIGTSTP` (without
/// `WCONTINUED`) when `SIGCONT` is blocked.
#[test]
fn job_control_sigcont_from_the_tracer_substitutes_without_wcontinued() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let parent = tasks.spawn_init_process(&thread, handles()).unwrap();

    for detach in [false, true] {
        for block_cont in [false, true] {
            let mut child = tasks
                .fork_process(&parent.owner, ForkOptions::default(), &thread)
                .unwrap();
            let tg = child.thread_group;
            let mut mask = SigSet::of(SIGTSTP);
            if block_cont {
                mask = mask.union(SigSet::of(SIGCONT));
            }
            tasks.set_blocked_mask(&mut child.owner, mask);
            tasks
                .queue_group_signal(tg, SIGTSTP, SigInfo::default(), &thread)
                .unwrap();
            assert!(
                tasks
                    .pending_signals(&child.owner, &thread)
                    .contains(SIGTSTP)
            );

            tasks.ptrace_traceme(tg).unwrap();
            let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
            assert_eq!(
                tasks.enter_task_group_stop(tg, child.task, trap, false, &thread),
                GroupStop::Started
            );
            assert!(
                wait_status(&tasks, &parent, &child, WUNTRACED, &mut thread)
                    .is_some_and(wifstopped)
            );

            tasks
                .ptrace_cont(parent.thread_group, tg, SIGCONT, detach, &thread)
                .unwrap();
            assert!(
                tasks
                    .resolve_ptrace_substitute_signal(&child.owner, &thread)
                    .is_none()
            );

            // Never reports WCONTINUED to parent.
            assert!(
                wait_status(&tasks, &parent, &child, WCONTINUED, &mut thread).is_none(),
                "ptrace resume (detach={detach}, block_cont={block_cont}) must not report WCONTINUED"
            );
            let pending = tasks.pending_signals(&child.owner, &thread);
            if block_cont {
                assert!(pending.contains(SIGCONT));
                assert!(!pending.contains(SIGTSTP));
            } else {
                assert!(!pending.contains(SIGCONT));
                assert!(pending.contains(SIGTSTP));
            }
            tasks.exit_task(child.owner, 0, &thread);
        }
    }
    tasks.exit_task(parent.owner, 0, &thread);
}

/// The parent can collect the continue, and has its `SIGCHLD`, before a thread of the
/// child can take the `SIGCONT`.
#[test]
fn job_control_continue_is_reported_before_the_signal_is_pending() {
    struct AtSigchld {
        tasks: Arc<TaskTables>,
        child: (Handle<Task>, Handle<ThreadGroup>),
        cont_pending: Mutex<Vec<bool>>,
    }
    impl SignalFdNotifier for AtSigchld {
        fn on_signal_queued(
            &self,
            _: Handle<ThreadGroup>,
            _: Option<Handle<Task>>,
            signo: i32,
            _: &RegisteredThread,
        ) {
            if signo == SIGCHLD {
                let (task, tg) = self.child;
                let pending = self.tasks.pending_signals_for_handles(task, tg);
                self.cont_pending
                    .lock()
                    .unwrap()
                    .push(pending.contains(SIGCONT));
            }
        }
    }

    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    for task_directed in [true, false] {
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let mut parent = tasks.spawn_init_process(&thread, handles()).unwrap();
        let mut child = tasks
            .fork_process(&parent.owner, ForkOptions::default(), &thread)
            .unwrap();
        let tg = child.thread_group;
        tasks.notify_group_stopped(tg, SIGSTOP, &thread);
        tasks.set_blocked_mask(&mut child.owner, SigSet::of(SIGCONT));
        tasks.set_blocked_mask(&mut parent.owner, SigSet::of(SIGCHLD));
        let at_sigchld = Arc::new(AtSigchld {
            tasks: Arc::clone(&tasks),
            child: (child.task, tg),
            cont_pending: Mutex::new(Vec::new()),
        });
        let notifier: Arc<dyn SignalFdNotifier> = at_sigchld.clone();
        tasks.set_signalfd_notifier(Arc::downgrade(&notifier));

        let info = SigInfo::default();
        if task_directed {
            tasks
                .queue_task_signal(child.task, SIGCONT, info, &thread)
                .unwrap();
        } else {
            tasks
                .queue_group_signal(tg, SIGCONT, info, &thread)
                .unwrap();
        }
        assert_eq!(*at_sigchld.cont_pending.lock().unwrap(), [false]);
        assert!(
            tasks
                .pending_signals(&child.owner, &thread)
                .contains(SIGCONT)
        );
        let continued = tasks
            .wait_for_child(
                &parent.owner,
                child.tgid as i32,
                WCONTINUED | WNOHANG,
                &mut thread,
                &mut DeferredList::new(),
            )
            .unwrap()
            .unwrap();
        assert!(wifcontinued(continued.wstatus));
    }
}

/// A `SIGCONT` sent once the stop is visible finds every sibling's `SIGSTOP` to discard,
/// whatever the stopping thread is doing at that moment. From the kernel lead's reviewer.
#[test]
fn job_control_continue_racing_the_stop_leaves_no_sibling_stop() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let sibling = tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg = init.thread_group;
    for _ in 0..128 {
        tasks
            .queue_task_signal(init.task, SIGSTOP, SigInfo::default(), &thread)
            .unwrap();
        let stop = tasks
            .dequeue_deliverable_signal(&init.owner, &thread)
            .unwrap();
        assert_eq!(stop.signo, SIGSTOP);
        let ready = Barrier::new(2);
        std::thread::scope(|s| {
            let sender = s.spawn(|| {
                let sender = domain.register();
                ready.wait();
                let began = Instant::now();
                while !tasks.is_group_stopped(tg) {
                    assert!(began.elapsed() < Duration::from_secs(10), "no stop");
                    std::thread::yield_now();
                }
                tasks
                    .queue_group_signal(tg, SIGCONT, SigInfo::default(), &sender)
                    .unwrap();
            });
            ready.wait();
            assert_eq!(
                tasks.enter_task_group_stop(tg, init.task, SIGSTOP, true, &thread),
                GroupStop::Started
            );
            sender.join().unwrap();
        });
        assert!(!tasks.is_group_stopped(tg));
        assert!(
            !tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP)
        );
    }
}

/// Linux `do_signal_stop`: a thread of a group that is exiting neither starts a
/// stop nor joins one, and the parent is told of none.
#[test]
fn group_exit_cancels_a_stop_dequeued_before_it() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let handler = KernelSigAction {
        handler: 0x4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(init.thread_group, SIGCHLD, Some(handler), &thread)
        .unwrap();
    for stopped_first in [false, true] {
        let child = tasks
            .fork_process(&init.owner, ForkOptions::default(), &thread)
            .unwrap();
        let th = tasks
            .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = child.thread_group;
        tasks
            .queue_group_signal(tg, SIGSTOP, SigInfo::default(), &thread)
            .unwrap();
        let sig = tasks
            .dequeue_deliverable_signal(&child.owner, &thread)
            .unwrap();
        assert_eq!(sig.signo, SIGSTOP);
        if stopped_first {
            assert_eq!(
                tasks.enter_task_group_stop(tg, child.task, SIGSTOP, true, &thread),
                GroupStop::Started
            );
        }
        tasks.initiate_group_exit(tg, 0);
        let (task, joined) = if stopped_first {
            (th.task, "joined")
        } else {
            (child.task, "started")
        };
        assert_eq!(
            tasks.enter_task_group_stop(tg, task, SIGSTOP, true, &thread),
            GroupStop::Cancelled,
            "an exiting group {joined} a stop"
        );
        assert!(
            !tasks
                .pending_signals(&init.owner, &thread)
                .contains(SIGCHLD),
            "a stop of an exiting group was reported"
        );
    }
}

/// Linux `do_signal_stop` checks `group_exec_task` beside `SIGNAL_GROUP_EXIT`:
/// a sibling that dequeued a stop signal before a multi-threaded `execve` claimed
/// the group must not start a stop or queue a synthetic `SIGSTOP` on the exec
/// owner, and normal group stops resume once de-threading completes.
#[test]
fn group_exec_cancels_sibling_stop_and_resumes_stops_after_exec() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let handler = KernelSigAction {
        handler: 0x4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(init.thread_group, SIGCHLD, Some(handler), &thread)
        .unwrap();

    // Part 1: sibling dequeues SIGSTOP before exec claims the group, then calls
    // enter_task_group_stop after begin_group_exec.
    let child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let sibling = tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;

    tasks
        .queue_group_signal(tg, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&sibling.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);

    assert!(tasks.begin_group_exec(tg, child.task));
    assert!(!tasks.begin_group_exec(tg, sibling.task));
    assert_eq!(tasks.group_exec_task(tg), Some(child.task));

    assert_eq!(
        tasks.enter_task_group_stop(tg, sibling.task, SIGSTOP, true, &thread),
        GroupStop::Cancelled,
        "a sibling must not start a stop while execve de-threading is in progress"
    );
    assert!(!tasks.is_group_stopped(tg));
    assert!(
        !tasks
            .pending_signals(&child.owner, &thread)
            .contains(SIGSTOP),
        "a cancelled sibling stop must not queue synthetic SIGSTOP on the exec owner"
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "a cancelled sibling stop must not report CLD_STOPPED to parent"
    );

    // Sibling leaves during de-threading, then exec finishes.
    assert!(!tasks.exit_task(sibling.owner, 0, &thread));
    assert!(tasks.end_group_exec(tg));
    assert_eq!(tasks.group_exec_task(tg), None);

    // After de-threading finishes, normal group stop works again.
    tasks
        .queue_group_signal(tg, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&child.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg, child.task, SIGSTOP, true, &thread),
        GroupStop::Started,
        "group stop must work again after end_group_exec"
    );
    assert!(tasks.is_group_stopped(tg));
    assert!(
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "parent must receive CLD_STOPPED once the post-exec process stops"
    );

    // Drain SIGCHLD on init before Part 2.
    while tasks
        .dequeue_deliverable_signal(&init.owner, &thread)
        .is_some()
    {}

    // Part 2: if a stop already started before begin_group_exec with multiple siblings
    // (remaining = 2), siblings exiting during de-threading must not report CLD_STOPPED,
    // and end_group_exec clamps the remaining count down to 1 so the surviving exec owner
    // completes the stop and reports CLD_STOPPED when it takes its synthetic SIGSTOP.
    let child2 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let sibling2 = tasks
        .clone_thread_with_options(&child2.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let sibling3 = tasks
        .clone_thread_with_options(&child2.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg2 = child2.thread_group;
    tasks
        .queue_group_signal(tg2, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&sibling2.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg2, sibling2.task, SIGSTOP, true, &thread),
        GroupStop::Started
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD)
    );
    assert!(tasks.begin_group_exec(tg2, child2.task));
    assert!(!tasks.exit_task(sibling2.owner, 0, &thread));
    assert!(!tasks.exit_task(sibling3.owner, 0, &thread));
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "sibling exit during execve de-threading must not report CLD_STOPPED"
    );
    assert!(tasks.end_group_exec(tg2));
    let synth = tasks
        .dequeue_deliverable_signal(&child2.owner, &thread)
        .unwrap();
    assert_eq!(synth.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg2, child2.task, SIGSTOP, true, &thread),
        GroupStop::Joined,
        "surviving exec owner joins the clamped stop"
    );
    assert!(
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "parent must receive CLD_STOPPED once the surviving exec owner joins the clamped stop"
    );
}

/// If group exit begins before a remaining stop participant exits via
/// `exit_task_with_status`, unlinking that participant must not complete the
/// stop or report `CLD_STOPPED` to the parent.
#[test]
fn exit_task_does_not_report_stop_after_group_exit_begins() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let handler = KernelSigAction {
        handler: 0x4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(init.thread_group, SIGCHLD, Some(handler), &thread)
        .unwrap();

    let child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let sibling = tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;

    // One thread starts a group stop, leaving 1 participant (`sibling`) outstanding.
    tasks
        .queue_group_signal(tg, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&child.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg, child.task, SIGSTOP, true, &thread),
        GroupStop::Started
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "stop must not report while 1 participant remains"
    );

    // Group exit begins before `sibling` exits and unlinks.
    tasks.initiate_group_exit(tg, 0);
    assert!(!tasks.exit_task(sibling.owner, 0, &thread));

    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "exiting a task must not report CLD_STOPPED once group exit has begun"
    );
    let mut deferred = DeferredList::new();
    let waited = tasks
        .wait_for_child(
            &init.owner,
            -1,
            WNOHANG | WUNTRACED,
            &mut thread,
            &mut deferred,
        )
        .unwrap();
    assert!(
        waited.is_none(),
        "parent must not observe a stopped wait event for an exiting group"
    );
}

/// Only the first stop of a group reports, and only once every thread stopped.
#[test]
fn group_stop_reports_once_when_every_thread_stopped() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let _th = tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;
    let handler = KernelSigAction {
        handler: 0x4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(init.thread_group, SIGCHLD, Some(handler), &thread)
        .unwrap();
    let sigchld = || {
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD)
    };

    tasks
        .queue_group_signal(tg, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&child.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_group_stop(tg, SIGSTOP, true, &thread),
        GroupStop::Started
    );
    assert!(!sigchld(), "reported before the second thread stopped");
    assert_eq!(
        tasks.enter_group_stop(tg, SIGSTOP, true, &thread),
        GroupStop::Joined
    );
    assert!(sigchld());
    while tasks
        .dequeue_deliverable_signal(&init.owner, &thread)
        .is_some()
    {}
    assert_eq!(
        tasks.enter_group_stop(tg, SIGSTOP, true, &thread),
        GroupStop::Joined
    );
    tasks.notify_group_stopped(tg, SIGSTOP, &thread);
    assert!(!sigchld(), "a repeated stop must not report again");

    // A `SIGCONT` between dequeue and stop cancels the stop.
    tasks
        .queue_group_signal(tg, SIGCONT, SigInfo::default(), &thread)
        .unwrap();
    assert!(sigchld(), "the continue is reported");
    tasks
        .queue_group_signal(tg, SIGTSTP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&child.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGTSTP);
    tasks
        .queue_group_signal(tg, SIGCONT, SigInfo::default(), &thread)
        .unwrap();
    assert_eq!(
        tasks.enter_group_stop(tg, SIGTSTP, true, &thread),
        GroupStop::Cancelled
    );
    assert!(!tasks.is_group_stopped(tg));
}

/// Issue #554: when a parent exits and reparents a stopped child whose process
/// group becomes newly orphaned, POSIX / Linux `kill_orphaned_pgrp` delivers
/// `SIGHUP` followed by `SIGCONT` to every member of that group (and leaves
/// non-stopped orphaned groups alone).
#[test]
fn kill_orphaned_pgrp_on_parent_exit() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    // init (sid=1, pgid=1) -> leader (new session sid=2, pgid=2)
    //   -> parent (sid=2, pgid=2) -> child (sid=2, pgid=child.tgid)
    //                             -> running_child (sid=2, pgid=running_child.tgid)
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let leader = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    tasks.set_sid(leader.thread_group).unwrap();

    let parent = tasks
        .fork_process(&leader.owner, ForkOptions::default(), &thread)
        .unwrap();
    let stopped_child = tasks
        .fork_process(&parent.owner, ForkOptions::default(), &thread)
        .unwrap();
    let stopped_pgid = tasks.set_pgid(stopped_child.thread_group, 0).unwrap();

    let running_child = tasks
        .fork_process(&parent.owner, ForkOptions::default(), &thread)
        .unwrap();
    let running_pgid = tasks.set_pgid(running_child.thread_group, 0).unwrap();

    // Neither child pgrp is orphaned while `parent` (in same session, different pgrp) is alive.
    assert!(!tasks.is_orphaned_process_group(stopped_pgid));
    assert!(!tasks.is_orphaned_process_group(running_pgid));

    // Put `stopped_child` into a job-control stop.
    tasks.notify_group_stopped(stopped_child.thread_group, SIGTSTP, &thread);
    assert!(tasks.is_group_stopped(stopped_child.thread_group));

    // Parent exits: both children are reparented to `init` (sid=1 != sid=2), so
    // both pgrps become newly orphaned. Only `stopped_pgid` has a stopped member!
    let res = tasks.exit_task_with_status(parent.owner, ExitStatus::Normal(0), &thread);
    assert!(res.was_last_in_group);
    assert!(res.orphaned_pgrp_signaled);
    assert!(tasks.is_orphaned_process_group(stopped_pgid));
    assert!(tasks.is_orphaned_process_group(running_pgid));

    // `SIGCONT` continued `stopped_child` and `SIGHUP` is queued on it.
    assert!(!tasks.is_group_stopped(stopped_child.thread_group));
    let pending_stopped = tasks.pending_signals(&stopped_child.owner, &thread);
    assert!(
        pending_stopped.contains(SIGHUP),
        "orphaned stopped child must receive SIGHUP"
    );

    // `running_child` had no stopped member in its pgrp -> no SIGHUP!
    let pending_running = tasks.pending_signals(&running_child.owner, &thread);
    assert!(
        !pending_running.contains(SIGHUP),
        "non-stopped orphaned pgrp must not receive SIGHUP"
    );

    tasks.exit_task(stopped_child.owner, 0, &thread);
    tasks.exit_task(running_child.owner, 0, &thread);
    tasks.exit_task(leader.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

/// Issue #554: `set_pgid_with_orphan_check` detects when moving a process out of
/// (or into) a process group newly orphans a group with stopped members and sends
/// `SIGHUP` + `SIGCONT`.
#[test]
fn kill_orphaned_pgrp_on_setpgid() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();

    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let leader = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    tasks.set_sid(leader.thread_group).unwrap();

    // `mid` (sid=leader, pgid=mid) -> `child` (sid=leader, pgid=child).
    // `child`'s pgrp is NOT orphaned because its parent `mid` is in the same session
    // and a different pgrp (`mid` != `child`).
    let mid = tasks
        .fork_process(&leader.owner, ForkOptions::default(), &thread)
        .unwrap();
    tasks.set_pgid(mid.thread_group, 0).unwrap();
    let child = tasks
        .fork_process(&mid.owner, ForkOptions::default(), &thread)
        .unwrap();
    let child_pgid = tasks.set_pgid(child.thread_group, 0).unwrap();

    tasks.notify_group_stopped(child.thread_group, SIGSTOP, &thread);
    assert!(tasks.is_group_stopped(child.thread_group));
    assert!(!tasks.is_orphaned_process_group(child_pgid));

    // Move `mid` INTO `child_pgid`: now `child`'s parent `mid` is in the SAME pgrp,
    // while `mid`'s parent `leader` is in `leader`'s pgrp (same session), so wait —
    // `mid` still has parent `leader` in same session & different pgrp! Instead, test
    // moving `mid` out of `child`'s session? No, `mid` can't change session.
    // To newly orphan `old_pgid` via `setpgid`:
    //   `init` (sid=1) -> `mid` (sid=2, pgid=2) -> `a` (sid=2, pgid=A) -> `b` (sid=2, pgid=A)
    //   `a` has parent `mid` (sid=2, pgid=2 != A), so pgrp A is NOT orphaned.
    //   `b` has parent `a` (sid=2, pgid=A), and `b` is stopped.
    //   When `a` moves to `pgid=2` (`set_pgid_with_orphan_check(a, 2)`):
    //     Now `b` is still in pgrp A, and its parent `a` is in pgid=2 != A -> STILL not orphaned!
    //   Wait: how DOES `setpgid` orphan a pgrp?
    //     `init` (sid=1) -> `leader` (sid=2, pgid=2) -> `a` (sid=2, pgid=A)
    //     AND `b` (sid=2, pgid=A) is a child of `init` (reparented when its parent exited) or
    //     a child of `c` in another session!
    //     While `a` is in pgrp A, `a`'s parent `leader` is in sid=2, pgid=2 != A -> pgrp A is NOT orphaned.
    //     When `a` moves out of pgrp A to pgid=2, only `b` remains in pgrp A, and `b`'s parent is `init` (sid=1 != 2)
    //     -> pgrp A becomes NEWLY ORPHANED!
    let orphan_parent = tasks
        .fork_process(&leader.owner, ForkOptions::default(), &thread)
        .unwrap();
    let b = tasks
        .fork_process(&orphan_parent.owner, ForkOptions::default(), &thread)
        .unwrap();
    tasks.set_pgid(b.thread_group, child_pgid).unwrap();
    // `orphan_parent` exits -> `b` is reparented to `init` (sid=1), while `child` (same pgrp `child_pgid`)
    // still has parent `mid` (sid=2, pgid=mid != child_pgid), so `child_pgid` is NOT orphaned yet!
    let _ = tasks.exit_task_with_status(orphan_parent.owner, ExitStatus::Normal(0), &thread);
    assert!(!tasks.is_orphaned_process_group(child_pgid));
    tasks.notify_group_stopped(b.thread_group, SIGTSTP, &thread);
    assert!(tasks.is_group_stopped(b.thread_group));

    // Now move `child` out of `child_pgid` into `leader.tgid`: `b` is left alone in
    // `child_pgid` with parent `init` (different session) -> `child_pgid` becomes
    // newly orphaned with stopped member `b`!
    let (new_pgid, signaled) = tasks
        .set_pgid_with_orphan_check(child.thread_group, leader.tgid, &thread)
        .unwrap();
    assert_eq!(new_pgid, leader.tgid);
    assert!(signaled);
    assert!(tasks.is_orphaned_process_group(child_pgid));
    assert!(!tasks.is_group_stopped(b.thread_group));
    assert!(tasks.pending_signals(&b.owner, &thread).contains(SIGHUP));

    tasks.exit_task(b.owner, 0, &thread);
    tasks.exit_task(child.owner, 0, &thread);
    tasks.exit_task(mid.owner, 0, &thread);
    tasks.exit_task(leader.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

/// Issue #2467 item 1: stop participation is tracked per task under `tg_signal_lock`
/// and decided atomically at unlink inside `exit_task_with_status`.
#[test]
fn group_stop_exit_participation_decided_at_unlink() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();
    let handler = KernelSigAction {
        handler: 0x4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    tasks
        .sigaction(init.thread_group, SIGCHLD, Some(handler), &thread)
        .unwrap();

    // Case 1: 3-thread group (A, B, C). A unlinks BEFORE B starts a group stop
    // (counting only C, left = 1). Re-entry by B or exit of an unmarked thread D
    // must never decrement `left` or report CLD_STOPPED while C is still running;
    // only C joining reports CLD_STOPPED.
    let thr_a = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let thr_b = tasks
        .clone_thread_with_options(&thr_a.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let thr_c = tasks
        .clone_thread_with_options(&thr_a.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg1 = thr_a.thread_group;

    // A unlinks before the stop starts.
    let res_a = tasks.exit_task_with_status(thr_a.owner, ExitStatus::Normal(0), &thread);
    assert!(!res_a.was_last_in_group);

    // B starts a group stop; only C is marked pending (left = 1).
    tasks
        .queue_group_signal(tg1, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&thr_b.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg1, thr_b.task, SIGSTOP, true, &thread),
        GroupStop::Started
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "parent must not receive CLD_STOPPED while C is still running"
    );
    assert!(wait_status(&tasks, &init, &thr_b, WUNTRACED, &mut thread).is_none());

    // B (already stopped, unmarked) re-entering must NOT decrement `left`.
    assert_eq!(
        tasks.enter_task_group_stop(tg1, thr_b.task, SIGSTOP, false, &thread),
        GroupStop::Joined
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "re-entry by an already-stopped thread must not complete the stop"
    );

    // A newly-cloned (unmarked) thread D joining or exiting must NOT decrement `left`.
    let thr_d = tasks
        .clone_thread_with_options(&thr_c.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    assert_eq!(
        tasks.enter_task_group_stop(tg1, thr_d.task, SIGSTOP, false, &thread),
        GroupStop::Joined
    );
    let res_d = tasks.exit_task_with_status(thr_d.owner, ExitStatus::Normal(0), &thread);
    assert!(!res_d.was_last_in_group);
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "unmarked thread joining or exiting must not report CLD_STOPPED while C runs"
    );
    assert!(wait_status(&tasks, &init, &thr_b, WUNTRACED, &mut thread).is_none());

    // Now C joins the stop -> parent receives CLD_STOPPED.
    let synth_c = tasks
        .dequeue_deliverable_signal(&thr_c.owner, &thread)
        .unwrap();
    assert_eq!(synth_c.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg1, thr_c.task, SIGSTOP, true, &thread),
        GroupStop::Joined
    );
    assert!(
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "parent must receive CLD_STOPPED once C joins"
    );
    assert!(wait_status(&tasks, &init, &thr_b, WUNTRACED, &mut thread).is_some_and(wifstopped));

    // Drain SIGCHLD before Case 2.
    while tasks
        .dequeue_deliverable_signal(&init.owner, &thread)
        .is_some()
    {}

    // Case 2 (positive case): 3-thread group (A2, B2, C2). B2 starts a group stop
    // (marking A2 and C2, left = 2), C2 joins (left = 1), then A2 exits via
    // `exit_task_with_status` -> parent immediately receives CLD_STOPPED at unlink!
    let thr_a2 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let thr_b2 = tasks
        .clone_thread_with_options(&thr_a2.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let thr_c2 = tasks
        .clone_thread_with_options(&thr_a2.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let tg2 = thr_a2.thread_group;

    tasks
        .queue_group_signal(tg2, SIGSTOP, SigInfo::default(), &thread)
        .unwrap();
    let sig = tasks
        .dequeue_deliverable_signal(&thr_b2.owner, &thread)
        .unwrap();
    assert_eq!(sig.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg2, thr_b2.task, SIGSTOP, true, &thread),
        GroupStop::Started
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD)
    );

    // C2 joins (left: 2 -> 1).
    let synth_c2 = tasks
        .dequeue_deliverable_signal(&thr_c2.owner, &thread)
        .unwrap();
    assert_eq!(synth_c2.signo, SIGSTOP);
    assert_eq!(
        tasks.enter_task_group_stop(tg2, thr_c2.task, SIGSTOP, true, &thread),
        GroupStop::Joined
    );
    assert!(
        !tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "parent must not receive CLD_STOPPED while A2 is still unstopped"
    );

    // A2 exits via `exit_task_with_status` (left: 1 -> 0) -> parent immediately notified!
    let res_a2 = tasks.exit_task_with_status(thr_a2.owner, ExitStatus::Normal(0), &thread);
    assert!(!res_a2.was_last_in_group);
    assert!(
        tasks
            .pending_signals(&init.owner, &thread)
            .contains(SIGCHLD),
        "parent must immediately receive CLD_STOPPED when the last unstopped thread unlinks"
    );
    assert!(wait_status(&tasks, &init, &thr_b2, WUNTRACED, &mut thread).is_some_and(wifstopped));
}

/// Issue #2467 item 2: `PTRACE_CONT` and `PTRACE_DETACH` discard stale synthetic
/// sibling `SIGSTOP`s queued at stop start, while preserving any signal explicitly
/// supplied by the tracer (`SIGSTOP`, `SIGTSTP`) as well as real `tgkill(SIGSTOP)`s.
#[test]
fn ptrace_resume_discards_synthetic_sibling_sigstop_and_preserves_tracer_signal() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let tracer = tasks.spawn_init_process(&thread, handles()).unwrap();

    // Subcase 1: PTRACE_CONT(0) and PTRACE_DETACH(0) discard sibling synthetic SIGSTOP.
    for detach in [false, true] {
        let leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let sibling = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.ptrace_traceme(tg).unwrap();
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, leader.task, trap, false, &thread),
            GroupStop::Started
        );
        assert!(
            tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "entering a ptrace stop queues synthetic SIGSTOP on siblings"
        );

        tasks
            .ptrace_cont(tracer.thread_group, tg, 0, detach, &thread)
            .unwrap();
        assert!(!tasks.is_group_stopped(tg));
        assert!(
            !tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "ptrace resume (detach={detach}) must discard stale synthetic sibling SIGSTOP"
        );
        assert!(
            tasks
                .dequeue_deliverable_signal(&sibling.owner, &thread)
                .is_none(),
            "sibling must have no deliverable signal after ptrace resume (detach={detach})"
        );
    }

    // Subcase 2a: PTRACE_CONT(SIGTSTP) discards sibling synthetic SIGSTOP while
    // preserving the tracer's supplied SIGTSTP.
    {
        let leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let sibling = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.ptrace_traceme(tg).unwrap();
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, leader.task, trap, false, &thread),
            GroupStop::Started
        );
        assert!(
            tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP)
        );

        tasks
            .ptrace_cont(tracer.thread_group, tg, SIGTSTP, false, &thread)
            .unwrap();
        assert!(!tasks.is_group_stopped(tg));
        assert!(
            !tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "PTRACE_CONT(SIGTSTP) must discard stale synthetic sibling SIGSTOP"
        );
        let delivered = tasks
            .resolve_ptrace_substitute_signal(&leader.owner, &thread)
            .expect("tracer-supplied SIGTSTP must be delivered directly to trapped leader");
        assert_eq!(delivered.signo, SIGTSTP);
        assert_eq!(tasks.ptrace_resume_sig(&sibling.owner), 0);
    }

    // Subcase 2b: PTRACE_CONT(SIGSTOP) discards sibling synthetic SIGSTOP while
    // preserving the tracer's supplied SIGSTOP on the trapped leader.
    {
        let leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let sibling = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.ptrace_traceme(tg).unwrap();
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, leader.task, trap, false, &thread),
            GroupStop::Started
        );

        tasks
            .ptrace_cont(tracer.thread_group, tg, SIGSTOP, false, &thread)
            .unwrap();
        assert!(!tasks.is_group_stopped(tg));
        let delivered = tasks
            .resolve_ptrace_substitute_signal(&leader.owner, &thread)
            .expect("tracer-supplied SIGSTOP must be delivered directly to trapped leader");
        assert_eq!(delivered.signo, SIGSTOP);
        assert!(!delivered.from_group_queue);
        assert!(
            !tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "after ptrace resume with SIGSTOP, no stale synthetic sibling SIGSTOP may remain"
        );
    }

    // Subcase 3: A real task-directed SIGSTOP (`tgkill`) sent to the sibling during
    // the ptrace stop is promoted and preserved across PTRACE_CONT(0).
    {
        let leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let sibling = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.ptrace_traceme(tg).unwrap();
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, leader.task, trap, false, &thread),
            GroupStop::Started
        );
        // Real task-directed SIGSTOP to sibling while stopped.
        let _ = tasks
            .queue_task_signal(sibling.task, SIGSTOP, SigInfo::default(), &thread)
            .unwrap();

        tasks
            .ptrace_cont(tracer.thread_group, tg, 0, false, &thread)
            .unwrap();
        assert!(
            tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "real task-directed SIGSTOP sent during stop must not be discarded on ptrace resume"
        );
    }

    // Subcase 4: Sibling joins an active ptrace group stop without first dequeuing
    // its synthetic SIGSTOP (possible after #2731 removed the SIGSTOP drain in
    // wait_while_stopped). `group_stop_step` must clear only TASK_STOP_PENDING and
    // preserve TASK_STOP_SYNTH_SIGSTOP so PTRACE_CONT(0) / PTRACE_DETACH(0) still
    // discards the stale synthetic SIGSTOP.
    for detach in [false, true] {
        let leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let sibling = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.ptrace_traceme(tg).unwrap();
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, leader.task, trap, false, &thread),
            GroupStop::Started
        );
        assert!(
            tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "leader starting ptrace stop must queue synthetic SIGSTOP on sibling"
        );
        // Sibling joins the stop directly without dequeuing the synthetic SIGSTOP.
        assert_eq!(
            tasks.enter_task_group_stop(tg, sibling.task, SIGSTOP, false, &thread),
            GroupStop::Joined
        );
        assert!(
            tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "synthetic SIGSTOP remains pending while sibling is stopped"
        );

        tasks
            .ptrace_cont(tracer.thread_group, tg, 0, detach, &thread)
            .unwrap();
        assert!(!tasks.is_group_stopped(tg));
        assert!(
            !tasks
                .pending_signals(&sibling.owner, &thread)
                .contains(SIGSTOP),
            "ptrace resume (detach={detach}) must discard synthetic SIGSTOP even after sibling joined without dequeuing it"
        );
    }
}

#[test]
fn wait_while_stopped_ignores_caught_sigcont_and_sigstop_and_wakes_on_stop_exit_or_sigkill() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let mut thread = domain.register();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();

    // 1. Ptrace-stopped child with two threads: caught, unblocked SIGCONT + SIGSTOP both pending.
    let child = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg = child.thread_group;
    tasks.ptrace_traceme(tg).unwrap();
    let initial_mask = SigSet::of(SIGUSR2);
    let t2 = tasks
        .clone_thread(tg, initial_mask, &thread, handles())
        .unwrap();
    tasks
        .sigaction(
            tg,
            SIGCONT,
            Some(KernelSigAction {
                handler: 0x0040_5000,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }),
            &thread,
        )
        .unwrap();

    // Queue caught, unblocked SIGCONT to t2, then leader enters ptrace stop (which also
    // sets SIGSTOP on sibling t2 via `stop_other_threads_locked` without discarding SIGCONT).
    tasks
        .queue_task_signal(t2.task, SIGCONT, SigInfo::default(), &thread)
        .unwrap();
    assert_eq!(
        tasks.enter_task_group_stop(tg, child.task, SIGTRAP, false, &thread),
        GroupStop::Started
    );
    assert!(tasks.is_group_stopped(tg));
    let pending = tasks.pending_signals(&t2.owner, &thread);
    assert!(pending.contains(SIGCONT));
    assert!(pending.contains(SIGSTOP));

    // Two consecutive fresh tickets MUST block until the deadline (never spin with
    // `InterruptedBySignal`), leave `SIGCONT` pending, and keep `blocked_mask` untouched.
    for _ in 0..2 {
        let ticket = tasks.prepare_wait(t2.task);
        let dl = Deadline::new(
            ClockId::Monotonic,
            ClockId::Monotonic.now_nanos().saturating_add(15_000_000),
        );
        let res = tasks.wait_while_stopped_with_ticket(&t2.owner, &mut thread, ticket, Some(dl));
        assert_eq!(
            res,
            WaitResult::TimedOut,
            "wait_while_stopped_with_ticket must block instead of spinning on caught SIGCONT/SIGSTOP"
        );
    }
    assert_eq!(tasks.blocked_mask(&t2.owner), initial_mask);
    assert!(tasks.pending_signals(&t2.owner, &thread).contains(SIGCONT));

    // STW park request wakes `wait_while_stopped_with_ticket` with `InterruptedByStop`.
    tasks.request_stop_all();
    let ticket = tasks.prepare_wait(t2.task);
    assert_eq!(
        tasks.wait_while_stopped_with_ticket(&t2.owner, &mut thread, ticket, None),
        WaitResult::InterruptedByStop
    );
    tasks.unpark_all();

    // `PTRACE_CONT` wakes `wait_while_stopped_with_ticket` with `Woken`.
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let init_tg = init.thread_group;
    let t2_handle = t2.task;
    let wake_res = std::thread::scope(|s| {
        let h = s.spawn(move || {
            let bg_thread = domain_bg.register();
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(t2_handle) {
                assert!(Instant::now() < dl);
                std::thread::yield_now();
            }
            tasks_bg
                .ptrace_cont(init_tg, tg, 0, false, &bg_thread)
                .unwrap();
        });
        let ticket = tasks.prepare_wait(t2.task);
        let r = tasks.wait_while_stopped_with_ticket(&t2.owner, &mut thread, ticket, None);
        h.join().unwrap();
        r
    });
    assert_eq!(wake_res, WaitResult::Woken);
    assert!(!tasks.is_group_stopped(tg));
    assert!(tasks.pending_signals(&t2.owner, &thread).contains(SIGCONT));

    // 2. Job-control stop wakes immediately on `SIGCONT` (`Woken`) and on `SIGKILL` (`InterruptedBySignal`).
    let child2 = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let tg2 = child2.thread_group;
    assert_eq!(
        tasks.enter_task_group_stop(tg2, child2.task, SIGSTOP, false, &thread),
        GroupStop::Started
    );
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let c2_handle = child2.task;
    let sigcont_res = std::thread::scope(|s| {
        let h = s.spawn(move || {
            let bg_thread = domain_bg.register();
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(c2_handle) {
                assert!(Instant::now() < dl);
                std::thread::yield_now();
            }
            tasks_bg
                .queue_group_signal(tg2, SIGCONT, SigInfo::default(), &bg_thread)
                .unwrap();
        });
        let ticket = tasks.prepare_wait(child2.task);
        let r = tasks.wait_while_stopped_with_ticket(&child2.owner, &mut thread, ticket, None);
        h.join().unwrap();
        r
    });
    assert_eq!(sigcont_res, WaitResult::Woken);

    // Re-stop `child2` and wake with `SIGKILL`.
    assert_eq!(
        tasks.enter_task_group_stop(tg2, child2.task, SIGSTOP, false, &thread),
        GroupStop::Started
    );
    let tasks_bg = Arc::clone(&tasks);
    let domain_bg = Arc::clone(&domain);
    let sigkill_res = std::thread::scope(|s| {
        let h = s.spawn(move || {
            let bg_thread = domain_bg.register();
            let dl = Instant::now() + Duration::from_secs(5);
            while !tasks_bg.waiters().is_in_interruptible_wait(c2_handle) {
                assert!(Instant::now() < dl);
                std::thread::yield_now();
            }
            tasks_bg
                .queue_group_signal(tg2, SIGKILL, SigInfo::default(), &bg_thread)
                .unwrap();
        });
        let ticket = tasks.prepare_wait(child2.task);
        let r = tasks.wait_while_stopped_with_ticket(&child2.owner, &mut thread, ticket, None);
        h.join().unwrap();
        r
    });
    assert_eq!(sigkill_res, WaitResult::InterruptedBySignal);
    assert!(
        tasks
            .pending_signals(&child2.owner, &thread)
            .contains(SIGKILL)
    );

    tasks.exit_task(child2.owner, 0, &thread);
    tasks.exit_task(t2.owner, 0, &thread);
    tasks.exit_task(child.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

/// Issue #2544: in a multi-threaded group with mixed masks, ptrace substitution
/// uses the trapped thread's mask (not a sibling's), requeues blocked
/// replacements onto the trapped thread's private queue (`PIDTYPE_PID`), and
/// `execve_reset_signal_handlers` clears any stale `ptrace_resume_sig`.
#[test]
fn ptrace_substitute_signal_mixed_masks_and_exec_cleanup() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let tracer = tasks.spawn_init_process(&thread, handles()).unwrap();
    let ignore = KernelSigAction {
        handler: SIG_IGN,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };

    // Case 1: Trapped thread (sibling t2) blocks SIGTSTP, leader does not.
    // Substitute SIGTSTP must be requeued privately onto t2 and discard pending SIGCONT.
    {
        let mut leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let mut t2 = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.sigaction(tg, SIGTSTP, Some(ignore), &thread).unwrap();
        tasks.set_blocked_mask(&mut leader.owner, SigSet::of(SIGCONT));
        tasks.set_blocked_mask(
            &mut t2.owner,
            SigSet::of(SIGCONT).union(SigSet::of(SIGTSTP)),
        );
        tasks
            .queue_group_signal(tg, SIGCONT, SigInfo::default(), &thread)
            .unwrap();
        assert!(tasks.pending_signals(&t2.owner, &thread).contains(SIGCONT));

        tasks.ptrace_traceme(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, t2.task, SIGSTOP, false, &thread),
            GroupStop::Started
        );
        tasks
            .ptrace_cont(tracer.thread_group, tg, SIGTSTP, false, &thread)
            .unwrap();
        assert_eq!(tasks.ptrace_resume_sig(&leader.owner), 0);
        assert_eq!(tasks.ptrace_resume_sig(&t2.owner), SIGTSTP);

        assert!(
            tasks
                .resolve_ptrace_substitute_signal(&t2.owner, &thread)
                .is_none()
        );
        // SIGTSTP is private to t2, NOT visible on leader; SIGCONT was discarded.
        let t2_pend = tasks.pending_signals(&t2.owner, &thread);
        let leader_pend = tasks.pending_signals(&leader.owner, &thread);
        assert!(t2_pend.contains(SIGTSTP));
        assert!(!t2_pend.contains(SIGCONT));
        assert!(!leader_pend.contains(SIGTSTP));
        assert!(!leader_pend.contains(SIGCONT));

        tasks.exit_task(t2.owner, 0, &thread);
        tasks.exit_task(leader.owner, 0, &thread);
    }

    // Case 2: Trapped thread (t2) does NOT block ignored SIGTSTP, while leader DOES block it.
    // Substitute SIGTSTP must be ignored directly on t2, keeping pending SIGCONT intact.
    {
        let mut leader = tasks
            .fork_process(&tracer.owner, ForkOptions::default(), &thread)
            .unwrap();
        let mut t2 = tasks
            .clone_thread_with_options(&leader.owner, ThreadCloneOptions::default(), &thread)
            .unwrap();
        let tg = leader.thread_group;
        tasks.sigaction(tg, SIGTSTP, Some(ignore), &thread).unwrap();
        tasks.set_blocked_mask(
            &mut leader.owner,
            SigSet::of(SIGCONT).union(SigSet::of(SIGTSTP)),
        );
        tasks.set_blocked_mask(&mut t2.owner, SigSet::of(SIGCONT));
        tasks
            .queue_group_signal(tg, SIGCONT, SigInfo::default(), &thread)
            .unwrap();

        tasks.ptrace_traceme(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, t2.task, SIGSTOP, false, &thread),
            GroupStop::Started
        );
        tasks
            .ptrace_cont(tracer.thread_group, tg, SIGTSTP, false, &thread)
            .unwrap();
        assert!(
            tasks
                .resolve_ptrace_substitute_signal(&t2.owner, &thread)
                .is_none()
        );
        let t2_pend = tasks.pending_signals(&t2.owner, &thread);
        let leader_pend = tasks.pending_signals(&leader.owner, &thread);
        assert!(t2_pend.contains(SIGCONT));
        assert!(!t2_pend.contains(SIGTSTP));
        assert!(leader_pend.contains(SIGCONT));
        assert!(!leader_pend.contains(SIGTSTP));

        // Exec reset clears any stale ptrace_resume_sig.
        let trap = tasks.ptrace_prepare_exec_stop(tg).unwrap();
        assert_eq!(
            tasks.enter_task_group_stop(tg, leader.task, trap, false, &thread),
            GroupStop::Started
        );
        tasks
            .ptrace_cont(tracer.thread_group, tg, SIGUSR1, false, &thread)
            .unwrap();
        assert_eq!(tasks.ptrace_resume_sig(&leader.owner), SIGUSR1);
        let mut def = rvisor_kernel_table::DeferredList::new();
        tasks
            .execve_reset_signal_handlers(tg, &thread, &mut def)
            .unwrap();
        assert_eq!(tasks.ptrace_resume_sig(&leader.owner), 0);
        tasks.drain_deferred_list(&mut def, &thread, |_| {});

        tasks.exit_task(t2.owner, 0, &thread);
        tasks.exit_task(leader.owner, 0, &thread);
    }

    tasks.exit_task(tracer.owner, 0, &thread);
}

#[test]
fn pdeathsig_delivers_on_parent_exit_and_non_last_parent_thread_exit() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();

    // 1. Single-threaded parent exits: child with pdeathsig receives it with SI_KERNEL;
    //    child whose pdeathsig was cleared to 0 does not; grandchild (not inherited) does not.
    let parent = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let child_sig = tasks
        .fork_process(&parent.owner, ForkOptions::default(), &thread)
        .unwrap();
    let child_cleared = tasks
        .fork_process(&parent.owner, ForkOptions::default(), &thread)
        .unwrap();
    tasks.set_pdeathsig(child_sig.task, SIGUSR1).unwrap();
    tasks.set_pdeathsig(child_cleared.task, SIGUSR2).unwrap();
    tasks.set_pdeathsig(child_cleared.task, 0).unwrap();
    let grandchild = tasks
        .fork_process(&child_sig.owner, ForkOptions::default(), &thread)
        .unwrap();
    assert_eq!(
        tasks.pdeathsig(grandchild.task),
        0,
        "pdeathsig must be cleared in child on fork"
    );

    let exit_res = tasks.exit_task_with_status(parent.owner, ExitStatus::Normal(0), &thread);
    assert_eq!(exit_res.pdeathsig_signaled, vec![child_sig.thread_group]);
    let delivered = tasks
        .dequeue_deliverable_signal(&child_sig.owner, &thread)
        .expect("child with pdeathsig must receive SIGUSR1 when parent exits");
    assert_eq!(delivered.signo, SIGUSR1);
    assert_eq!(delivered.info.code, SI_KERNEL);
    assert!(
        tasks
            .dequeue_deliverable_signal(&child_cleared.owner, &thread)
            .is_none(),
        "child with cleared pdeathsig must not be signaled"
    );
    assert!(
        tasks
            .dequeue_deliverable_signal(&grandchild.owner, &thread)
            .is_none(),
        "grandchild must not inherit parent's pdeathsig"
    );

    // 2. Multi-threaded parent: non-last parent thread exits -> its child gets pdeathsig
    //    immediately even though the parent thread group is still alive!
    let mt_parent = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    let mt_worker = tasks
        .clone_thread_with_options(&mt_parent.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    let mt_child = tasks
        .fork_process(&mt_worker.owner, ForkOptions::default(), &thread)
        .unwrap();
    tasks.set_pdeathsig(mt_child.task, SIGTERM).unwrap();

    let worker_exit = tasks.exit_task_with_status(mt_worker.owner, ExitStatus::Normal(0), &thread);
    assert!(!worker_exit.was_last_in_group);
    assert_eq!(worker_exit.pdeathsig_signaled, vec![mt_child.thread_group]);
    let delivered2 = tasks
        .dequeue_deliverable_signal(&mt_child.owner, &thread)
        .expect("child must receive pdeathsig when its creating parent thread exits");
    assert_eq!(delivered2.signo, SIGTERM);
    assert_eq!(delivered2.info.code, SI_KERNEL);

    tasks.exit_task(mt_child.owner, 0, &thread);
    tasks.exit_task(mt_parent.owner, 0, &thread);
    tasks.exit_task(grandchild.owner, 0, &thread);
    tasks.exit_task(child_cleared.owner, 0, &thread);
    tasks.exit_task(child_sig.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}

#[test]
fn cpu_affinity_set_get_and_fork_clone_inheritance() {
    let _host = common::test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let tasks = TaskTables::new(Arc::clone(&domain)).unwrap();
    let init = tasks.spawn_init_process(&thread, handles()).unwrap();

    assert_eq!(tasks.cpu_affinity(init.task), 0);
    tasks.set_cpu_affinity(init.task, 0b101).unwrap();
    assert_eq!(tasks.cpu_affinity(init.task), 0b101);

    let forked = tasks
        .fork_process(&init.owner, ForkOptions::default(), &thread)
        .unwrap();
    assert_eq!(tasks.cpu_affinity(forked.task), 0b101);

    let cloned = tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &thread)
        .unwrap();
    assert_eq!(tasks.cpu_affinity(cloned.task), 0b101);

    tasks.set_cpu_affinity(forked.task, 0b001).unwrap();
    assert_eq!(tasks.cpu_affinity(forked.task), 0b001);
    assert_eq!(tasks.cpu_affinity(init.task), 0b101);

    assert_eq!(
        tasks.set_cpu_affinity(Handle::INVALID, 1),
        Err(Errno::ESRCH)
    );

    tasks.exit_task(cloned.owner, 0, &thread);
    tasks.exit_task(forked.owner, 0, &thread);
    tasks.exit_task(init.owner, 0, &thread);
}
