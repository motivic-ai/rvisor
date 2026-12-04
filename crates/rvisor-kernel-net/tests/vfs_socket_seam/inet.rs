use super::*;

// ===========================================================================
// 1. Full AF_INET & AF_INET6 TCP client/server + dual-stack through Vfs
// ===========================================================================

#[test]
fn tcp_ipv4_ipv6_full_lifecycle_through_vfs_and_fd_table() {
    let sb = TestSandbox::new(101);

    // Non-socket FD returns ENOTSOCK on socket syscalls.
    let reg_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &sb.fds,
            b"/plain.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(
        sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, reg_fd, 16),
        Err(Errno::ENOTSOCK)
    );
    sb.vfs.close(&sb.thread, &sb.fds, reg_fd).unwrap();

    // --- IPv4 TCP server & client ---
    let srv_fd = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_STREAM | SOCK_CLOEXEC,
            0,
        )
        .unwrap();
    assert_eq!(sb.fds.get_fd_flags(srv_fd).unwrap(), FD_CLOEXEC);

    // SO_REUSEADDR = 1
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv_fd,
            SOL_SOCKET,
            2, // SO_REUSEADDR
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    let mut opt_buf = [0u8; 4];
    assert_eq!(
        sb.net
            .getsockopt(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                srv_fd,
                SOL_SOCKET,
                2,
                &mut opt_buf
            )
            .unwrap(),
        4
    );
    assert_eq!(i32::from_ne_bytes(opt_buf), 1);

    // fstat reports S_IFSOCK
    let st = sb.vfs.fstat(&sb.thread, &sb.fds, srv_fd).unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFSOCK);
    assert_eq!(st.mode, S_IFSOCK | 0o777);

    // Bind ephemeral port on 127.0.0.1
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv_fd,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let bound = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv_fd)
        .unwrap();
    let LinuxSockAddr::Inet(bound_ip, port) = bound else {
        panic!("expected AF_INET bound address, got {bound:?}");
    };
    assert_eq!(bound_ip, Ipv4Addr::LOCALHOST);
    assert_ne!(port, 0);

    // Listen and verify FIONREAD on listening socket returns EINVAL
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, srv_fd, 16)
        .unwrap();
    assert_eq!(
        sb.vfs.ioctl(&sb.thread, &sb.fds, srv_fd, FIONREAD, 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.net.getpeername(&sb.vfs, &sb.thread, &sb.fds, srv_fd),
        Err(Errno::ENOTCONN)
    );
    assert_eq!(
        sb.vfs.poll_readiness(&sb.thread, &sb.fds, srv_fd).unwrap(),
        PollEvents::EMPTY
    );

    // Client connects over loopback
    let cli_fd = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_STREAM,
            IPPROTO_TCP,
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli_fd,
            IPPROTO_TCP,
            1, // TCP_NODELAY
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli_fd,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port),
        )
        .unwrap();

    // Server listener is now POLLIN!
    assert!(
        sb.vfs
            .poll_readiness(&sb.thread, &sb.fds, srv_fd)
            .unwrap()
            .contains(PollEvents::IN)
    );

    // accept4 with SOCK_NONBLOCK | SOCK_CLOEXEC
    let (acc_fd, peer_addr) = sb
        .net
        .accept4(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv_fd,
            SOCK_NONBLOCK | SOCK_CLOEXEC,
        )
        .unwrap();
    assert_eq!(sb.fds.get_fd_flags(acc_fd).unwrap(), FD_CLOEXEC);
    {
        let p = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), acc_fd)
            .unwrap();
        let flags = {
            let pin = sb.thread.pin();
            sb.vfs.file_table().status_flags(&pin, p.handle()).unwrap()
        };
        assert!(flags.contains(OpenFlags::NONBLOCK));
        sb.vfs.unpin_file(&sb.thread, p);
    }

    // FIONBIO toggles O_NONBLOCK off and on cleanly
    sb.vfs
        .ioctl(&sb.thread, &sb.fds, acc_fd, FIONBIO, 0)
        .unwrap();
    {
        let p = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), acc_fd)
            .unwrap();
        let flags = {
            let pin = sb.thread.pin();
            sb.vfs.file_table().status_flags(&pin, p.handle()).unwrap()
        };
        assert!(!flags.contains(OpenFlags::NONBLOCK));
        sb.vfs.unpin_file(&sb.thread, p);
    }

    let cli_local = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, cli_fd)
        .unwrap();
    let cli_peer = sb
        .net
        .getpeername(&sb.vfs, &sb.thread, &sb.fds, cli_fd)
        .unwrap();
    let acc_local = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, acc_fd)
        .unwrap();
    let acc_peer = sb
        .net
        .getpeername(&sb.vfs, &sb.thread, &sb.fds, acc_fd)
        .unwrap();
    assert_eq!(peer_addr, cli_local);
    assert_eq!(acc_peer, cli_local);
    assert_eq!(cli_peer, acc_local);
    assert_eq!(cli_peer, LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port));

    // Client writes via Vfs::write, server checks FIONREAD + poll_readiness + Vfs::read
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, cli_fd, b"hello tcp v4")
            .unwrap(),
        12
    );
    assert_eq!(
        sb.vfs
            .ioctl(&sb.thread, &sb.fds, acc_fd, FIONREAD, 0)
            .unwrap(),
        12
    );
    let acc_ev = sb.vfs.poll_readiness(&sb.thread, &sb.fds, acc_fd).unwrap();
    assert!(acc_ev.contains(PollEvents::IN | PollEvents::OUT));

    let mut rbuf = [0u8; 64];
    let n = sb.vfs.read(&sb.thread, &sb.fds, acc_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"hello tcp v4");
    assert_eq!(
        sb.vfs
            .ioctl(&sb.thread, &sb.fds, acc_fd, FIONREAD, 0)
            .unwrap(),
        0
    );

    // Server replies and shuts down write half -> client reads reply then EOF
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, acc_fd, b"pong v4")
            .unwrap(),
        7
    );
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, acc_fd, ShutdownHow::Write)
        .unwrap();
    let n = sb.vfs.read(&sb.thread, &sb.fds, cli_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"pong v4");
    assert_eq!(
        sb.vfs.read(&sb.thread, &sb.fds, cli_fd, &mut rbuf).unwrap(),
        0
    );
    assert!(
        sb.vfs
            .poll_readiness(&sb.thread, &sb.fds, cli_fd)
            .unwrap()
            .contains(PollEvents::RDHUP)
    );

    // Close all IPv4 sockets cleanly via Vfs::close (invoking FileOps::release)
    sb.vfs.close(&sb.thread, &sb.fds, cli_fd).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, acc_fd).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, srv_fd).unwrap();

    // --- IPv6 TCP server & client (including ::1 and dual-stack ::ffff:127.0.0.1) ---
    let srv6 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv6,
            &LinuxSockAddr::Inet6(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet6(_, port6, _, _) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv6)
        .unwrap()
    else {
        panic!("expected AF_INET6");
    };
    assert_ne!(port6, 0);
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, srv6, 8)
        .unwrap();

    // Pure IPv6 client to ::1
    let cli6 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, port6, 0, 0),
        )
        .unwrap();
    let (acc6, peer6) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv6, 0)
        .unwrap();
    assert!(
        matches!(peer6, LinuxSockAddr::Inet6(ip, p, 0, 0) if ip == Ipv6Addr::LOCALHOST && p != 0)
    );
    sb.vfs.write(&sb.thread, &sb.fds, cli6, b"ipv6 ok").unwrap();
    let n = sb.vfs.read(&sb.thread, &sb.fds, acc6, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"ipv6 ok");

    // Dual-stack: IPv4 client connects to AF_INET6 wildcard listener -> accepted peer is ::ffff:127.0.0.1
    let cli4_ds = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli4_ds,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port6),
        )
        .unwrap();
    let (acc_ds, peer_ds) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv6, 0)
        .unwrap();
    let mapped_lo = Ipv4Addr::LOCALHOST.to_ipv6_mapped();
    assert!(matches!(peer_ds, LinuxSockAddr::Inet6(ip, p, 0, 0) if ip == mapped_lo && p != 0));
    assert_eq!(
        sb.net
            .getpeername(&sb.vfs, &sb.thread, &sb.fds, acc_ds)
            .unwrap(),
        peer_ds
    );

    for fd in [cli6, acc6, cli4_ds, acc_ds, srv6] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn tcp_connect_to_refused_port_never_returns_ok() {
    let sb = TestSandbox::new(9001);

    // 1. Synchronous loopback refusal: connect() to an unlistening localhost port
    //    transitions the socket straight to Closed (with SO_ERROR = ECONNREFUSED)
    //    before connect_with_creds inspects tcp_state(). It must return ECONNREFUSED,
    //    not Ok(()).
    let lo_cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    assert_eq!(
        sb.net.connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            lo_cli,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 44_444),
        ),
        Err(Errno::ECONNREFUSED),
        "loopback connect to closed port must fail with ECONNREFUSED, not Ok(())"
    );
    sb.vfs.close(&sb.thread, &sb.fds, lo_cli).unwrap();

    // 2. Concurrent external refusal: the RX pump delivers the peer's RST|ACK right
    //    after maybe_wake_tx() flushes the SYN and before connect_with_creds reads
    //    tcp_state(). This models the race observed in worker_net where connect()
    //    returned 0 and the subsequent write() failed with ECONNREFUSED.
    let peer = NetSubsystem::new_default(JobId::new(1, 9002));
    let peer_ip = peer.stack().identity().ipv6_addr;
    let net_cb = Arc::clone(&sb.net);
    let peer_cb = Arc::clone(&peer);
    sb.net.set_tx_waker(Some(Arc::new(move || {
        let mut to_peer = VecTxSink::new();
        if net_cb.drain_nic_tx(&mut to_peer) == 0 {
            return;
        }
        let req_batch: Vec<_> = to_peer
            .frames
            .iter()
            .map(|f| (f.meta, f.bytes.as_slice()))
            .collect();
        peer_cb.process_nic_rx(&req_batch);
        let mut replies = VecTxSink::new();
        if peer_cb.drain_nic_tx(&mut replies) > 0 {
            let reply_batch: Vec<_> = replies
                .frames
                .iter()
                .map(|f| (f.meta, f.bytes.as_slice()))
                .collect();
            net_cb.process_nic_rx(&reply_batch);
        }
    })));

    let ext_cli = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.net.connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ext_cli,
            &LinuxSockAddr::Inet6(peer_ip, 9_999, 0, 0),
        ),
        Err(Errno::ECONNREFUSED),
        "external connect refused by peer RST before state check must fail with ECONNREFUSED"
    );
    sb.net.set_tx_waker(None);
    sb.vfs.close(&sb.thread, &sb.fds, ext_cli).unwrap();
}

#[test]
fn wave3_tcp_loopback_16kb_full_delivery_and_timewait_shutdown_enotconn() {
    let sb = TestSandbox::new(822);

    let srv = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0),
        )
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, srv, 4).unwrap();
    let srv_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv)
        .unwrap();

    let cli = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &srv_addr)
        .unwrap();
    let (acc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv, 0)
        .unwrap();

    // 1. Single 10 KiB and 16 KiB sends must arrive intact without Nagle+delack stall.
    for size in [10 * 1024usize, 16 * 1024usize] {
        let payload: Vec<u8> = (0..size).map(|i| (i & 0xff) as u8).collect();
        let sent = sb
            .net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                cli,
                &payload,
                MsgFlags::EMPTY,
                None,
            )
            .unwrap();
        assert_eq!(sent, size);

        let mut recv_buf = vec![0u8; size];
        let (got, _, _) = sb
            .net
            .recvfrom(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                acc,
                &mut recv_buf,
                MsgFlags::DONTWAIT,
            )
            .unwrap();
        assert_eq!(got, size);
        assert_eq!(recv_buf, payload);
    }

    // 2. shutdown(SHUT_WR) after entering TIME_WAIT returns ENOTCONN.
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, acc, ShutdownHow::Write)
        .unwrap();
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, cli, ShutdownHow::Both)
        .unwrap();
    assert_eq!(
        sb.net
            .shutdown(&sb.vfs, &sb.thread, &sb.fds, acc, ShutdownHow::Write),
        Err(Errno::ENOTCONN)
    );

    for fd in [acc, cli, srv] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave4_tcp_connected_opts_msg_trunc_inq_congestion_and_unspec_connect() {
    let sb = TestSandbox::new(824);
    let mut out4 = [0u8; 4];

    // 1. Unconnected TCP send returns EPIPE (not ENOTCONN).
    let raw_tcp = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    assert_eq!(
        sb.net.sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            b"hi",
            MsgFlags::EMPTY,
            None,
        ),
        Err(Errno::EPIPE)
    );

    // 2. TCP_SYNCNT (7), TCP_DEFER_ACCEPT (9), TCP_WINDOW_CLAMP (10), TCP_CONGESTION (13).
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 7, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 6);
    assert_eq!(
        sb.net.setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            7,
            &0i32.to_ne_bytes(),
        ),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.net.setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            7,
            &256i32.to_ne_bytes(),
        ),
        Err(Errno::EINVAL)
    );
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            7,
            &12i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 7, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 12);

    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            9,
            &(-5i32).to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 9, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 0);
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            9,
            &3i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 9, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 3);

    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            10,
            &0i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 10, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 0);
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            raw_tcp,
            6,
            10,
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 10, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 1152);

    let mut cc_buf = [0xffu8; 32];
    let cc_len = sb
        .net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_tcp, 6, 13, &mut cc_buf)
        .unwrap();
    assert_eq!(cc_len, 16);
    assert!(cc_buf[..16].contains(&0));

    // 3. SO_SNDBUF / SO_RCVBUF unsigned clamp: 0xffffffff (-1i32) clamps to MAX_SO_BUF, not MIN.
    let neg_one = (-1i32).to_ne_bytes();
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, raw_tcp, SOL_SOCKET, 7, &neg_one,
        )
        .unwrap();
    sb.net
        .getsockopt(
            &sb.vfs, &sb.thread, &sb.fds, raw_tcp, SOL_SOCKET, 7, &mut out4,
        )
        .unwrap();
    assert!(i32::from_ne_bytes(out4) >= 1_048_576);

    // 4. Connected TCP: persist SO_RCVTIMEO/SO_SNDTIMEO, MSG_TRUNC, TCP_INQ, SO_ACCEPTCONN after shutdown.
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
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, srv, 4).unwrap();
    let srv_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv)
        .unwrap();

    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &srv_addr)
        .unwrap();
    let (acc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv, 0)
        .unwrap();

    // SO_RCVTIMEO persists on promoted/accepted TCP connections.
    let mut tv = [0u8; 16];
    tv[..8].copy_from_slice(&2i64.to_ne_bytes());
    tv[8..16].copy_from_slice(&500_000i64.to_ne_bytes());
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, acc, SOL_SOCKET, 20, &tv)
        .unwrap();
    let mut tv_out = [0u8; 16];
    sb.net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            acc,
            SOL_SOCKET,
            20,
            &mut tv_out,
        )
        .unwrap();
    assert_eq!(tv_out, tv);

    // TCP_DEFER_ACCEPT (9) and TCP_SYNCNT (7) round-trip on promoted client TCP sockets.
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, cli, 6, 9, &7i32.to_ne_bytes())
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, cli, 6, 9, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 7);
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, cli, 6, 7, &9i32.to_ne_bytes())
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, cli, 6, 7, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 9);

    // MSG_TRUNC | MSG_PEEK and MSG_TRUNC leave buffer untouched.
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli,
            b"abcdefgh",
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    let mut zeros = [0u8; 4];
    let (n_peek, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            acc,
            &mut zeros,
            MsgFlags::TRUNC | MsgFlags::PEEK,
        )
        .unwrap();
    assert_eq!(n_peek, 4);
    assert_eq!(zeros, [0u8; 4]);

    // Enable TCP_INQ (36) and read 4 bytes: TCP_CM_INQ cmsg must report 4 remaining bytes.
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            acc,
            6,
            36,
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    let mut part = [0u8; 4];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            acc,
            &mut part,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&part[..out.bytes], b"abcd");
    assert!(out.extra_cmsgs.iter().any(|c| matches!(
        c,
        LinuxCmsg::Raw {
            level: 6,
            cmsg_type: 36,
            data,
        } if i32::from_ne_bytes(data[..4].try_into().unwrap()) == 4
    )));

    let (n_trunc, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            acc,
            &mut zeros,
            MsgFlags::TRUNC,
        )
        .unwrap();
    assert_eq!(n_trunc, 4);
    assert_eq!(zeros, [0u8; 4]);

    // SO_ACCEPTCONN returns 0 after shutdown(SHUT_RD) on listener.
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, srv, ShutdownHow::Read)
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, srv, SOL_SOCKET, 30, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 0);

    for fd in [raw_tcp, srv, cli, acc] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn tcp_recvmsg_orders_so_timestamp_before_tcp_inq() {
    let sb = TestSandbox::new(9876);
    let listener = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let bound = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, listener)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 8)
        .unwrap();

    let client = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, client, &bound)
        .unwrap();
    let (accepted, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, listener, 0)
        .unwrap();

    // Enable both TCP_INQ (36) and SO_TIMESTAMP (29) on the accepted socket.
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            accepted,
            IPPROTO_TCP,
            36,
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            accepted,
            SOL_SOCKET,
            29,
            &1i32.to_ne_bytes(),
        )
        .unwrap();

    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            client,
            b"hello world",
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();

    let mut buf = [0u8; 5];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            accepted,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out.bytes, 5);
    assert_eq!(&buf, b"hello");
    assert_eq!(out.extra_cmsgs.len(), 2);

    match &out.extra_cmsgs[0] {
        LinuxCmsg::Raw {
            level,
            cmsg_type,
            data,
        } => {
            assert_eq!(*level, 1);
            assert_eq!(*cmsg_type, 29);
            assert_eq!(data.len(), 16);
        }
        other => panic!("expected SO_TIMESTAMP cmsg first, got {other:?}"),
    }
    match &out.extra_cmsgs[1] {
        LinuxCmsg::Raw {
            level,
            cmsg_type,
            data,
        } => {
            assert_eq!(*level, 6);
            assert_eq!(*cmsg_type, 36);
            assert_eq!(i32::from_ne_bytes(data.as_slice().try_into().unwrap()), 6);
        }
        other => panic!("expected TCP_CM_INQ cmsg second, got {other:?}"),
    }

    for fd in [accepted, client, listener] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}
