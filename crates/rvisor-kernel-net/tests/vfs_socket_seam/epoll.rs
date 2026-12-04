use super::netlink_proc::build_rtnetlink_dump_req;
use super::*;

// ===========================================================================
// 5. ReadinessListener wakes on RX, peer close, NIC TX/RX, and on_clone
// ===========================================================================

struct LockSafeRecordingListener {
    events: Mutex<Vec<PollEvents>>,
    reenter_net: Arc<NetSubsystem>,
}

impl LockSafeRecordingListener {
    fn new(net: Arc<NetSubsystem>) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            reenter_net: net,
        })
    }

    fn take(&self) -> Vec<PollEvents> {
        core::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl ReadinessListener for LockSafeRecordingListener {
    fn on_ready(&self, events: PollEvents) {
        // Prove ZERO kernel locks are held during callback delivery!
        assert_eq!(
            held_lock_count(),
            0,
            "ReadinessListener::on_ready called while holding kernel locks"
        );
        // Re-enter NetSubsystem / NetStack inside on_ready — would deadlock if any lock were held!
        let _ = self.reenter_net.stack().sandbox_epoch();
        let _ = self.reenter_net.stack().has_pending_tx();
        let _ = self.reenter_net.unix().live_count();
        self.events.lock().unwrap().push(events);
    }
}

#[test]
fn readiness_listeners_fire_outside_locks_on_rx_close_nic_and_on_clone() {
    let sb = TestSandbox::new(105);

    // Verify tx_waker fires outside locks on external outbound traffic
    let tx_wakes = Arc::new(AtomicUsize::new(0));
    let tx_wakes_cb = Arc::clone(&tx_wakes);
    sb.net.set_tx_waker(Some(Arc::new(move || {
        assert_eq!(held_lock_count(), 0);
        tx_wakes_cb.fetch_add(1, Ordering::AcqRel);
    })));

    // External connect emits SYN to tx_queue -> wakes tx_waker -> returns EINPROGRESS
    let ext_cli = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_STREAM | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.net.connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ext_cli,
            &LinuxSockAddr::Inet(Ipv4Addr::new(198, 51, 100, 10), 80),
        ),
        Err(Errno::EINPROGRESS)
    );
    assert!(tx_wakes.load(Ordering::Acquire) >= 1);
    let mut tx_sink = VecTxSink::new();
    assert_eq!(sb.net.drain_nic_tx(&mut tx_sink), 1);
    assert_eq!(tx_sink.len(), 1);
    sb.vfs.close(&sb.thread, &sb.fds, ext_cli).unwrap();

    // --- Loopback TCP RX, peer close, and on_clone listener verification ---
    let srv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet(_, port) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv)
        .unwrap()
    else {
        panic!("expected AF_INET");
    };
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, srv, 16)
        .unwrap();

    let srv_listener = LockSafeRecordingListener::new(Arc::clone(&sb.net));
    let srv_tok = sb
        .vfs
        .register_waiter(
            &sb.thread,
            &sb.fds,
            srv,
            Arc::clone(&srv_listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    // Register client waiter BEFORE connect() to test promoted Control(id) token aliasing!
    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    let cli_listener = LockSafeRecordingListener::new(Arc::clone(&sb.net));
    let _cli_tok = sb
        .vfs
        .register_waiter(
            &sb.thread,
            &sb.fds,
            cli,
            Arc::clone(&cli_listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();

    // Listener received POLLIN for incoming connection!
    assert!(
        srv_listener
            .take()
            .iter()
            .any(|e| e.contains(PollEvents::IN))
    );
    let _ = cli_listener.take();

    let (acc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv, 0)
        .unwrap();
    let acc_listener = LockSafeRecordingListener::new(Arc::clone(&sb.net));
    let _acc_tok = sb
        .vfs
        .register_waiter(
            &sb.thread,
            &sb.fds,
            acc,
            Arc::clone(&acc_listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    // Data from client -> server fires POLLIN on acc_listener!
    sb.vfs
        .write(&sb.thread, &sb.fds, cli, b"wake-server")
        .unwrap();
    assert!(
        acc_listener
            .take()
            .iter()
            .any(|e| e.contains(PollEvents::IN))
    );

    // Data from server -> client fires POLLIN on cli_listener (via promoted_tokens alias)!
    sb.vfs
        .write(&sb.thread, &sb.fds, acc, b"wake-client")
        .unwrap();
    assert!(
        cli_listener
            .take()
            .iter()
            .any(|e| e.contains(PollEvents::IN))
    );

    // Second connection to verify peer close delivers POLLRDHUP / POLLIN wake!
    let cli2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli2,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();
    let (acc2, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv, 0)
        .unwrap();
    let acc2_listener = LockSafeRecordingListener::new(Arc::clone(&sb.net));
    let _ = sb
        .vfs
        .register_waiter(
            &sb.thread,
            &sb.fds,
            acc2,
            Arc::clone(&acc2_listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, cli2).unwrap();
    let close_events = acc2_listener.take();
    assert!(
        close_events
            .iter()
            .any(|e| e.contains(PollEvents::IN) || e.contains(PollEvents::RDHUP)),
        "expected peer close readiness wake, got {close_events:?}"
    );
    sb.vfs.close(&sb.thread, &sb.fds, acc2).unwrap();

    // Unregister srv_listener and verify it stops firing
    sb.vfs
        .unregister_waiter(&sb.thread, &sb.fds, srv, srv_tok)
        .unwrap();
    let _ = srv_listener.take();

    // --- NetSubsystem::on_clone fires EPOLLERR | EPOLLHUP strictly outside locks! ---
    let _ = cli_listener.take();
    let _ = acc_listener.take();
    let reset_count = sb.net.on_clone(JobId::new(1, 999));
    assert!(reset_count >= 2);

    let cli_clone_ev = cli_listener.take();
    assert!(
        cli_clone_ev
            .iter()
            .any(|e| e.contains(PollEvents::ERR | PollEvents::HUP)),
        "promoted client listener must receive EPOLLERR | EPOLLHUP on clone, got {cli_clone_ev:?}"
    );
    let acc_clone_ev = acc_listener.take();
    assert!(
        acc_clone_ev
            .iter()
            .any(|e| e.contains(PollEvents::ERR | PollEvents::HUP)),
        "accepted server listener must receive EPOLLERR | EPOLLHUP on clone, got {acc_clone_ev:?}"
    );

    // Listening socket survived clone intact and can still accept new connections!
    let post_clone_cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            post_clone_cli,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();
    let (post_clone_acc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv, 0)
        .unwrap();
    assert!(srv_listener.take().is_empty()); // unregistered earlier!

    for fd in [cli, acc, post_clone_cli, post_clone_acc, srv] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

// ===========================================================================
// 8. Real rvisor_kernel_fs::epoll::EpollRegistry integration on sockets
//    (TCP RX wakeup, peer close, on_clone EPOLLERR|EPOLLHUP + sandbox_epoch,
//    AF_UNIX, and AF_NETLINK)
// ===========================================================================

#[test]
fn epoll_registry_wakes_on_tcp_rx_peer_close_on_clone_unix_and_netlink() {
    let sb = TestSandbox::new(108);
    let tasks = Arc::clone(sb.vfs.tasks());
    let mut main_task = tasks
        .spawn_init_process(&sb.thread, TaskHandleSet::default())
        .unwrap();
    let mut main_thread = sb.vfs.quiescence().register();

    let epfd = sb
        .vfs
        .epoll_create1(&main_thread, &sb.fds, EPOLL_CLOEXEC)
        .unwrap();

    // --- 8a. TCP listener + client/server pair monitored via EpollRegistry ---
    let srv = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            srv,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet(_, port) = sb
        .net
        .getsockname(&sb.vfs, &main_thread, &sb.fds, srv)
        .unwrap()
    else {
        panic!("expected AF_INET");
    };
    sb.net
        .listen(&sb.vfs, &main_thread, &sb.fds, srv, 16)
        .unwrap();

    let cli = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            cli,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();
    let (acc, _) = sb
        .net
        .accept4(&sb.vfs, &main_thread, &sb.fds, srv, 0)
        .unwrap();

    // Add `acc` (TCP Conn) and `cli` (promoted TCP Control) to epoll!
    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            acc,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLRDHUP | EPOLLET,
                data: 0xAA01,
            }),
        )
        .unwrap();
    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            cli,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLRDHUP | EPOLLET,
                data: 0xCC01,
            }),
        )
        .unwrap();

    // Nothing readable yet -> immediate timeout returns TimedOut.
    let immediate = Deadline::new(ClockId::Monotonic, 0);
    let mut events = [EpollEvent::default(); 4];
    assert_eq!(
        sb.vfs
            .epoll_wait(
                &sb.fds,
                epfd,
                &mut events,
                Some(immediate),
                &main_task.owner,
                &mut main_thread,
            )
            .unwrap(),
        EpollWaitOutcome::TimedOut
    );

    // Blocking epoll_wait woken from another host thread when client writes TCP payload!
    let vfs_bg = Arc::clone(&sb.vfs);
    let fds_bg = Arc::clone(&sb.fds);
    let tasks_bg = Arc::clone(&tasks);
    let task_h = main_task.task;
    let writer = thread::spawn(move || {
        for _ in 0..2_000 {
            if tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let bg_thread = vfs_bg.quiescence().register();
        vfs_bg
            .write(&bg_thread, &fds_bg, cli, b"epoll-tcp-rx")
            .unwrap();
    });

    let outcome = sb
        .vfs
        .epoll_wait(
            &sb.fds,
            epfd,
            &mut events,
            Some(Deadline::new(
                ClockId::Monotonic,
                ClockId::Monotonic.now_nanos().saturating_add(5_000_000_000),
            )),
            &main_task.owner,
            &mut main_thread,
        )
        .unwrap();
    writer.join().unwrap();
    assert_eq!(outcome, EpollWaitOutcome::Ready(1));
    assert_eq!(events[0].data, 0xAA01);
    assert_ne!(events[0].events & EPOLLIN, 0);

    let mut rbuf = [0u8; 32];
    let n = sb.vfs.read(&main_thread, &sb.fds, acc, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"epoll-tcp-rx");

    // --- 8b. Blocking epoll_wait woken by NetSubsystem::on_clone with EPOLLERR | EPOLLHUP! ---
    let net_bg = Arc::clone(&sb.net);
    let tasks_bg = Arc::clone(&tasks);
    let cloner = thread::spawn(move || {
        for _ in 0..2_000 {
            if tasks_bg.waiters().is_in_interruptible_wait(task_h) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let reset = net_bg.on_clone(JobId::new(1, 2008));
        assert!(reset >= 2);
    });

    let clone_out = sb
        .vfs
        .epoll_wait(
            &sb.fds,
            epfd,
            &mut events,
            Some(Deadline::new(
                ClockId::Monotonic,
                ClockId::Monotonic.now_nanos().saturating_add(5_000_000_000),
            )),
            &main_task.owner,
            &mut main_thread,
        )
        .unwrap();
    cloner.join().unwrap();
    let EpollWaitOutcome::Ready(cnt) = clone_out else {
        panic!("expected Ready after on_clone, got {clone_out:?}");
    };
    assert!(cnt >= 1);
    let mut saw_err_hup = false;
    for ev in &events[..cnt] {
        if (ev.data == 0xAA01 || ev.data == 0xCC01)
            && (ev.events & (EPOLLERR | EPOLLHUP)) == (EPOLLERR | EPOLLHUP)
        {
            saw_err_hup = true;
        }
    }
    assert!(
        saw_err_hup,
        "expected EPOLLERR|EPOLLHUP on reset TCP sockets after on_clone, got {:?}",
        &events[..cnt]
    );

    sb.vfs
        .epoll_ctl(&main_thread, &sb.fds, epfd, EPOLL_CTL_DEL, acc, None)
        .unwrap();
    sb.vfs
        .epoll_ctl(&main_thread, &sb.fds, epfd, EPOLL_CTL_DEL, cli, None)
        .unwrap();
    sb.vfs.close(&main_thread, &sb.fds, cli).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, acc).unwrap();

    // --- 8c. Peer close wakeup via EpollRegistry ---
    let cli2 = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            cli2,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();
    let (acc2, _) = sb
        .net
        .accept4(&sb.vfs, &main_thread, &sb.fds, srv, 0)
        .unwrap();
    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            acc2,
            Some(EpollEvent {
                events: EPOLLIN | EPOLLRDHUP,
                data: 0xAA02,
            }),
        )
        .unwrap();
    sb.vfs.close(&main_thread, &sb.fds, cli2).unwrap();
    let close_out = sb
        .vfs
        .epoll_wait(
            &sb.fds,
            epfd,
            &mut events,
            Some(immediate),
            &main_task.owner,
            &mut main_thread,
        )
        .unwrap();
    assert_eq!(close_out, EpollWaitOutcome::Ready(1));
    assert_eq!(events[0].data, 0xAA02);
    assert_ne!(events[0].events & (EPOLLIN | EPOLLRDHUP), 0);
    sb.vfs
        .epoll_ctl(&main_thread, &sb.fds, epfd, EPOLL_CTL_DEL, acc2, None)
        .unwrap();
    sb.vfs.close(&main_thread, &sb.fds, acc2).unwrap();
    sb.vfs.close(&main_thread, &sb.fds, srv).unwrap();

    // --- 8d. AF_UNIX & AF_NETLINK work through EpollRegistry too ---
    let (ux_a, ux_b) = sb
        .net
        .socketpair(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    let nl = sb
        .net
        .socket(
            &sb.vfs,
            &main_thread,
            &sb.fds,
            AF_NETLINK as i32,
            SOCK_DGRAM,
            NETLINK_ROUTE,
        )
        .unwrap();

    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            ux_b,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0x1111,
            }),
        )
        .unwrap();
    sb.vfs
        .epoll_ctl(
            &main_thread,
            &sb.fds,
            epfd,
            EPOLL_CTL_ADD,
            nl,
            Some(EpollEvent {
                events: EPOLLIN,
                data: 0x2222,
            }),
        )
        .unwrap();

    sb.vfs
        .write(&main_thread, &sb.fds, ux_a, b"unix-ep")
        .unwrap();
    let req = build_rtnetlink_dump_req(RTM_GETLINK, 7, 0);
    sb.vfs.write(&main_thread, &sb.fds, nl, &req).unwrap();

    let both_out = sb
        .vfs
        .epoll_wait(
            &sb.fds,
            epfd,
            &mut events,
            Some(immediate),
            &main_task.owner,
            &mut main_thread,
        )
        .unwrap();
    assert_eq!(both_out, EpollWaitOutcome::Ready(2));
    let mut seen: Vec<u64> = events[..2].iter().map(|e| e.data).collect();
    seen.sort_unstable();
    assert_eq!(seen, vec![0x1111, 0x2222]);

    for fd in [ux_a, ux_b, nl, epfd] {
        sb.vfs.close(&main_thread, &sb.fds, fd).unwrap();
    }
    let _ = &mut main_task;
}
