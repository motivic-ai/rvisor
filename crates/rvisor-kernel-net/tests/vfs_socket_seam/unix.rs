use super::*;

// ===========================================================================
// 3. AF_UNIX socketpair, pathname/abstract bind/accept4, SCM_RIGHTS + SCM_CREDENTIALS
// ===========================================================================

#[test]
fn unix_socketpair_named_abstract_scm_rights_pin_accounting_and_credentials() {
    let sb = TestSandbox::new(103);
    let peer_fds = FdTable::with_default_limit(); // Second process's FdTable!

    // --- 3a. Named & abstract AF_UNIX server/client ---
    let abs_srv = sb
        .net
        .socket_with_creds(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_STREAM,
            0,
            PeerCredentials::new(100, 1000, 1000),
        )
        .unwrap();
    let abs_addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"rvisor-seam-svc").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, abs_srv, &abs_addr)
        .unwrap();
    sb.net
        .listen_with_creds(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            abs_srv,
            8,
            PeerCredentials::new(100, 1000, 1000),
        )
        .unwrap();

    let path_srv = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET,
            0,
        )
        .unwrap();
    sb.vfs.mkdir(&sb.thread, sb.fs_ctx, b"/run", 0o777).unwrap();
    let path_addr = LinuxSockAddr::Unix(UnixAddr::pathname(b"/run/rvisor-seam.sock").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, path_srv, &path_addr)
        .unwrap();
    assert_eq!(
        sb.net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, path_srv)
            .unwrap(),
        path_addr
    );
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, path_srv, 4)
        .unwrap();

    // Client connects from peer_fds to abstract server
    let abs_cli = sb
        .net
        .socket_with_creds(
            &sb.vfs,
            &sb.thread,
            &peer_fds,
            AF_UNIX as i32,
            SOCK_STREAM | SOCK_NONBLOCK,
            0,
            PeerCredentials::new(200, 2000, 2000),
        )
        .unwrap();
    sb.net
        .connect_with_creds(
            &sb.vfs,
            &sb.thread,
            &peer_fds,
            abs_cli,
            &abs_addr,
            PeerCredentials::new(200, 2000, 2000),
        )
        .unwrap();
    let (abs_acc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, abs_srv, SOCK_CLOEXEC)
        .unwrap();
    assert_eq!(sb.fds.get_fd_flags(abs_acc).unwrap(), FD_CLOEXEC);

    // Enable SO_PASSCRED on accepted server socket
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            abs_acc,
            SOL_SOCKET,
            16, // SO_PASSCRED
            &1i32.to_ne_bytes(),
        )
        .unwrap();

    // --- 3b. SCM_RIGHTS passing a real MemFs FileDescription across FdTables ---
    let secret_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &peer_fds,
            b"/secret.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o600,
        )
        .unwrap();
    sb.vfs
        .write(&sb.thread, &peer_fds, secret_fd, b"passed-via-scm-rights!")
        .unwrap();
    sb.vfs
        .lseek(&sb.thread, &peer_fds, secret_fd, SeekFrom::Start(0))
        .unwrap();

    // Capture raw FileDescription handle to inspect `pin_counts` at every step!
    let secret_handle = {
        let p = peer_fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), secret_fd)
            .unwrap();
        let h = p.handle();
        sb.vfs.unpin_file(&sb.thread, p);
        h
    };
    {
        let pin = sb.thread.pin();
        let counts = sb.vfs.file_table().pin_counts(&pin, secret_handle).unwrap();
        assert_eq!(counts.external_pins, 1);
        assert_eq!(counts.inflight_count, 0);
        assert!(!counts.dead);
    }

    let sender_creds = PeerCredentials::new(200, 2000, 2000);
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &peer_fds,
            abs_cli,
            b"take-fd",
            None,
            &SendMsgControl {
                rights_fds: vec![secret_fd as i32],
                creds: Some(sender_creds),
                ..Default::default()
            },
            MsgFlags::EMPTY,
            sender_creds,
        )
        .unwrap();

    // Immediately after sendmsg: external=1, inflight=1!
    {
        let pin = sb.thread.pin();
        let counts = sb.vfs.file_table().pin_counts(&pin, secret_handle).unwrap();
        assert_eq!(counts.external_pins, 1);
        assert_eq!(counts.inflight_count, 1);
        assert!(!counts.dead);
    }

    // Sender closes its copy BEFORE receiver calls recvmsg!
    // FileDescription MUST remain alive via inflight_count=1 (external=0 -> GC candidate).
    sb.vfs.close(&sb.thread, &peer_fds, secret_fd).unwrap();
    {
        let pin = sb.thread.pin();
        let counts = sb.vfs.file_table().pin_counts(&pin, secret_handle).unwrap();
        assert_eq!(counts.external_pins, 0);
        assert_eq!(counts.inflight_count, 1);
        assert!(!counts.dead);
        assert!(counts.is_gc_candidate());
    }

    // Receiver calls recvmsg with MSG_CMSG_CLOEXEC into sb.fds!
    let mut rbuf = [0u8; 64];
    let recv_out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            abs_acc,
            &mut rbuf,
            MsgFlags::CMSG_CLOEXEC,
            8,
        )
        .unwrap();
    assert_eq!(&rbuf[..recv_out.bytes], b"take-fd");
    assert_eq!(recv_out.rights_fds.len(), 1);
    assert_eq!(recv_out.creds, Some(sender_creds));

    // Verify wire round-trip of received cmsgs
    let cmsgs = recv_out.to_cmsgs();
    let (wire_cmsg, trunc) = encode_cmsgs(&cmsgs, 128);
    assert!(!trunc);
    assert_eq!(decode_cmsgs(&wire_cmsg).unwrap(), cmsgs);

    let rx_fd = recv_out.rights_fds[0] as u32;
    assert_eq!(sb.fds.get_fd_flags(rx_fd).unwrap(), FD_CLOEXEC);

    // Pin counts atomically transferred: external=1, inflight=0!
    {
        let pin = sb.thread.pin();
        let counts = sb.vfs.file_table().pin_counts(&pin, secret_handle).unwrap();
        assert_eq!(counts.external_pins, 1);
        assert_eq!(counts.inflight_count, 0);
        assert!(!counts.dead);
    }

    // Receiver reads exact bytes from the passed FileDescription!
    let n = sb.vfs.read(&sb.thread, &sb.fds, rx_fd, &mut rbuf).unwrap();
    assert_eq!(&rbuf[..n], b"passed-via-scm-rights!");

    // Receiver closes rx_fd -> FileDescription reaches 0 refs and is cleanly released!
    sb.vfs.close(&sb.thread, &sb.fds, rx_fd).unwrap();
    {
        let pin = sb.thread.pin();
        assert!(
            sb.vfs
                .file_table()
                .pin_counts(&pin, secret_handle)
                .is_none()
        );
    }

    // --- 3c. socketpair + unread SCM_RIGHTS dropped on socket close (ZERO leak!) ---
    let (sp_a, sp_b) = sb
        .net
        .socketpair(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_STREAM | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
    let temp_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &sb.fds,
            b"/ephemeral.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    let temp_handle = {
        let p = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), temp_fd)
            .unwrap();
        let h = p.handle();
        sb.vfs.unpin_file(&sb.thread, p);
        h
    };
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sp_a,
            b"unread",
            None,
            &SendMsgControl {
                rights_fds: vec![temp_fd as i32],
                creds: None,
                ..Default::default()
            },
            MsgFlags::EMPTY,
            PeerCredentials::default(),
        )
        .unwrap();
    // Close sender's copy of temp_fd -> only held in-flight in sp_b's recv_queue!
    sb.vfs.close(&sb.thread, &sb.fds, temp_fd).unwrap();
    {
        let pin = sb.thread.pin();
        let c = sb.vfs.file_table().pin_counts(&pin, temp_handle).unwrap();
        assert_eq!(c.external_pins, 0);
        assert_eq!(c.inflight_count, 1);
    }
    // Close sp_b WITHOUT reading -> FileOps::release MUST release temp_handle!
    sb.vfs.close(&sb.thread, &sb.fds, sp_b).unwrap();
    {
        let pin = sb.thread.pin();
        assert!(sb.vfs.file_table().pin_counts(&pin, temp_handle).is_none());
    }

    // --- 3d. Passing an AF_UNIX socket FD via SCM_RIGHTS + MSG_CTRUNC zero-leak check ---
    let (carrier_a, carrier_b) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let (inner_a, inner_b) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let trunc_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &sb.fds,
            b"/truncated.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    let trunc_handle = {
        let p = sb
            .fds
            .get_and_pin(&sb.thread, sb.vfs.file_table(), trunc_fd)
            .unwrap();
        let h = p.handle();
        sb.vfs.unpin_file(&sb.thread, p);
        h
    };
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            carrier_a,
            b"two-fds",
            None,
            &SendMsgControl {
                rights_fds: vec![inner_b as i32, trunc_fd as i32],
                creds: None,
                ..Default::default()
            },
            MsgFlags::EMPTY,
            PeerCredentials::default(),
        )
        .unwrap();
    // Close sender's original copies before recvmsg!
    sb.vfs.close(&sb.thread, &sb.fds, inner_b).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, trunc_fd).unwrap();

    // Receive with max_rights = 1: receives inner_b, truncates trunc_fd with MSG_CTRUNC & releases it!
    let rx_trunc = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            carrier_b,
            &mut rbuf,
            MsgFlags::EMPTY,
            1,
        )
        .unwrap();
    assert_eq!(&rbuf[..rx_trunc.bytes], b"two-fds");
    assert!(rx_trunc.flags.contains(MsgFlags::CTRUNC));
    assert_eq!(rx_trunc.rights_fds.len(), 1);
    {
        let pin = sb.thread.pin();
        assert!(sb.vfs.file_table().pin_counts(&pin, trunc_handle).is_none());
    }
    let rx_inner_b = rx_trunc.rights_fds[0] as u32;
    sb.vfs
        .write(&sb.thread, &sb.fds, inner_a, b"across-passed-unix")
        .unwrap();
    let n = sb
        .vfs
        .read(&sb.thread, &sb.fds, rx_inner_b, &mut rbuf)
        .unwrap();
    assert_eq!(&rbuf[..n], b"across-passed-unix");

    sb.vfs.close(&sb.thread, &sb.fds, rx_inner_b).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, inner_a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, carrier_a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, carrier_b).unwrap();

    // Close all remaining Unix sockets cleanly
    sb.vfs.close(&sb.thread, &sb.fds, sp_a).unwrap();
    sb.vfs.close(&sb.thread, &peer_fds, abs_cli).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, abs_acc).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, abs_srv).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, path_srv).unwrap();
    assert_eq!(sb.net.unix().live_count(), 0);
}

// ===========================================================================
// 8. Conformance Wave 1 Regressions (Phase 2 Step 8)
// ===========================================================================

#[test]
fn wave1_unix_pf_unix_protocol_and_sock_raw_coercion() {
    use rvisor_kernel_net::abi::SOCK_RAW;

    let sb = TestSandbox::new(801);

    // AF_UNIX accepts protocol == PF_UNIX (1).
    let s1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 1)
        .unwrap();
    let (a, b) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 1)
        .unwrap();

    // AF_UNIX SOCK_RAW silently coerces to SOCK_DGRAM.
    let raw_s = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_RAW, 0)
        .unwrap();
    let mut opt = [0u8; 4];
    let n = sb
        .net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, raw_s, SOL_SOCKET, 3, &mut opt)
        .unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(opt), SOCK_DGRAM);

    let (ra, rb) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_RAW, 0)
        .unwrap();
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                ra,
                b"hi",
                MsgFlags::EMPTY,
                None
            )
            .unwrap(),
        2
    );
    let mut buf = [0u8; 8];
    let (rn, _, _) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, rb, &mut buf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&buf[..rn], b"hi");

    for fd in [s1, a, b, raw_s, ra, rb] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave1_unix_pathname_bind_creates_vfs_socket_node() {
    let sb = TestSandbox::new(802);
    sb.vfs.mkdir(&sb.thread, sb.fs_ctx, b"/tmp", 0o777).unwrap();

    let s1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();

    // Missing parent directory returns ENOENT.
    let missing = LinuxSockAddr::Unix(UnixAddr::Pathname(b"/no_such_dir/s.sock".to_vec()));
    assert_eq!(
        sb.net.bind(&sb.vfs, &sb.thread, &sb.fds, s1, &missing),
        Err(Errno::ENOENT)
    );

    // Valid pathname creates an S_IFSOCK VFS entry visible to stat() and unlink().
    let path = b"/tmp/wave1.sock";
    let addr = LinuxSockAddr::Unix(UnixAddr::Pathname(path.to_vec()));
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, s1, &addr)
        .unwrap();
    let st = sb.vfs.stat(&sb.thread, sb.fs_ctx, path).unwrap();
    assert_eq!(st.mode & S_IFMT, S_IFSOCK);

    // Duplicate bind returns EADDRINUSE; after unlink(), rebinding succeeds.
    let s2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    assert_eq!(
        sb.net.bind(&sb.vfs, &sb.thread, &sb.fds, s2, &addr),
        Err(Errno::EADDRINUSE)
    );
    sb.vfs.unlink(&sb.thread, sb.fs_ctx, path).unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, s2, &addr)
        .unwrap();
    sb.vfs.unlink(&sb.thread, sb.fs_ctx, path).unwrap();

    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s2).unwrap();
}

#[test]
fn wave1_unix_seqpacket_no_eor_and_non_sol_socket_eopnotsupp() {
    let sb = TestSandbox::new(803);
    let (a, b) = sb
        .net
        .socketpair(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET,
            0,
        )
        .unwrap();

    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            a,
            b"abc",
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    let mut buf = [0u8; 16];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            b,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out.bytes, 3);
    assert!(!out.flags.contains(MsgFlags::EOR));
    assert_eq!(out.flags, MsgFlags::EMPTY);

    // Non-SOL_SOCKET options (e.g. SOL_PACKET = 263) on AF_UNIX return EOPNOTSUPP.
    let mut opt = [0u8; 4];
    assert_eq!(
        sb.net
            .getsockopt(&sb.vfs, &sb.thread, &sb.fds, a, 263, 3, &mut opt),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, a, 263, 16, &opt),
        Err(Errno::EOPNOTSUPP)
    );

    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
}

#[test]
fn wave1_unix_shutdown_readiness_tiocoutq_and_dgram_sndbuf() {
    use rvisor_kernel_net::sockabi::TIOCOUTQ;

    let sb = TestSandbox::new(804);

    // Stream SHUT_RD sets POLLRDHUP locally; SHUT_RDWR sets POLLHUP on peer.
    let (sa, sb_fd) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, sa, ShutdownHow::Read)
        .unwrap();
    let ev_a = sb.vfs.poll_readiness(&sb.thread, &sb.fds, sa).unwrap();
    assert!(ev_a.contains(PollEvents::RDHUP));
    assert!(ev_a.contains(PollEvents::IN));

    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, sa, ShutdownHow::Both)
        .unwrap();
    let ev_b = sb.vfs.poll_readiness(&sb.thread, &sb.fds, sb_fd).unwrap();
    assert!(ev_b.contains(PollEvents::HUP));
    assert!(ev_b.contains(PollEvents::RDHUP));

    // TIOCOUTQ reports peer's queued bytes.
    let (ta, tb) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    assert_eq!(
        sb.vfs.ioctl(&sb.thread, &sb.fds, ta, TIOCOUTQ, 0).unwrap(),
        0
    );
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ta,
            b"hello",
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.ioctl(&sb.thread, &sb.fds, ta, TIOCOUTQ, 0).unwrap(),
        5
    );

    // DGRAM: increasing SO_SNDBUF unblocks writes; POLLOUT after SHUT_WR is capacity-based.
    let (da, db) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let small: i32 = 16_384;
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            da,
            SOL_SOCKET,
            7,
            &small.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            db,
            SOL_SOCKET,
            8,
            &small.to_ne_bytes(),
        )
        .unwrap();
    let chunk = vec![0x42u8; 4096];
    let mut sent = 0;
    loop {
        match sb.net.sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            da,
            &chunk,
            MsgFlags::DONTWAIT,
            None,
        ) {
            Ok(_) => sent += 1,
            Err(Errno::EAGAIN) => break,
            Err(e) => panic!("unexpected sendto error: {e:?}"),
        }
        assert!(sent < 1024);
    }

    let bigger: i32 = 65_536;
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            da,
            SOL_SOCKET,
            7,
            &bigger.to_ne_bytes(),
        )
        .unwrap();
    assert!(
        sb.vfs
            .poll_readiness(&sb.thread, &sb.fds, da)
            .unwrap()
            .contains(PollEvents::OUT)
    );
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                da,
                &chunk,
                MsgFlags::DONTWAIT,
                None
            )
            .unwrap(),
        chunk.len()
    );

    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, da, ShutdownHow::Write)
        .unwrap();
    let mut drain = vec![0u8; 4096];
    while sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            db,
            &mut drain,
            MsgFlags::DONTWAIT,
        )
        .is_ok()
    {}
    let ev_da = sb.vfs.poll_readiness(&sb.thread, &sb.fds, da).unwrap();
    assert!(ev_da.contains(PollEvents::OUT));

    for fd in [sa, sb_fd, ta, tb, da, db] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave1_unix_unlinked_pathname_connect_sendto_and_rebind_einval() {
    let sb = TestSandbox::new(806);
    sb.vfs.mkdir(&sb.thread, sb.fs_ctx, b"/tmp", 0o777).unwrap();

    // 1. Stream pathname socket: unlink -> connect returns ENOENT; replace with unbound
    //    S_IFSOCK -> ECONNREFUSED; replace with regular file -> ECONNREFUSED; rebind -> connects
    //    to new listener.
    let stream_path = b"/tmp/unlink-stream.sock";
    let stream_addr = LinuxSockAddr::Unix(UnixAddr::Pathname(stream_path.to_vec()));

    let srv1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv1, &stream_addr)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, srv1, 4)
        .unwrap();

    // Unlink while srv1 is still open and listening.
    sb.vfs.unlink(&sb.thread, sb.fs_ctx, stream_path).unwrap();

    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    assert_eq!(
        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &stream_addr),
        Err(Errno::ENOENT)
    );

    // Unbound S_IFSOCK at the same path (different inode) returns ECONNREFUSED.
    sb.vfs
        .mknod(&sb.thread, sb.fs_ctx, stream_path, S_IFSOCK | 0o777, 0)
        .unwrap();
    assert_eq!(
        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &stream_addr),
        Err(Errno::ECONNREFUSED)
    );
    sb.vfs.unlink(&sb.thread, sb.fs_ctx, stream_path).unwrap();

    // Regular file at the same path returns ECONNREFUSED.
    let reg = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &sb.fds,
            stream_path,
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, reg).unwrap();
    assert_eq!(
        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &stream_addr),
        Err(Errno::ECONNREFUSED)
    );
    sb.vfs.unlink(&sb.thread, sb.fs_ctx, stream_path).unwrap();

    // Re-binding the same path to a new listener succeeds and connect reaches srv2.
    let srv2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv2, &stream_addr)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, srv2, 4)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &stream_addr)
        .unwrap();
    let (acc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, srv2, 0)
        .unwrap();
    assert_eq!(
        sb.net.accept4(&sb.vfs, &sb.thread, &sb.fds, srv1, 0),
        Err(Errno::EAGAIN)
    );

    // 2. DGRAM pathname socket: unlink -> sendto returns ENOENT; re-binding reaches new receiver.
    let dgram_path = b"/tmp/unlink-dgram.sock";
    let dgram_addr = LinuxSockAddr::Unix(UnixAddr::Pathname(dgram_path.to_vec()));
    let d_srv1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, d_srv1, &dgram_addr)
        .unwrap();
    sb.vfs.unlink(&sb.thread, sb.fs_ctx, dgram_path).unwrap();

    let d_cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    assert_eq!(
        sb.net.sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            d_cli,
            b"ping",
            MsgFlags::EMPTY,
            Some(&dgram_addr),
        ),
        Err(Errno::ENOENT)
    );
    let d_srv2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, d_srv2, &dgram_addr)
        .unwrap();
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                d_cli,
                b"pong",
                MsgFlags::EMPTY,
                Some(&dgram_addr),
            )
            .unwrap(),
        4
    );
    let mut rbuf = [0u8; 16];
    let (n, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            d_srv2,
            &mut rbuf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&rbuf[..n], b"pong");

    // 3. Re-binding an already-bound socket returns EINVAL (never EADDRINUSE) and does not
    //    create a VFS node on a new path.
    assert_eq!(
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, srv2, &stream_addr),
        Err(Errno::EINVAL)
    );
    let unused_path = b"/tmp/should-not-exist.sock";
    let unused_addr = LinuxSockAddr::Unix(UnixAddr::Pathname(unused_path.to_vec()));
    assert_eq!(
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, srv2, &unused_addr),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.vfs.stat(&sb.thread, sb.fs_ctx, unused_path),
        Err(Errno::ENOENT)
    );

    for fd in [srv1, srv2, cli, acc, d_srv1, d_srv2, d_cli] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

// ===========================================================================
// 11. Wave 2 Conformance Regression Tests
// ===========================================================================

#[test]
fn wave2_unix_stream_sndbuf_seqpacket_sendto_shutdown_and_creds() {
    const SO_SNDBUF: i32 = 7;
    const SO_PEERCRED: i32 = 17;
    let sb = TestSandbox::new(9201);

    // 1. SOCK_STREAM SO_SNDBUF overflow & unblock when increased.
    let (s0, s1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let small: i32 = 4096;
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s0,
            SOL_SOCKET,
            SO_SNDBUF,
            &small.to_le_bytes(),
        )
        .unwrap();
    let mut sndbuf_bytes = [0u8; 4];
    sb.net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s0,
            SOL_SOCKET,
            SO_SNDBUF,
            &mut sndbuf_bytes,
        )
        .unwrap();
    let effective_sndbuf = i32::from_le_bytes(sndbuf_bytes) as usize;
    let chunk = vec![0x42u8; effective_sndbuf];
    let n = sb
        .net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s0,
            &chunk,
            MsgFlags::DONTWAIT,
            None,
        )
        .unwrap();
    assert_eq!(n, effective_sndbuf);
    assert_eq!(
        sb.net.sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s0,
            b"x",
            MsgFlags::DONTWAIT,
            None,
        ),
        Err(Errno::EAGAIN)
    );
    let bigger: i32 = (effective_sndbuf * 2) as i32;
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s0,
            SOL_SOCKET,
            SO_SNDBUF,
            &bigger.to_le_bytes(),
        )
        .unwrap();
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                s0,
                b"unblocked",
                MsgFlags::DONTWAIT,
                None,
            )
            .unwrap(),
        9
    );

    // 2. AF_UNIX SHUT_RD drains already-queued data before returning EOF.
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, s1, ShutdownHow::Read)
        .unwrap();
    let mut drained = vec![0u8; effective_sndbuf + 16];
    let (dn, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1,
            &mut drained,
            MsgFlags::DONTWAIT,
        )
        .unwrap();
    assert_eq!(dn, effective_sndbuf + 9);
    let (eof_n, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1,
            &mut drained,
            MsgFlags::DONTWAIT,
        )
        .unwrap();
    assert_eq!(eof_n, 0);

    // 3. SOCK_SEQPACKET connected sendto ignores destination address.
    let (q0, q1) = sb
        .net
        .socketpair(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET,
            0,
        )
        .unwrap();
    let ignored_dest = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"ignored-seq").unwrap());
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                q0,
                b"seq-ok",
                MsgFlags::EMPTY,
                Some(&ignored_dest),
            )
            .unwrap(),
        6
    );
    let mut qbuf = [0u8; 16];
    let (qn, _, _) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, q1, &mut qbuf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&qbuf[..qn], b"seq-ok");

    // 4. SOCK_DGRAM SHUT_RD on peer causes EPIPE on send.
    let (d0, d1) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, d1, ShutdownHow::Read)
        .unwrap();
    assert_eq!(
        sb.net.sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            d0,
            b"fail",
            MsgFlags::EMPTY,
            None,
        ),
        Err(Errno::EPIPE)
    );

    // 5. SO_PEERCRED on listening AF_UNIX socket returns creator credentials.
    let lst = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let laddr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"wave2-peercred-listen").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, lst, &laddr)
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, lst, 4).unwrap();
    let mut cred_buf = [0u8; 12];
    let clen = sb
        .net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            lst,
            SOL_SOCKET,
            SO_PEERCRED,
            &mut cred_buf,
        )
        .unwrap();
    assert_eq!(clen, 12);

    // 6. SCM_CREDENTIALS validation rejects negative PID with ESRCH.
    let bad_ctrl = SendMsgControl {
        rights_fds: Vec::new(),
        creds: Some(PeerCredentials::new(-1, 0, 0)),
        ..Default::default()
    };
    assert_eq!(
        sb.net.sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            q0,
            b"bad-cred",
            None,
            &bad_ctrl,
            MsgFlags::EMPTY,
            PeerCredentials::new(100, 0, 0),
        ),
        Err(Errno::ESRCH)
    );

    for fd in [s0, s1, q0, q1, d0, d1, lst] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave4_unix_seqpacket_full_shutdown_pollout_and_neg_timeout() {
    let sb = TestSandbox::new(823);

    // 1. AF_UNIX SOCK_SEQPACKET: shutdown(SHUT_RDWR) must report POLLIN | POLLOUT | POLLHUP | POLLRDHUP.
    let (a, b) = sb
        .net
        .socketpair(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET,
            0,
        )
        .unwrap();
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, a, ShutdownHow::Both)
        .unwrap();
    let revents = sb.vfs.poll_readiness(&sb.thread, &sb.fds, a).unwrap();
    assert!(
        revents.contains(PollEvents::IN | PollEvents::OUT | PollEvents::HUP | PollEvents::RDHUP),
        "expected IN|OUT|HUP|RDHUP on SEQPACKET SHUT_RDWR, got {revents:?}"
    );

    // 2. SO_RCVTIMEO / SO_SNDTIMEO with negative tv_sec stores 1 us (immediate expiry), not (0, 0).
    let mut neg_tv = [0u8; 16];
    neg_tv[..8].copy_from_slice(&(-1i64).to_ne_bytes());
    neg_tv[8..16].copy_from_slice(&0i64.to_ne_bytes());
    for opt in [20, 21] {
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, a, SOL_SOCKET, opt, &neg_tv)
            .unwrap();
        let mut out = [0u8; 16];
        let n = sb
            .net
            .getsockopt(&sb.vfs, &sb.thread, &sb.fds, a, SOL_SOCKET, opt, &mut out)
            .unwrap();
        assert_eq!(n, 16);
        let tv_sec = i64::from_ne_bytes(out[..8].try_into().unwrap());
        let tv_usec = i64::from_ne_bytes(out[8..16].try_into().unwrap());
        assert_eq!((tv_sec, tv_usec), (0, 1));
    }

    // 3. SO_RCVLOWAT (18): default 1, positive preserved, 0 -> 1, negative -> i32::MAX.
    let mut out4 = [0u8; 4];
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, a, SOL_SOCKET, 18, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 1);
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            a,
            SOL_SOCKET,
            18,
            &100i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, a, SOL_SOCKET, 18, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 100);
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            a,
            SOL_SOCKET,
            18,
            &0i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, a, SOL_SOCKET, 18, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 1);
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            a,
            SOL_SOCKET,
            18,
            &(-5i32).to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, a, SOL_SOCKET, 18, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), i32::MAX);

    sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
}
