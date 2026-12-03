#[path = "../common/mod.rs"]
mod common;

use std::cell::Cell;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_table::{OwnershipState, QuiescenceDomain};

use crate::{StopTheWorldCoordinator, TaskHandleSet, TaskTables};

thread_local! {
    static AFTER_SAMPLE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    static AFTER_RECHECK_SAMPLE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

pub(super) fn after_sample() {
    if let Some(f) = AFTER_SAMPLE.take() {
        f();
    }
}

pub(super) fn after_recheck_sample() {
    if let Some(f) = AFTER_RECHECK_SAMPLE.take() {
        f();
    }
}

#[test]
fn stw_membership_fork_after_sample() {
    fork_after_sample(false);
}

/// The same with a caller: the child runs unsampled when the service threads are asked
/// to park, and only another pass over the tasks kicks it.
#[test]
fn stw_membership_fork_after_sample_with_caller() {
    fork_after_sample(true);
}

fn fork_after_sample(with_caller: bool) {
    common::test_host();
    let domain = QuiescenceDomain::new();
    let coord = domain.register();
    let tasks = Arc::new(TaskTables::new(domain.clone()).unwrap());
    let parent = tasks
        .spawn_init_process(&coord, TaskHandleSet::default())
        .unwrap();
    let parent_task = parent.task;
    let stw = StopTheWorldCoordinator::new();
    let timeout = Duration::from_secs(3);
    let (fork, start_fork) = mpsc::channel();
    let (kick, child_kicked) = mpsc::channel();
    let (registered, child_registered) = mpsc::channel();

    thread::scope(|s| {
        let tasks = &tasks;
        let domain = &domain;
        let parent_worker = s.spawn(move || {
            let mut reg = domain.register();
            start_fork.recv_timeout(timeout).unwrap();
            let child = tasks
                .clone_process(
                    parent.thread_group,
                    false,
                    SigSet::EMPTY,
                    &reg,
                    TaskHandleSet::default(),
                )
                .unwrap();
            s.spawn(move || {
                let mut reg = domain.register();
                registered.send(()).unwrap();
                if child_kicked.recv().is_ok() {
                    assert!(tasks.park_if_stop_requested(child.owner, &mut reg).1);
                }
            });
            child_registered.recv_timeout(timeout).unwrap();
            assert!(tasks.park_if_stop_requested(parent.owner, &mut reg).1);
        });
        let observed = Arc::clone(tasks);
        AFTER_SAMPLE.set(Some(Box::new(move || {
            fork.send(()).unwrap();
            let deadline = Instant::now() + timeout;
            while !observed.waiters().is_parked_for_stop(parent_task) {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
        })));
        let kick_child = move |task| {
            if task != parent_task {
                let _ = kick.send(());
            }
        };
        let guard = if with_caller {
            stw.stop_the_world_with_caller(tasks, domain, Some(&coord), timeout, kick_child)
        } else {
            stw.stop_the_world(tasks, domain, timeout, kick_child)
        }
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
        guard.resume();
    });
    for task in tasks.alive_tasks() {
        assert!(!tasks.is_task_stop_requested(task));
        assert!(!tasks.waiters().is_parked_for_stop(task));
    }
}

/// A thread that registers after the service threads were found parked publishes a task
/// while the stop checks its second sample. The stop goes round again and returns it.
#[test]
fn stw_membership_spawn_after_recheck_sample() {
    common::test_host();
    let domain = QuiescenceDomain::new();
    let coord = domain.register();
    let tasks = Arc::new(TaskTables::new(domain.clone()).unwrap());
    let parent = tasks
        .spawn_init_process(&coord, TaskHandleSet::default())
        .unwrap();
    let parent_task = parent.task;
    let stw = StopTheWorldCoordinator::new();
    let timeout = Duration::from_secs(3);
    let (start, started) = mpsc::channel();
    let (created, was_created) = mpsc::channel();
    let (kick_parent, parent_kicked) = mpsc::channel();
    let (kick_late, late_kicked) = mpsc::channel();

    thread::scope(|s| {
        let tasks = &tasks;
        let domain = &domain;
        s.spawn(move || {
            let mut reg = domain.register();
            parent_kicked.recv_timeout(timeout).unwrap();
            assert!(tasks.park_if_stop_requested(parent.owner, &mut reg).1);
        });
        s.spawn(move || {
            started.recv_timeout(timeout).unwrap();
            let mut reg = domain.register();
            let child = tasks
                .spawn_exec_process(&reg, TaskHandleSet::default())
                .unwrap();
            created.send(()).unwrap();
            late_kicked.recv_timeout(timeout).unwrap();
            assert!(tasks.park_if_stop_requested(child.owner, &mut reg).1);
        });
        AFTER_RECHECK_SAMPLE.set(Some(Box::new(move || {
            start.send(()).unwrap();
            was_created.recv_timeout(timeout).unwrap();
        })));
        let guard = stw
            .stop_the_world_with_caller(tasks, domain, Some(&coord), timeout, move |task| {
                let _ = if task == parent_task {
                    kick_parent.send(())
                } else {
                    kick_late.send(())
                };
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
        guard.resume();
    });
}
