#[path = "../common/mod.rs"]
mod common;

use std::cell::Cell;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_table::{OwnershipState, QuiescenceDomain};

use crate::{StopTheWorldCoordinator, StopWorldError, TaskHandleSet, TaskTables};

thread_local! {
    static AFTER_SAMPLE: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    static BEFORE_FINAL_COUNT: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    static BEFORE_FINAL_DOMAIN_CHECK: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    static AFTER_SERVICES_PARKED: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

pub(super) fn after_sample() {
    if let Some(f) = AFTER_SAMPLE.take() {
        f();
    }
}

pub(super) fn before_final_count() {
    if let Some(f) = BEFORE_FINAL_COUNT.take() {
        f();
    }
}

pub(super) fn before_final_domain_check() {
    if let Some(f) = BEFORE_FINAL_DOMAIN_CHECK.take() {
        f();
    }
}

pub(super) fn after_services_parked() {
    if let Some(f) = AFTER_SERVICES_PARKED.take() {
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

/// A thread that registers after the last look at the domain publishes a task and is gone
/// again before the stop reads the creation count, which it reads last. The stop goes
/// round again and returns the task. With the count read before the domain is asked, a
/// thread already registered could do the same in between and the task would be missed.
#[test]
fn stw_membership_spawn_before_final_count() {
    late_spawn(false);
}

/// The thread already registered: it registers once the service threads were found
/// parked, and publishes its task and leaves as the stop turns to the domain for the
/// last time. Only a count read after that look sees the task.
#[test]
fn stw_membership_registered_thread_spawns_before_final_domain_check() {
    late_spawn(true);
}

fn late_spawn(registered_before: bool) {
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
    let (register, registering) = mpsc::channel();
    let (registered, was_registered) = mpsc::channel();

    thread::scope(|s| {
        let tasks = &tasks;
        let domain = &domain;
        s.spawn(move || {
            let mut reg = domain.register();
            parent_kicked.recv_timeout(timeout).unwrap();
            assert!(tasks.park_if_stop_requested(parent.owner, &mut reg).1);
        });
        s.spawn(move || {
            let reg = if registered_before {
                registering.recv_timeout(timeout).unwrap();
                let reg = domain.register();
                registered.send(()).unwrap();
                started.recv_timeout(timeout).unwrap();
                reg
            } else {
                started.recv_timeout(timeout).unwrap();
                domain.register()
            };
            let child = tasks
                .spawn_exec_process(&reg, TaskHandleSet::default())
                .unwrap();
            drop(reg);
            created.send(()).unwrap();
            late_kicked.recv_timeout(timeout).unwrap();
            let mut reg = domain.register();
            assert!(tasks.park_if_stop_requested(child.owner, &mut reg).1);
        });
        let publish = Box::new(move || {
            start.send(()).unwrap();
            was_created.recv_timeout(timeout).unwrap();
        });
        if registered_before {
            AFTER_SERVICES_PARKED.set(Some(Box::new(move || {
                register.send(()).unwrap();
                was_registered.recv_timeout(timeout).unwrap();
            })));
            BEFORE_FINAL_DOMAIN_CHECK.set(Some(publish));
        } else {
            BEFORE_FINAL_COUNT.set(Some(publish));
        }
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

/// A thread that registers after the service threads were found parked creates a task
/// that exits before the second sample, and stays online: it can create another, so the
/// stop does not return a guard. From the kernel lead's reviewer.
#[test]
fn stw_membership_late_service_outlives_its_task() {
    common::test_host();
    let domain = QuiescenceDomain::new();
    let coord = domain.register();
    let tasks = Arc::new(TaskTables::new(domain.clone()).unwrap());
    let parent = tasks
        .spawn_init_process(&coord, TaskHandleSet::default())
        .unwrap();
    let tg = parent.thread_group;
    let stw = StopTheWorldCoordinator::new();
    let timeout = Duration::from_secs(3);
    let (start, started) = mpsc::channel();
    let (exited, has_exited) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (kick, kicked) = mpsc::channel();

    thread::scope(|s| {
        let tasks = &tasks;
        let domain = &domain;
        s.spawn(move || {
            let mut reg = domain.register();
            kicked.recv_timeout(timeout).unwrap();
            assert!(tasks.park_if_stop_requested(parent.owner, &mut reg).1);
        });
        s.spawn(move || {
            started.recv_timeout(timeout).unwrap();
            let reg = domain.register();
            let child = tasks
                .clone_thread(tg, SigSet::EMPTY, &reg, TaskHandleSet::default())
                .unwrap();
            let _ = tasks.exit_task(child.owner, 0, &reg);
            exited.send(()).unwrap();
            released.recv_timeout(timeout).unwrap();
        });
        AFTER_SERVICES_PARKED.set(Some(Box::new(move || {
            start.send(()).unwrap();
            has_exited.recv_timeout(timeout).unwrap();
        })));
        let stopped = stw.stop_the_world_with_caller(
            tasks,
            domain,
            Some(&coord),
            Duration::from_millis(500),
            move |_| {
                let _ = kick.send(());
            },
        );
        assert!(matches!(stopped, Err(StopWorldError::TimedOut)));
        release.send(()).unwrap();
    });
}
