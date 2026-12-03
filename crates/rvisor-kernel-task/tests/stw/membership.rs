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
}

pub(super) fn after_sample() {
    if let Some(f) = AFTER_SAMPLE.take() {
        f();
    }
}

#[test]
fn stw_membership_fork_after_sample() {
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
                if child_kicked.recv().is_ok() {
                    assert!(tasks.park_if_stop_requested(child.owner, &mut reg).1);
                }
            });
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
        let guard = stw
            .stop_the_world(tasks, domain, timeout, move |task| {
                if task != parent_task {
                    let _ = kick.send(());
                }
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
        guard.resume();
    });
    for task in tasks.alive_tasks() {
        assert!(!tasks.is_task_stop_requested(task));
        assert!(!tasks.waiters().is_parked_for_stop(task));
    }
}
