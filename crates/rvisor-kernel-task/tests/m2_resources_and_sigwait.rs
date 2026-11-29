#![forbid(unsafe_code)]

//! Resource limits, task identity, `dequeue_signal_in_set` and the futex
//! `still_current` revalidation hook.

mod common;

use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SIGUSR1, SIGUSR2, SigInfo, SigSet};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_table::{Handle, QuiescenceDomain};
use rvisor_kernel_task::{
    FUTEX_BITSET_MATCH_ANY, ForkOptions, FutexError, FutexKey, FutexMemError, GroupResources,
    GuestFutexMemory, RLIM_INFINITY, RLIMIT_NOFILE, RLIMIT_STACK, RLimit, TaskHandleSet,
    TaskTables, ThreadCloneOptions,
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
