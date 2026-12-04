#![forbid(unsafe_code)]

//! Package F8 `epoll` concurrency, PTY deferred-wakeup, and audit regression tests.

mod ipc_devfs_common;

use rvisor_kernel_fs::{
    EFD_NONBLOCK, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLLET, EPOLLHUP, EPOLLIN, EpollEvent,
    EpollWaitOutcome, O_NONBLOCK, OpenFlags, TIOCSPTLCK,
};
use rvisor_kernel_task::{ClockId, ClockRebase, TaskHandleSet};
use std::sync::{Arc, Barrier};
use std::thread;

use ipc_devfs_common::{TestEnv, wait_until_blocked};

#[test]
fn epoll_multithreaded_deferred_wakeups_strict_lock_order() {
    let env = TestEnv::new();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();

    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let efd = env
        .vfs
        .create_eventfd(&env.thread, &env.fds, 0, EFD_NONBLOCK)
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
                data: 1,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep,
            EPOLL_CTL_ADD,
            efd,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 2,
            }),
        )
        .unwrap();

    let iterations = 64usize;
    let barrier = Arc::new(Barrier::new(3));

    // Producer 1: pipe writer (`PipeOrSocket 120 -> WaitQueue 150 -> DeferredList -> EpollReady 130`).
    let b1 = Arc::clone(&barrier);
    let d1 = Arc::clone(&env.domain);
    let v1 = Arc::clone(&env.vfs);
    let f1 = Arc::clone(&env.fds);
    let t_pipe = thread::spawn(move || {
        let reg = d1.register();
        b1.wait();
        for _ in 0..iterations {
            assert_eq!(v1.write(&reg, &f1, wfd, b"p").unwrap(), 1);
            thread::yield_now();
        }
    });

    // Producer 2: eventfd writer.
    let b2 = Arc::clone(&barrier);
    let d2 = Arc::clone(&env.domain);
    let v2 = Arc::clone(&env.vfs);
    let f2 = Arc::clone(&env.fds);
    let t_efd = thread::spawn(move || {
        let reg = d2.register();
        b2.wait();
        for _ in 0..iterations {
            assert_eq!(v2.write(&reg, &f2, efd, &1u64.to_le_bytes()).unwrap(), 8);
            thread::yield_now();
        }
    });

    // Consumer: epoll_wait in blocking loop until all bytes + counter increments observed.
    let mut creg = env.domain.register();
    let csp = env
        .tasks
        .spawn_init_process(&creg, TaskHandleSet::default())
        .unwrap();
    barrier.wait();

    let mut pipe_total = 0usize;
    let mut efd_total = 0u64;
    let mut events = [EpollEvent::default(); 4];
    let mut pbuf = [0u8; 64];
    let mut ebuf = [0u8; 8];

    while pipe_total < iterations || efd_total < iterations as u64 {
        let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000_000);
        match env
            .vfs
            .epoll_wait(&env.fds, ep, &mut events, Some(dl), &csp.owner, &mut creg)
            .unwrap()
        {
            EpollWaitOutcome::Ready(n) => {
                for ev in &events[..n] {
                    if ev.data == 1 {
                        while let Ok(k) = env.vfs.read(&creg, &env.fds, rfd, &mut pbuf) {
                            if k == 0 {
                                break;
                            }
                            pipe_total += k;
                        }
                    } else if ev.data == 2 {
                        while let Ok(8) = env.vfs.read(&creg, &env.fds, efd, &mut ebuf) {
                            efd_total += u64::from_le_bytes(ebuf);
                        }
                    }
                }
            }
            other => panic!("unexpected epoll_wait outcome: {other:?}"),
        }
    }

    t_pipe.join().unwrap();
    t_efd.join().unwrap();
    assert_eq!(pipe_total, iterations);
    assert_eq!(efd_total, iterations as u64);

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, efd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}
#[test]
fn epoll_watching_pty_master_and_slave_deferred_wakeups() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let master = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .ioctl(&env.thread, &env.fds, master, TIOCSPTLCK, 0)
        .unwrap();
    let slave = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let ep_slave = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep_master = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();

    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_slave,
            EPOLL_CTL_ADD,
            slave,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_master,
            EPOLL_CTL_ADD,
            master,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 2,
            }),
        )
        .unwrap();

    // Worker sleeps on ep_slave; main thread sends canonical line on master -> deferred wakeup!
    let (stask, sowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let w_slave = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        let res = vfs
            .epoll_wait(&fds, ep_slave, &mut ev, None, &sowner, &mut reg)
            .unwrap();
        (res, ev[0])
    });
    wait_until_blocked(&env.tasks, stask);
    env.vfs
        .write(&env.thread, &env.fds, master, b"cmd\r")
        .unwrap();
    let (res, ev0) = w_slave.join().unwrap();
    assert_eq!(res, EpollWaitOutcome::Ready(1));
    assert_eq!(
        ev0,
        EpollEvent {
            events: EPOLLIN,
            data: 1
        }
    );

    // Drain slave & master echo, then verify master close wakes ep_slave with EPOLLHUP!
    let mut b = [0u8; 32];
    let _ = env.vfs.read(&env.thread, &env.fds, slave, &mut b).unwrap();
    let _ = env.vfs.read(&env.thread, &env.fds, master, &mut b).unwrap();

    let (htask, howner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let w_hup = thread::spawn(move || {
        let mut reg = domain.register();
        let mut ev = [EpollEvent::default(); 2];
        let res = vfs
            .epoll_wait(&fds, ep_slave, &mut ev, None, &howner, &mut reg)
            .unwrap();
        (res, ev[0])
    });
    wait_until_blocked(&env.tasks, htask);
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    let (res_hup, ev_hup) = w_hup.join().unwrap();
    assert_eq!(res_hup, EpollWaitOutcome::Ready(1));
    assert_ne!(ev_hup.events & EPOLLHUP, 0);

    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_master).unwrap();
    assert_eq!(env.vfs.pty_registry().active_count(), 0);
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}
#[test]
fn audit_1_epoll_lt_round_robin_no_starvation_and_concurrent_waiters() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();

    // Part A: Two ready level-triggered pipes polled with `out.len() == 1` must alternate
    // in fair round-robin order (zero starvation).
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
                events: EPOLLIN,
                data: 101,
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
                events: EPOLLIN,
                data: 202,
            }),
        )
        .unwrap();

    env.vfs.write(&env.thread, &env.fds, w1, b"x").unwrap();
    env.vfs.write(&env.thread, &env.fds, w2, b"y").unwrap();

    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut one = [EpollEvent::default(); 1];
    let mut seen = Vec::new();
    for _ in 0..6 {
        assert_eq!(
            env.vfs
                .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
                .unwrap(),
            EpollWaitOutcome::Ready(1)
        );
        seen.push(one[0].data);
    }
    assert_eq!(seen, vec![101, 202, 101, 202, 101, 202]);

    env.vfs.close(&env.thread, &env.fds, r1).unwrap();
    env.vfs.close(&env.thread, &env.fds, w1).unwrap();
    env.vfs.close(&env.thread, &env.fds, r2).unwrap();
    env.vfs.close(&env.thread, &env.fds, w2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();

    // Part B: Two concurrent `epoll_wait` sleepers sharing one `epfd` with overflow ready
    // events (`out.len() == 1`, two ET pipes made ready) must BOTH wake with zero hangs!
    let ep2 = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (r3, w3) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    let (r4, w4) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep2,
            EPOLL_CTL_ADD,
            r3,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 301,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep2,
            EPOLL_CTL_ADD,
            r4,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 302,
            }),
        )
        .unwrap();

    for _round in 0..20 {
        let (t1, o1) = env.spawn_worker_task();
        let (t2, o2) = env.spawn_worker_task();

        let d1 = Arc::clone(&env.domain);
        let v1 = Arc::clone(&env.vfs);
        let f1 = Arc::clone(&env.fds);
        let h1 = thread::spawn(move || {
            let mut reg = d1.register();
            let mut ev = [EpollEvent::default(); 1];
            let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000_000);
            let res = v1
                .epoll_wait(&f1, ep2, &mut ev, Some(dl), &o1, &mut reg)
                .unwrap();
            (res, ev[0].data)
        });

        let d2 = Arc::clone(&env.domain);
        let v2 = Arc::clone(&env.vfs);
        let f2 = Arc::clone(&env.fds);
        let h2 = thread::spawn(move || {
            let mut reg = d2.register();
            let mut ev = [EpollEvent::default(); 1];
            let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 2_000_000_000);
            let res = v2
                .epoll_wait(&f2, ep2, &mut ev, Some(dl), &o2, &mut reg)
                .unwrap();
            (res, ev[0].data)
        });

        wait_until_blocked(&env.tasks, t1);
        wait_until_blocked(&env.tasks, t2);

        env.vfs.write(&env.thread, &env.fds, w3, b"a").unwrap();
        env.vfs.write(&env.thread, &env.fds, w4, b"b").unwrap();

        let (res1, data1) = h1.join().unwrap();
        let (res2, data2) = h2.join().unwrap();
        assert_eq!(res1, EpollWaitOutcome::Ready(1));
        assert_eq!(res2, EpollWaitOutcome::Ready(1));
        let mut pair = vec![data1, data2];
        pair.sort_unstable();
        assert_eq!(pair, vec![301, 302]);

        let mut b = [0u8; 8];
        let _ = env.vfs.read(&env.thread, &env.fds, r3, &mut b);
        let _ = env.vfs.read(&env.thread, &env.fds, r4, &mut b);
    }

    // Part C: Nested parent epoll woken when inner epoll re-queues overflow ready item.
    let ep_outer = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_outer,
            EPOLL_CTL_ADD,
            ep2,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 999,
            }),
        )
        .unwrap();
    env.vfs.write(&env.thread, &env.fds, w3, b"1").unwrap();
    env.vfs.write(&env.thread, &env.fds, w4, b"2").unwrap();
    // Consume initial ET event on ep_outer.
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_outer,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    // Harvest only 1 of 2 ready items on ep2 -> Phase 3 re-queues the 2nd and notifies ep_outer!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep2, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_outer,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(one[0].data, 999);

    env.vfs.close(&env.thread, &env.fds, ep_outer).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep2).unwrap();
    env.vfs.close(&env.thread, &env.fds, r3).unwrap();
    env.vfs.close(&env.thread, &env.fds, w3).unwrap();
    env.vfs.close(&env.thread, &env.fds, r4).unwrap();
    env.vfs.close(&env.thread, &env.fds, w4).unwrap();
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}
#[test]
fn audit_4_epoll_concurrent_ctl_add_del_no_leak_or_graph_corruption() {
    let env = TestEnv::new();
    let ep_outer = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep_inner = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let (rfd, wfd) = env
        .vfs
        .create_pipe(&env.thread, &env.fds, O_NONBLOCK)
        .unwrap();

    let ep_outer_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), ep_outer)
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
    let pipe_wq = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), rfd)
            .unwrap();
        let pin = env.thread.pin();
        let id = env
            .vfs
            .file_table()
            .meta_lockfree(&pin, pf.handle())
            .unwrap()
            .backend_id;
        env.vfs.unpin_file(&env.thread, pf);
        env.vfs.pipe_store().get(id).unwrap().read_wait_queue()
    };

    // Hammer concurrent ADD and DEL on both a pipe FD and a nested epoll FD.
    let bar = Arc::new(Barrier::new(2));
    let b1 = Arc::clone(&bar);
    let d1 = Arc::clone(&env.domain);
    let v1 = Arc::clone(&env.vfs);
    let f1 = Arc::clone(&env.fds);
    let adder = thread::spawn(move || {
        let reg = d1.register();
        b1.wait();
        for i in 0..200u64 {
            let _ = v1.epoll_ctl(
                &reg,
                &f1,
                ep_outer,
                EPOLL_CTL_ADD,
                rfd,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: i,
                }),
            );
            let _ = v1.epoll_ctl(
                &reg,
                &f1,
                ep_outer,
                EPOLL_CTL_ADD,
                ep_inner,
                Some(EpollEvent {
                    events: EPOLLIN,
                    data: i,
                }),
            );
        }
    });

    let b2 = Arc::clone(&bar);
    let d2 = Arc::clone(&env.domain);
    let v2 = Arc::clone(&env.vfs);
    let f2 = Arc::clone(&env.fds);
    let deleter = thread::spawn(move || {
        let reg = d2.register();
        b2.wait();
        for _ in 0..200 {
            let _ = v2.epoll_ctl(&reg, &f2, ep_outer, EPOLL_CTL_DEL, rfd, None);
            let _ = v2.epoll_ctl(&reg, &f2, ep_outer, EPOLL_CTL_DEL, ep_inner, None);
        }
    });

    adder.join().unwrap();
    deleter.join().unwrap();

    // Clean up any final registered entry and verify zero leaked wait entries or graph edges!
    let _ = env
        .vfs
        .epoll_ctl(&env.thread, &env.fds, ep_outer, EPOLL_CTL_DEL, rfd, None);
    let _ = env.vfs.epoll_ctl(
        &env.thread,
        &env.fds,
        ep_outer,
        EPOLL_CTL_DEL,
        ep_inner,
        None,
    );

    assert_eq!(env.vfs.epoll_registry().interest_count(ep_outer_id), 0);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));

    // Graph must still cleanly allow reversing direction (`ep_inner -> ep_outer`) if edge was
    // properly cleaned up!
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_inner,
            EPOLL_CTL_ADD,
            ep_outer,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 1,
            }),
        )
        .unwrap();

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_inner).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_outer).unwrap();
    assert_eq!(env.vfs.epoll_registry().active_instance_count(), 0);
}
