#![forbid(unsafe_code)]

//! Package F8 `epoll` integration tests (LT/ET/`EPOLLONESHOT`/`EPOLLHUP`/`EPOLLERR`,
//! nested epoll + `-ELOOP`, `sandbox_epoch` clone rescan, closed-FD cleanup, small output buffer).

mod ipc_devfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo};
use rvisor_kernel_fs::{
    AttrTree, EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLERR, EPOLLET,
    EPOLLHUP, EPOLLIN, EPOLLONESHOT, EpollEvent, EpollWaitOutcome, EventCounterAttr, FD_CLOEXEC,
    MountFlags, O_NONBLOCK, OpenFlags,
};
use rvisor_kernel_task::{ClockId, ClockRebase};
use std::sync::Arc;
use std::thread;

use ipc_devfs_common::{TestEnv, wait_until_blocked};

#[test]
fn epoll_lt_et_oneshot_hup_err_and_ctl_validation() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    assert_eq!(
        env.vfs.epoll_create1(&env.thread, &env.fds, 0x1234),
        Err(Errno::EINVAL)
    );
    let ep = env
        .vfs
        .epoll_create1(&env.thread, &env.fds, EPOLL_CLOEXEC)
        .unwrap();
    assert_eq!(env.fds.get_fd_flags(ep).unwrap(), FD_CLOEXEC);

    // Regular file rejected with EPERM; self-add rejected with EINVAL.
    let reg_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/regular.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            reg_fd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1
            }),
        ),
        Err(Errno::EPERM)
    );
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            ep,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1
            }),
        ),
        Err(Errno::EINVAL)
    );

    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    // Level-triggered ADD + duplicate EEXIST.
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 101,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 101,
            }),
        ),
        Err(Errno::EEXIST)
    );

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut out = [EpollEvent::default(); 4];
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Write 8 bytes -> LT fires repeatedly until drained!
    env.vfs
        .write(&env.thread, &env.fds, wfd, b"12345678")
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLIN,
            data: 101
        }
    );

    // Read only 4 bytes -> LT STILL fires!
    let mut buf4 = [0u8; 4];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut buf4).unwrap(),
        4
    );
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );

    // Switch to Edge-Triggered (EPOLLET) while 4 bytes remain -> fires ONCE on MOD, then NOT again!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 202,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLIN,
            data: 202
        }
    );
    // Second wait with unread bytes still in pipe -> TimedOut!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    // New write creates a new edge -> fires once!
    env.vfs.write(&env.thread, &env.fds, wfd, b"9").unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // EPOLLONESHOT: fires once, stays disabled even after new writes until MOD re-arms!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLONESHOT,
                data: 303,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 303);
    // Even writing more data must NOT re-trigger disabled ONESHOT item!
    env.vfs.write(&env.thread, &env.fds, wfd, b"more").unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    // Re-arm via MOD -> fires immediately!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLONESHOT,
                data: 304,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 304);

    // Unconditional EPOLLHUP even when events mask is 0!
    let mut drain = [0u8; 64];
    let _ = env.vfs.read(&env.thread, &env.fds, rfd, &mut drain);
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_MOD,
            rfd,
            Some(EpollEvent {
                events: 0,
                data: 404,
            }),
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLHUP,
            data: 404
        }
    );

    // Unconditional EPOLLERR on write end when reader closes.
    let (r2, w2) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(&env.thread, &env.fds, ep, EPOLL_CTL_DEL, rfd, None)
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_ctl(&env.thread, &env.fds, ep, EPOLL_CTL_DEL, rfd, None),
        Err(Errno::ENOENT)
    );
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            w2,
            Some(EpollEvent {
                events: 0,
                data: 505,
            }),
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLERR,
            data: 505
        }
    );

    env.vfs.close(&env.thread, &env.fds, reg_fd).unwrap();
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}
#[test]
fn epoll_nested_depth_5_eloop_cycle_detection_and_propagation() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    // Create ep0 -> ep1 -> ep2 -> ep3 -> ep4 -> ep5 (depth 5, legal!).
    let mut eps = Vec::new();
    for _ in 0..7 {
        eps.push(env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap());
    }
    for i in 0..5 {
        env.vfs
            .epoll_ctl(
                &env.thread,
                &env.fds,
                eps[i],
                EPOLL_CTL_ADD,
                eps[i + 1],
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: (i + 1) as u64,
                }),
            )
            .unwrap();
    }

    // Adding ep6 under ep5 (depth 6 > 5) -> ELOOP!
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            eps[5],
            EPOLL_CTL_ADD,
            eps[6],
            Some(EpollEvent {
                events: EPOLLIN,
                data: 6
            }),
        ),
        Err(Errno::ELOOP)
    );
    // Adding ep6 ABOVE ep0 (also depth 6 > 5) -> ELOOP!
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            eps[6],
            EPOLL_CTL_ADD,
            eps[0],
            Some(EpollEvent {
                events: EPOLLIN,
                data: 99
            }),
        ),
        Err(Errno::ELOOP)
    );
    // Cycle: ep5 -> ep0 -> ELOOP!
    assert_eq!(
        env.vfs.epoll_ctl(
            &env.thread,
            &env.fds,
            eps[5],
            EPOLL_CTL_ADD,
            eps[0],
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0
            }),
        ),
        Err(Errno::ELOOP)
    );

    // Attach pipe to deepest ep5 and block a worker on ep0 -> writing pipe wakes ep0!
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            eps[5],
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 777,
            }),
        )
        .unwrap();

    let (wtask, wowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let ep0 = eps[0];
    let waiter = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        let res = vfs
            .epoll_wait(&fds, ep0, &mut ev, None, &wowner, &mut reg)
            .unwrap();
        (res, ev[0])
    });
    wait_until_blocked(&env.tasks, wtask);

    env.vfs.write(&env.thread, &env.fds, wfd, b"Z").unwrap();
    let (res, ev0) = waiter.join().unwrap();
    assert_eq!(res, EpollWaitOutcome::Ready(1));
    assert_eq!(
        ev0,
        EpollEvent {
            events: EPOLLIN,
            data: 1
        }
    );

    // Drain pipe -> nested ep0 immediately reports TimedOut (no stale false-positive)!
    let mut b1 = [0u8; 1];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut b1).unwrap(),
        1
    );
    let mut ev = [EpollEvent::default(); 2];
    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep0, &mut ev, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    for e in eps {
        env.vfs.close(&env.thread, &env.fds, e).unwrap();
    }
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}

#[test]
fn epoll_sandbox_epoch_clone_rescan_hazard_a_f9_3() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 9001,
            }),
        )
        .unwrap();

    env.vfs
        .write(&env.thread, &env.fds, wfd, b"abcdefgh")
        .unwrap();

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut out = [EpollEvent::default(); 2];
    // Consume the initial EPOLLET edge while leaving 4 bytes unread in the pipe.
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let mut partial = [0u8; 4];
    assert_eq!(
        env.vfs
            .read(&env.thread, &env.fds, rfd, &mut partial)
            .unwrap(),
        4
    );
    // Without clone bump, EPOLLET does NOT re-fire.
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Simulate M3 sandbox clone: advance WaitTable's sandbox_epoch!
    let new_epoch = env.vfs.wait_table().bump_sandbox_epoch();
    assert!(new_epoch >= 2);

    // Next epoll_wait MUST rescan all interests and immediately observe the ready pipe!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        out[0],
        EpollEvent {
            events: EPOLLIN,
            data: 9001
        }
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}

#[test]
fn epoll_closed_fd_auto_cleanup_and_attr_notifier_integration() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), ep)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        id
    };

    // 1. Auto-cleanup only when the LAST FD to a monitored FileDescription closes (dup stays alive).
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let rfd_dup = env.vfs.dup(&env.thread, &env.fds, rfd).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            rfd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 42,
            }),
        )
        .unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 1);

    // Close original rfd while rfd_dup keeps FileDescription alive -> epoll still watches it!
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 1);
    env.vfs.write(&env.thread, &env.fds, wfd, b"!").unwrap();
    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut out = [EpollEvent::default(); 2];
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 42);

    // Now close rfd_dup (final ref drops) -> auto-removed cleanly!
    env.vfs.close(&env.thread, &env.fds, rfd_dup).unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 0);
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();

    // 2. AttrNotifier-backed EventCounterAttr integrated with epoll!
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/run", 0o755)
        .unwrap();
    let attr_tree = AttrTree::new(
        Arc::clone(&env.domain),
        &env.thread,
        "rvisorfs",
        Arc::clone(env.vfs.attr_store()),
    )
    .unwrap();
    let counter = EventCounterAttr::new("cloned");
    attr_tree
        .add_file(&env.thread, b"events", Arc::clone(&counter) as _)
        .unwrap();
    env.vfs
        .mount_at(
            &env.thread,
            env.fs_ctx,
            b"/run",
            attr_tree.filesystem(),
            MountFlags::EMPTY,
        )
        .unwrap();

    let ev_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/run/events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            ev_fd,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 88,
            }),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    counter.bump();
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut out, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(out[0].data, 88);

    env.vfs.close(&env.thread, &env.fds, ev_fd).unwrap();
    assert_eq!(env.vfs.epoll_registry().interest_count(ep_id), 0);
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}
#[test]
fn epoll_small_output_buffer_round_robin_and_interruptible_wait() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();

    let (r1, w1) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let (r2, w2) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            r1,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 11,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            r2,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 22,
            }),
        )
        .unwrap();

    // Make BOTH pipes ready, then harvest with out.len() == 1 -> neither event is lost!
    env.vfs.write(&env.thread, &env.fds, w1, b"a").unwrap();
    env.vfs.write(&env.thread, &env.fds, w2, b"b").unwrap();

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut one = [EpollEvent::default(); 1];
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let first = one[0].data;
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let second = one[0].data;
    assert_ne!(first, second);
    assert!((first == 11 && second == 22) || (first == 22 && second == 11));
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Signal and stop interruption on blocking epoll_wait.
    let (stask, sowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let sig_w = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        vfs.epoll_wait(&fds, ep, &mut ev, None, &sowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, stask);
    env.tasks
        .queue_task_signal(stask, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(sig_w.join().unwrap(), EpollWaitOutcome::InterruptedBySignal);

    let (ktask, kowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let stop_w = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        vfs.epoll_wait(&fds, ep, &mut ev, None, &kowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, ktask);
    env.tasks.request_task_stop(ktask);
    assert_eq!(stop_w.join().unwrap(), EpollWaitOutcome::InterruptedByStop);

    env.vfs.close(&env.thread, &env.fds, r1).unwrap();
    env.vfs.close(&env.thread, &env.fds, w1).unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}
