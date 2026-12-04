use super::*;

// ---------------------------------------------------------------------------
// Listening abstract AF_UNIX socket snapshot & restore through VfsSnapshot
// ---------------------------------------------------------------------------

pub(super) fn new_restored_net_sandbox(
    seq: u64,
) -> (
    Arc<QuiescenceDomain>,
    Arc<Vfs>,
    RegisteredThread,
    Arc<NetSubsystem>,
) {
    ensure_test_host();
    let domain = QuiescenceDomain::new();
    let thread = domain.register();
    let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
    let net = NetSubsystem::new_default(JobId::new(1, seq));
    net.register_with_vfs(&vfs);
    (domain, vfs, thread, net)
}

#[test]
fn unix_listening_abstract_seqpacket_snapshot_restore() {
    let sb = TestSandbox::new(701);
    let creator_creds = PeerCredentials {
        pid: 10,
        uid: 500,
        gid: 501,
    };
    let listen_creds = PeerCredentials {
        pid: 1,
        uid: 1000,
        gid: 1001,
    };
    let listener = sb
        .net
        .socket_with_creds(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC,
            0,
            creator_creds,
        )
        .unwrap();
    // Abstract name with embedded NUL bytes.
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"cuda\0uvmfd\0ns1-1").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
    // SO_SNDBUF = 7, SO_RCVBUF = 8, SO_PASSCRED = 16, SO_RCVTIMEO = 20
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            7,
            &32_768i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            8,
            &65_536i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            16,
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    let mut rcvtimeo = [0u8; 16];
    rcvtimeo[0..8].copy_from_slice(&3i64.to_ne_bytes());
    rcvtimeo[8..16].copy_from_slice(&500_000i64.to_ne_bytes());
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, listener, SOL_SOCKET, 20, &rcvtimeo,
        )
        .unwrap();
    sb.net
        .listen_with_creds(&sb.vfs, &sb.thread, &sb.fds, listener, 8, listen_creds)
        .unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds)],
    )
    .unwrap();
    let wire = snap.encode();
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&wire).unwrap();
    assert_eq!(snap, decoded);

    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(702);
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    assert_eq!(held_lock_count(), 0);
    let fds2 = &restored.fd_tables[&1];

    assert_eq!(fds2.get_fd_flags(listener).unwrap(), FD_CLOEXEC);
    let lpin = fds2
        .get_and_pin(&thread2, vfs2.file_table(), listener)
        .unwrap();
    {
        let pin = thread2.pin();
        assert!(
            vfs2.file_table()
                .status_flags(&pin, lpin.handle())
                .unwrap()
                .contains(OpenFlags::NONBLOCK)
        );
    }
    vfs2.unpin_file(&thread2, lpin);
    assert_eq!(
        net2.getsockname(&vfs2, &thread2, fds2, listener).unwrap(),
        addr
    );

    let mut opt_buf = [0u8; 16];
    // SO_SNDBUF = 7 (Linux doubles requested value)
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 7, &mut opt_buf)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 65_536);
    // SO_RCVBUF = 8
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 8, &mut opt_buf)
        .unwrap();
    assert_eq!(
        i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()),
        131_072
    );
    // SO_ACCEPTCONN = 30
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            30,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 1);
    // SO_PASSCRED = 16
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            16,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 1);
    // SO_RCVTIMEO = 20
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            20,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(&opt_buf[..n], &rcvtimeo);

    // Connect a new SOCK_SEQPACKET client inside the restored namespace and exchange packets.
    let client = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.connect(&vfs2, &thread2, fds2, client, &addr).unwrap();
    let (accepted, _) = net2.accept4(&vfs2, &thread2, fds2, listener, 0).unwrap();

    // Accepted socket inherits SO_PASSCRED = 1 from the restored listener.
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            accepted,
            SOL_SOCKET,
            16,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 1);

    // Verify SO_PEERCRED = 17 on client reflects the restored listener credentials (not creator_creds).
    let mut cred_buf = [0u8; 12];
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, client, SOL_SOCKET, 17, &mut cred_buf)
        .unwrap();
    assert_eq!(n, 12);
    assert_eq!(
        PeerCredentials::from_le_bytes(&cred_buf).unwrap(),
        listen_creds
    );

    net2.sendto(
        &vfs2,
        &thread2,
        fds2,
        client,
        b"ping-1",
        MsgFlags::EMPTY,
        None,
    )
    .unwrap();
    net2.sendto(
        &vfs2,
        &thread2,
        fds2,
        client,
        b"ping-2",
        MsgFlags::EMPTY,
        None,
    )
    .unwrap();
    let mut buf = [0u8; 32];
    let r1 = net2
        .recvmsg(
            &vfs2,
            &thread2,
            fds2,
            accepted,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"ping-1");
    let r2 = net2
        .recvmsg(
            &vfs2,
            &thread2,
            fds2,
            accepted,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r2.bytes], b"ping-2");

    net2.sendto(
        &vfs2,
        &thread2,
        fds2,
        accepted,
        b"pong",
        MsgFlags::EMPTY,
        None,
    )
    .unwrap();
    let r3 = net2
        .recvmsg(&vfs2, &thread2, fds2, client, &mut buf, MsgFlags::EMPTY, 0)
        .unwrap();
    assert_eq!(&buf[..r3.bytes], b"pong");

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);
    assert_eq!(net2.unix().live_count(), 0);
}

#[test]
fn unix_listening_abstract_stream_snapshot_restore() {
    let sb = TestSandbox::new(703);
    let listen_creds = PeerCredentials {
        pid: 42,
        uid: 2000,
        gid: 2001,
    };
    let listener = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    // Max-length 107-byte abstract name (UNIX_PATH_MAX - 1) with an embedded NUL.
    let mut max_name = vec![b'a'; 107];
    max_name[50] = 0;
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(&max_name).unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
    sb.net
        .listen_with_creds(&sb.vfs, &sb.thread, &sb.fds, listener, 2, listen_creds)
        .unwrap();

    // Also test an autobound abstract listener in the same snapshot.
    let auto_listener = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            auto_listener,
            &LinuxSockAddr::Unix(UnixAddr::Unbound),
        )
        .unwrap();
    let auto_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, auto_listener)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, auto_listener, 1)
        .unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds)],
    )
    .unwrap();
    match &snap.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { data, .. } => {
            assert_eq!(&data[..4], b"UXL1");
            assert_eq!(data.len(), 92 + max_name.len());
        }
        other => panic!("expected Opaque target, got {other:?}"),
    }
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&snap.encode()).unwrap();

    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(704);
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    let fds2 = &restored.fd_tables[&1];

    // Verify restored backlog == 2: two connects queue, third returns EAGAIN.
    let cl1 = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let cl2 = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let cl3 = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    net2.connect(&vfs2, &thread2, fds2, cl1, &addr).unwrap();
    net2.connect(&vfs2, &thread2, fds2, cl2, &addr).unwrap();
    assert_eq!(
        net2.connect(&vfs2, &thread2, fds2, cl3, &addr),
        Err(Errno::EAGAIN)
    );

    let (accepted, _) = net2.accept4(&vfs2, &thread2, fds2, listener, 0).unwrap();
    let mut cred_buf = [0u8; 12];
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, cl1, SOL_SOCKET, 17, &mut cred_buf)
        .unwrap();
    assert_eq!(n, 12);
    assert_eq!(
        PeerCredentials::from_le_bytes(&cred_buf).unwrap(),
        listen_creds
    );

    net2.sendto(
        &vfs2,
        &thread2,
        fds2,
        cl1,
        b"hello-stream",
        MsgFlags::EMPTY,
        None,
    )
    .unwrap();
    let mut buf = [0u8; 32];
    let n = vfs2.read(&thread2, fds2, accepted, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"hello-stream");

    // Verify the restored autobound listener accepts connections under its exact name.
    assert_eq!(
        net2.getsockname(&vfs2, &thread2, fds2, auto_listener)
            .unwrap(),
        auto_addr
    );
    let auto_cl = net2
        .socket(&vfs2, &thread2, fds2, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    net2.connect(&vfs2, &thread2, fds2, auto_cl, &auto_addr)
        .unwrap();
    let (_auto_acc, _) = net2
        .accept4(&vfs2, &thread2, fds2, auto_listener, 0)
        .unwrap();

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);
    assert_eq!(net2.unix().live_count(), 0);
}

#[test]
fn unix_listening_abstract_shared_across_fd_tables() {
    let sb = TestSandbox::new(705);

    let listener = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET | SOCK_NONBLOCK,
            0,
        )
        .unwrap();
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"shared-listener").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
        .unwrap();

    // Dup inside the SAME process (fd 12) and share with a forked child FdTable (fd 15).
    sb.vfs.dup2(&sb.thread, &sb.fds, listener, 12).unwrap();
    let fds_child = sb.vfs.clone_fd_table(&sb.thread, &sb.fds).unwrap();
    sb.vfs.dup2(&sb.thread, &fds_child, listener, 15).unwrap();
    fds_child.set_fd_flags(15, FD_CLOEXEC).unwrap();
    sb.vfs.close(&sb.thread, &fds_child, listener).unwrap();
    sb.vfs.close(&sb.thread, &fds_child, 12).unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds), (2, &fds_child)],
    )
    .unwrap();
    assert_eq!(snap.open_files.len(), 1);
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&snap.encode()).unwrap();

    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(706);
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    assert_eq!(net2.unix().live_count(), 1);

    let p2 = &restored.fd_tables[&1];
    let c2 = &restored.fd_tables[&2];
    assert_eq!(p2.get_fd_flags(listener).unwrap(), 0);
    assert_eq!(p2.get_fd_flags(12).unwrap(), 0);
    assert_eq!(c2.get_fd_flags(15).unwrap(), FD_CLOEXEC);

    // Mutating SO_PASSCRED on parent fd must appear on dup'd parent fd 12 and child fd 15.
    net2.setsockopt(
        &vfs2,
        &thread2,
        p2,
        listener,
        SOL_SOCKET,
        16,
        &1i32.to_ne_bytes(),
    )
    .unwrap();
    let mut opt_buf = [0u8; 4];
    for (tbl, fd) in [(p2, 12), (c2, 15)] {
        let n = net2
            .getsockopt(&vfs2, &thread2, tbl, fd, SOL_SOCKET, 16, &mut opt_buf)
            .unwrap();
        assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 1);
    }

    // Connect two clients and accept through parent dup fd 12 and child fd 15.
    let cl1 = net2
        .socket(&vfs2, &thread2, p2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    let cl2 = net2
        .socket(&vfs2, &thread2, p2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.connect(&vfs2, &thread2, p2, cl1, &addr).unwrap();
    net2.connect(&vfs2, &thread2, p2, cl2, &addr).unwrap();

    let (a1, _) = net2.accept4(&vfs2, &thread2, p2, 12, 0).unwrap();
    let (a2, _) = net2.accept4(&vfs2, &thread2, c2, 15, 0).unwrap();
    assert_ne!(a1, listener);

    // Closing both parent fds keeps the shared listener alive via child's fd 15.
    vfs2.close(&thread2, p2, listener).unwrap();
    vfs2.close(&thread2, p2, 12).unwrap();
    let cl3 = net2
        .socket(&vfs2, &thread2, p2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.connect(&vfs2, &thread2, p2, cl3, &addr).unwrap();
    let (a3, _) = net2.accept4(&vfs2, &thread2, c2, 15, 0).unwrap();

    for fd in [a1, cl1, cl2, cl3] {
        vfs2.close(&thread2, p2, fd).unwrap();
    }
    for fd in [a2, a3, 15] {
        vfs2.close(&thread2, c2, fd).unwrap();
    }
    assert_eq!(net2.unix().live_count(), 0);
    let rebind = net2
        .socket(&vfs2, &thread2, p2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.bind(&vfs2, &thread2, p2, rebind, &addr).unwrap();
    vfs2.close(&thread2, p2, rebind).unwrap();
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);
    assert_eq!(net2.unix().live_count(), 0);

    // Reverse close order: close child fd 15 first, then parent fd `listener`, then parent dup fd 12.
    let (_d3, vfs3, thread3, net3) = new_restored_net_sandbox(707);
    let restored3 = decoded.restore(&vfs3, &thread3).unwrap();
    assert_eq!(net3.unix().live_count(), 1);
    let p3 = &restored3.fd_tables[&1];
    let c3 = &restored3.fd_tables[&2];

    vfs3.close(&thread3, c3, 15).unwrap();
    assert_eq!(net3.unix().live_count(), 1);
    let r_cl1 = net3
        .socket(&vfs3, &thread3, p3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.connect(&vfs3, &thread3, p3, r_cl1, &addr).unwrap();
    let (r_a1, _) = net3.accept4(&vfs3, &thread3, p3, listener, 0).unwrap();
    vfs3.close(&thread3, p3, r_a1).unwrap();
    vfs3.close(&thread3, p3, r_cl1).unwrap();

    vfs3.close(&thread3, p3, listener).unwrap();
    assert_eq!(net3.unix().live_count(), 1);
    let r_cl2 = net3
        .socket(&vfs3, &thread3, p3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.connect(&vfs3, &thread3, p3, r_cl2, &addr).unwrap();
    let (r_a2, _) = net3.accept4(&vfs3, &thread3, p3, 12, 0).unwrap();

    for fd in [r_a2, r_cl2, 12] {
        vfs3.close(&thread3, p3, fd).unwrap();
    }
    assert_eq!(net3.unix().live_count(), 0);
    let rebind3 = net3
        .socket(&vfs3, &thread3, p3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.bind(&vfs3, &thread3, p3, rebind3, &addr).unwrap();
    vfs3.close(&thread3, p3, rebind3).unwrap();
    vfs3.unpin_fs_context(&thread3, restored3.fs_contexts[&1]);
    assert_eq!(net3.unix().live_count(), 0);
    sb.vfs.close_all_fds(&sb.thread, &fds_child);
}

#[test]
fn unix_listening_abstract_all_sol_socket_options_round_trip() {
    let sb = TestSandbox::new(725);
    let listener = sb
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
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"all-sol-opts").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();

    // Set every settable SOL_SOCKET option to a non-default value.
    // Booleans: SO_REUSEADDR(2), SO_BROADCAST(6), SO_KEEPALIVE(9), SO_NO_CHECK(11),
    // SO_REUSEPORT(15), SO_PASSCRED(16), SO_TIMESTAMP(29).
    for optname in [2, 6, 9, 11, 15, 16, 29] {
        sb.net
            .setsockopt(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                listener,
                SOL_SOCKET,
                optname,
                &1i32.to_ne_bytes(),
            )
            .unwrap();
    }
    // SO_ATTACH_FILTER(26) sets `has_bpf_filter = true` (16-byte struct sock_fprog, len > 0).
    let mut fprog = [0u8; 16];
    fprog[0..2].copy_from_slice(&1u16.to_ne_bytes());
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, listener, SOL_SOCKET, 26, &fprog,
        )
        .unwrap();
    // SO_SNDBUF(7) and SO_RCVBUF(8) double requested values and set `sndbuf_locked`/`rcvbuf_locked`.
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            7,
            &32_768i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            8,
            &49_152i32.to_ne_bytes(),
        )
        .unwrap();
    // SO_LINGER(13): { l_onoff: 1, l_linger: 17 }.
    let mut linger_val = [0u8; 8];
    linger_val[0..4].copy_from_slice(&1i32.to_ne_bytes());
    linger_val[4..8].copy_from_slice(&17i32.to_ne_bytes());
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            13,
            &linger_val,
        )
        .unwrap();
    // SO_RCVTIMEO(20): { tv_sec: 3, tv_usec: 500_000 }.
    let mut rcvtimeo = [0u8; 16];
    rcvtimeo[0..8].copy_from_slice(&3i64.to_ne_bytes());
    rcvtimeo[8..16].copy_from_slice(&500_000i64.to_ne_bytes());
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, listener, SOL_SOCKET, 20, &rcvtimeo,
        )
        .unwrap();
    // SO_SNDTIMEO(21): { tv_sec: 7, tv_usec: 250_000 }.
    let mut sndtimeo = [0u8; 16];
    sndtimeo[0..8].copy_from_slice(&7i64.to_ne_bytes());
    sndtimeo[8..16].copy_from_slice(&250_000i64.to_ne_bytes());
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, listener, SOL_SOCKET, 21, &sndtimeo,
        )
        .unwrap();
    // SO_RCVLOWAT(18): 128.
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            18,
            &128i32.to_ne_bytes(),
        )
        .unwrap();
    // SO_ERROR(4) is read-only for guests and unreachable non-zero on a listening Unix socket.
    assert_eq!(
        sb.net.setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            4,
            &1i32.to_ne_bytes(),
        ),
        Err(Errno::ENOPROTOOPT)
    );
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
        .unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds)],
    )
    .unwrap();
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&snap.encode()).unwrap();

    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(726);
    let restored = decoded.restore(&vfs2, &thread2).unwrap();
    let fds2 = &restored.fd_tables[&1];

    let mut opt_buf = [0u8; 16];
    for optname in [2, 6, 9, 11, 15, 16, 29] {
        let n = net2
            .getsockopt(
                &vfs2,
                &thread2,
                fds2,
                listener,
                SOL_SOCKET,
                optname,
                &mut opt_buf,
            )
            .unwrap();
        assert_eq!(
            i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()),
            1,
            "SOL_SOCKET optname {optname} did not round-trip"
        );
    }
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 7, &mut opt_buf)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 65_536);
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 8, &mut opt_buf)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 98_304);
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            13,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(&opt_buf[..n], &linger_val);
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            20,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(&opt_buf[..n], &rcvtimeo);
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            21,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(&opt_buf[..n], &sndtimeo);
    let n = net2
        .getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            18,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 128);
    let n = net2
        .getsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 4, &mut opt_buf)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 0);

    // Fields without a getsockopt getter (`has_bpf_filter`, `sndbuf_locked`, `rcvbuf_locked`):
    // verify directly on the restored endpoint options and via `SO_DETACH_FILTER`.
    let table_snap = net2.unix().snapshot();
    let restored_opts = table_snap
        .slots
        .iter()
        .find_map(|s| s.endpoint.as_ref().map(|ep| ep.options))
        .expect("restored Unix listener endpoint");
    assert!(restored_opts.has_bpf_filter);
    assert!(restored_opts.sndbuf_locked);
    assert!(restored_opts.rcvbuf_locked);
    assert_eq!(
        net2.getsockopt(
            &vfs2,
            &thread2,
            fds2,
            listener,
            SOL_SOCKET,
            26,
            &mut opt_buf,
        ),
        Err(Errno::ENOPROTOOPT)
    );
    net2.setsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 27, &[])
        .unwrap();
    assert_eq!(
        net2.setsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 27, &[]),
        Err(Errno::ENOENT)
    );

    // Field 17 (`last_error`): cover decode and encode at the codec level by patching the
    // trailing 4-byte `last_error` field in the UXL1 record to ECONNRESET (104), restoring,
    // re-capturing to verify encode, and reading `SO_ERROR` once (104) then again (0).
    let mut snap_with_err = snap.clone();
    let patched_data = match &mut snap_with_err.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { data, .. } => {
            let len = data.len();
            data[len - 4..len].copy_from_slice(&Errno::ECONNRESET.0.to_le_bytes());
            data.clone()
        }
        other => panic!("expected Opaque target, got {other:?}"),
    };
    let decoded_err = rvisor_kernel_fs::VfsSnapshot::decode(&snap_with_err.encode()).unwrap();
    let (_d3, vfs3, thread3, net3) = new_restored_net_sandbox(727);
    let restored3 = decoded_err.restore(&vfs3, &thread3).unwrap();
    let fds3 = &restored3.fd_tables[&1];
    let err_opts = net3
        .unix()
        .snapshot()
        .slots
        .iter()
        .find_map(|s| s.endpoint.as_ref().map(|ep| ep.options))
        .expect("restored Unix listener endpoint");
    assert_eq!(err_opts.last_error, Errno::ECONNRESET.0);
    let recapped = rvisor_kernel_fs::VfsSnapshot::capture(
        &vfs3,
        &thread3,
        &[(1, restored3.fs_contexts[&1])],
        &[(1, fds3)],
    )
    .unwrap();
    match &recapped.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { data, .. } => {
            assert_eq!(data, &patched_data);
        }
        other => panic!("expected Opaque target, got {other:?}"),
    }
    let n = net3
        .getsockopt(&vfs3, &thread3, fds3, listener, SOL_SOCKET, 4, &mut opt_buf)
        .unwrap();
    assert_eq!(
        i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()),
        Errno::ECONNRESET.0
    );
    let n = net3
        .getsockopt(&vfs3, &thread3, fds3, listener, SOL_SOCKET, 4, &mut opt_buf)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf[..n].try_into().unwrap()), 0);

    vfs2.close_all_fds(&thread2, fds2);
    vfs2.unpin_fs_context(&thread2, restored.fs_contexts[&1]);
    assert_eq!(net2.unix().live_count(), 0);
    vfs3.close_all_fds(&thread3, fds3);
    vfs3.unpin_fs_context(&thread3, restored3.fs_contexts[&1]);
    assert_eq!(net3.unix().live_count(), 0);
    assert_eq!(held_lock_count(), 0);
}
