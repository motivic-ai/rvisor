#![forbid(unsafe_code)]

//! Package F8 `eventfd`, `poll`, and `select` integration tests.

mod ipc_devfs_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGUSR1, SigInfo};
use rvisor_kernel_fs::{
    EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, EPOLL_CTL_ADD, EPOLLET, EPOLLIN, EpollEvent,
    EpollWaitOutcome, FD_CLOEXEC, O_NONBLOCK, OpenFlags, PollEvents, PollFd, PollOutcome,
    TIOCSPTLCK,
};
use rvisor_kernel_task::{ClockId, ClockOffsets, ClockRebase};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ipc_devfs_common::{TestEnv, wait_until_blocked};

#[test]
fn eventfd_counter_semaphore_nonblock_and_overflow_blocking() {
    let env = TestEnv::new();

    // Invalid flags rejected.
    assert_eq!(
        env.vfs.create_eventfd(&env.thread, &env.fds, 0, 0x100),
        Err(Errno::EINVAL)
    );

    // Standard accumulation mode + EFD_NONBLOCK + EFD_CLOEXEC.
    let efd = env
        .vfs
        .create_eventfd(&env.thread, &env.fds, 2, EFD_NONBLOCK | EFD_CLOEXEC)
        .unwrap();
    assert_eq!(env.fds.get_fd_flags(efd).unwrap(), FD_CLOEXEC);

    // Reject < 8 bytes and u64::MAX.
    let mut short = [0u8; 4];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, efd, &mut short),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        env.vfs.write(&env.thread, &env.fds, efd, &short),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, efd, &u64::MAX.to_le_bytes()),
        Err(Errno::EINVAL)
    );

    // Accumulate 2 + 5 + 10 = 17, then read resets to 0.
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, efd, &5u64.to_le_bytes())
            .unwrap(),
        8
    );
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, efd, &10u64.to_le_bytes())
            .unwrap(),
        8
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, efd).unwrap(),
        PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM
    );
    let mut buf = [0u8; 8];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, efd, &mut buf).unwrap(),
        8
    );
    assert_eq!(u64::from_le_bytes(buf), 17);
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, efd).unwrap(),
        PollEvents::OUT | PollEvents::WRNORM
    );
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, efd, &mut buf),
        Err(Errno::EAGAIN)
    );
    env.vfs.close(&env.thread, &env.fds, efd).unwrap();

    // Semaphore mode (EFD_SEMAPHORE).
    let sem = env
        .vfs
        .create_eventfd(&env.thread, &env.fds, 3, EFD_SEMAPHORE | EFD_NONBLOCK)
        .unwrap();
    for _ in 0..3 {
        assert_eq!(
            env.vfs.read(&env.thread, &env.fds, sem, &mut buf).unwrap(),
            8
        );
        assert_eq!(u64::from_le_bytes(buf), 1);
    }
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, sem, &mut buf),
        Err(Errno::EAGAIN)
    );
    env.vfs.close(&env.thread, &env.fds, sem).unwrap();

    // Overflow blocking: fill to u64::MAX - 2, then blocking write(5) waits until reader drains!
    let blk = env.vfs.create_eventfd(&env.thread, &env.fds, 0, 0).unwrap();
    let near_max = u64::MAX - 2;
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, blk, &near_max.to_le_bytes())
            .unwrap(),
        8
    );
    // Write of 1 succeeds -> counter reaches u64::MAX - 1 -> POLLOUT clears!
    assert_eq!(
        env.vfs
            .write(&env.thread, &env.fds, blk, &1u64.to_le_bytes())
            .unwrap(),
        8
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, blk).unwrap(),
        PollEvents::IN | PollEvents::RDNORM
    );

    let (wtask, wowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let writer = thread::spawn(move || {
        let mut reg = domain.register();
        vfs.write_blocking(&fds, blk, &5u64.to_le_bytes(), &wowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, wtask);

    // Reading resets counter to 0 and wakes blocked writer!
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, blk, &mut buf).unwrap(),
        8
    );
    assert_eq!(u64::from_le_bytes(buf), u64::MAX - 1);
    assert_eq!(writer.join().unwrap(), 8);

    // Final read observes the writer's 5!
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, blk, &mut buf).unwrap(),
        8
    );
    assert_eq!(u64::from_le_bytes(buf), 5);

    env.vfs.close(&env.thread, &env.fds, blk).unwrap();
    assert_eq!(env.vfs.eventfd_store().active_count(), 0);
}
/// After a restore the sandbox clock is behind the host's; a relative timeout armed on
/// it must still wait its full length in `poll` and `epoll_wait`.
#[test]
fn poll_and_epoll_wait_time_out_on_the_rebased_clock() {
    let mut env = TestEnv::new();
    let rebase = env.tasks.clock_rebase();
    let behind = 100_000_000u64;
    if let Some(short) = (2 * behind).checked_sub(rebase.now_nanos(ClockId::Monotonic)) {
        thread::sleep(Duration::from_nanos(short));
    }
    rebase.set_offsets(ClockOffsets {
        monotonic_offset_ns: -(behind as i64),
        ..rebase.offsets()
    });
    let (rfd, _wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let ep = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let sp = env.spawn_task();
    let timeout = Duration::from_millis(50);

    let mut entries = [PollFd {
        fd: rfd as i32,
        events: EPOLLIN as u16,
        revents: 0,
    }];
    let start = Instant::now();
    let dl = rebase.deadline_after(ClockId::Monotonic, timeout.as_nanos() as u64);
    let res = env
        .vfs
        .poll_fds(&env.fds, &mut entries, Some(dl), &sp.owner, &mut env.thread)
        .unwrap();
    assert_eq!(res, PollOutcome::TimedOut);
    assert!(start.elapsed() >= timeout, "poll: {:?}", start.elapsed());

    let mut out = [EpollEvent::default(); 1];
    let start = Instant::now();
    let dl = rebase.deadline_after(ClockId::Monotonic, timeout.as_nanos() as u64);
    let res = env
        .vfs
        .epoll_wait(&env.fds, ep, &mut out, Some(dl), &sp.owner, &mut env.thread)
        .unwrap();
    assert_eq!(res, EpollWaitOutcome::TimedOut);
    assert!(
        start.elapsed() >= timeout,
        "epoll_wait: {:?}",
        start.elapsed()
    );
}

#[test]
fn poll_and_select_blocking_timeout_interrupt_and_raii_cleanup() {
    let mut env = TestEnv::new();
    let (rfd, wfd) = env.vfs.create_pipe(&env.thread, &env.fds, 0).unwrap();
    let efd = env.vfs.create_eventfd(&env.thread, &env.fds, 0, 0).unwrap();

    let pipe_id = {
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
        id
    };
    let efd_id = {
        let pf = env
            .fds
            .get_and_pin(&env.thread, env.vfs.file_table(), efd)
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
    let pipe_wq = env.vfs.pipe_store().get(pipe_id).unwrap().read_wait_queue();
    let efd_wq = env.vfs.eventfd_store().get(efd_id).unwrap().wait_queue();

    let main_sp = env.spawn_task();

    // 1. Negative fd ignored, closed fd reports POLLNVAL.
    let mut entries = [
        PollFd {
            fd: -1,
            events: EPOLLIN as u16,
            revents: 99,
        },
        PollFd {
            fd: 999,
            events: EPOLLIN as u16,
            revents: 0,
        },
    ];
    let out = env
        .vfs
        .poll_fds(
            &env.fds,
            &mut entries,
            None,
            &main_sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(out, PollOutcome::Ready(1));
    assert_eq!(entries[0].revents, 0);
    assert_eq!(entries[1].revents, PollEvents::NVAL.bits() as u16);

    // 2. Timeout with RAII zero leaked wait entries.
    let mut wait_entries = [
        PollFd {
            fd: rfd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        },
        PollFd {
            fd: efd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        },
    ];
    let dl = ClockRebase::new().deadline_after(ClockId::Monotonic, 15_000_000); // 15 ms
    let res = env
        .vfs
        .poll_fds(
            &env.fds,
            &mut wait_entries,
            Some(dl),
            &main_sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(res, PollOutcome::TimedOut);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));
    assert_eq!(env.tasks.wait_table().queue_len(efd_wq), Some(0));

    // 3. Blocking poll woken by eventfd write from another thread!
    let (ptask, powner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let poller = thread::spawn(move || {
        let mut reg = domain.register();
        let mut pfds = [
            PollFd {
                fd: rfd as i32,
                events: EPOLLIN as u16,
                revents: 0,
            },
            PollFd {
                fd: efd as i32,
                events: EPOLLIN as u16,
                revents: 0,
            },
        ];
        let outcome = vfs
            .poll_fds(&fds, &mut pfds, None, &powner, &mut reg)
            .unwrap();
        (outcome, pfds)
    });
    wait_until_blocked(&env.tasks, ptask);
    env.vfs
        .write(&env.thread, &env.fds, efd, &1u64.to_le_bytes())
        .unwrap();
    let (outcome, pfds) = poller.join().unwrap();
    assert_eq!(outcome, PollOutcome::Ready(1));
    assert_eq!(pfds[0].revents, 0);
    assert_eq!(pfds[1].revents, EPOLLIN as u16);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));
    assert_eq!(env.tasks.wait_table().queue_len(efd_wq), Some(0));

    // 4. Signal and stop interruption on poll_fds -> zero leaked wait entries!
    let mut b8 = [0u8; 8];
    env.vfs.read(&env.thread, &env.fds, efd, &mut b8).unwrap();

    let (stask, sowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let sig_poller = thread::spawn(move || {
        let mut reg = domain.register();
        let mut pfds = [PollFd {
            fd: rfd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        }];
        vfs.poll_fds(&fds, &mut pfds, None, &sowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, stask);
    env.tasks
        .queue_task_signal(stask, SIGUSR1, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(sig_poller.join().unwrap(), PollOutcome::InterruptedBySignal);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));

    let (ktask, kowner) = env.spawn_worker_task();
    let domain = Arc::clone(&env.domain);
    let vfs = Arc::clone(&env.vfs);
    let fds = Arc::clone(&env.fds);
    let stop_poller = thread::spawn(move || {
        let mut reg = domain.register();
        let mut pfds = [PollFd {
            fd: rfd as i32,
            events: EPOLLIN as u16,
            revents: 0,
        }];
        vfs.poll_fds(&fds, &mut pfds, None, &kowner, &mut reg)
            .unwrap()
    });
    wait_until_blocked(&env.tasks, ktask);
    env.tasks.request_task_stop(ktask);
    assert_eq!(stop_poller.join().unwrap(), PollOutcome::InterruptedByStop);
    assert_eq!(env.tasks.wait_table().queue_len(pipe_wq), Some(0));

    // 5. select_fds helper + EBADF on closed fd.
    env.vfs.write(&env.thread, &env.fds, wfd, b"hi").unwrap();
    let sel = env
        .vfs
        .select_fds(
            &env.fds,
            &[rfd, efd],
            &[wfd],
            &[],
            None,
            &main_sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(sel.read_fds, vec![rfd]);
    assert_eq!(sel.write_fds, vec![wfd]);
    assert_eq!(
        env.vfs.select_fds(
            &env.fds,
            &[999],
            &[],
            &[],
            None,
            &main_sp.owner,
            &mut env.thread,
        ),
        Err(Errno::EBADF)
    );

    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, efd).unwrap();
}
#[test]
fn audit_6_minor_select_hup_write_isig_same_len_and_epoll_poll_readiness() {
    let mut env = TestEnv::new();
    let sp = env.spawn_task();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (_devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // 1. select_fds with write-only hung-up PTY slave reports it in write_fds (never empty bitset).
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

    // 2. ISIG flush + new line of identical length in one master write still sets
    // `produced_slave_input = true` and wakes blocked readers!
    env.vfs
        .write(&env.thread, &env.fds, master, b"old\n")
        .unwrap();
    // Flush "old\n" (4 bytes, 1 record) via ^C and immediately queue "new\n" (4 bytes, 1 record).
    let ep_s = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep_s,
            EPOLL_CTL_ADD,
            slave,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLET,
                data: 55,
            }),
        )
        .unwrap();
    let zero_dl = Some(ClockRebase::new().deadline_after(ClockId::Monotonic, 0));
    let mut one = [EpollEvent::default(); 1];
    // Consume initial ET event for "old\n".
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_s,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    // Write ^C + "new\n": record count stays 1->0->1 and byte count stays 4->0->4, yet ET MUST fire!
    env.vfs
        .write(&env.thread, &env.fds, master, b"\x03new\n")
        .unwrap();
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep_s,
                &mut one,
                zero_dl,
                &sp.owner,
                &mut env.thread
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    let mut sbuf = [0u8; 16];
    let n = env
        .vfs
        .read(&env.thread, &env.fds, slave, &mut sbuf)
        .unwrap();
    assert_eq!(&sbuf[..n], b"new\n");

    // Close master -> POLLHUP on slave -> select_fds(write_fds = [slave]) reports write_fds = [slave]!
    env.vfs.close(&env.thread, &env.fds, master).unwrap();
    let sel = env
        .vfs
        .select_fds(
            &env.fds,
            &[],
            &[slave],
            &[],
            zero_dl,
            &sp.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(sel.outcome, Some(PollOutcome::Ready(1)));
    assert_eq!(sel.write_fds, vec![slave]);

    // 3. `vfs.poll_readiness(epfd)` verifies live target readiness & prunes drained LT items.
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
                events: EPOLLIN,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs.write(&env.thread, &env.fds, wfd, b"k").unwrap();
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ep).unwrap(),
        PollEvents::IN | PollEvents::RDNORM
    );
    // Deliver LT event (re-queues rfd), then drain rfd -> poll_readiness(ep) must return EMPTY!
    assert_eq!(
        env.vfs
            .epoll_wait(&env.fds, ep, &mut one, zero_dl, &sp.owner, &mut env.thread)
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, rfd, &mut sbuf).unwrap(),
        1
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ep).unwrap(),
        PollEvents::EMPTY
    );

    env.vfs.close(&env.thread, &env.fds, slave).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep_s).unwrap();
    env.vfs.close(&env.thread, &env.fds, rfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, wfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep).unwrap();
}
