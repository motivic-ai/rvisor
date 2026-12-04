use super::*;

// ===========================================================================
// 2. AF_INET & AF_INET6 UDP sendto/recvfrom/connect + ICMP ping through Vfs
// ===========================================================================

#[test]
fn udp_v4_v6_and_icmp_ping_through_vfs_with_sockaddr_codecs() {
    let sb = TestSandbox::new(102);

    // UDPv4 server & client using binary sockaddr_in encode/decode round-trip
    let srv = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_DGRAM,
            IPPROTO_UDP,
        )
        .unwrap();
    let bind_wire = encode_sockaddr(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0), 16).0;
    let decoded_bind = decode_sockaddr(&bind_wire).unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, srv, &decoded_bind)
        .unwrap();
    let srv_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv)
        .unwrap();
    let LinuxSockAddr::Inet(_, srv_port) = srv_addr else {
        panic!("expected AF_INET");
    };
    assert_ne!(srv_port, 0);
    assert_eq!(
        sb.net.getpeername(&sb.vfs, &sb.thread, &sb.fds, srv),
        Err(Errno::ENOTCONN)
    );

    let cli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    // Send two datagrams of different lengths to verify FIONREAD returns the FIRST datagram's length
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                cli,
                b"hello",
                MsgFlags::EMPTY,
                Some(&srv_addr)
            )
            .unwrap(),
        5
    );
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                cli,
                b"second-dgram!",
                MsgFlags::EMPTY,
                Some(&srv_addr)
            )
            .unwrap(),
        13
    );

    assert_eq!(
        sb.vfs.ioctl(&sb.thread, &sb.fds, srv, FIONREAD, 0).unwrap(),
        5
    );
    let mut buf = [0u8; 64];
    let (n, src, flags) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, srv, &mut buf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&buf[..n], b"hello");
    assert_eq!(flags, MsgFlags::EMPTY);
    let cli_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, cli)
        .unwrap();
    assert_eq!(src, Some(cli_addr.clone()));

    // Next FIONREAD returns 13
    assert_eq!(
        sb.vfs.ioctl(&sb.thread, &sb.fds, srv, FIONREAD, 0).unwrap(),
        13
    );
    let (n2, _, _) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, srv, &mut buf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&buf[..n2], b"second-dgram!");

    // Connected UDP -> Vfs::write / Vfs::read + getpeername + AF_UNSPEC disconnect
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &srv_addr)
        .unwrap();
    assert_eq!(
        sb.net
            .getpeername(&sb.vfs, &sb.thread, &sb.fds, cli)
            .unwrap(),
        srv_addr
    );
    assert_eq!(
        sb.vfs
            .write(&sb.thread, &sb.fds, cli, b"via-vfs-write")
            .unwrap(),
        13
    );
    let n3 = sb.vfs.read(&sb.thread, &sb.fds, srv, &mut buf).unwrap();
    assert_eq!(&buf[..n3], b"via-vfs-write");

    // Disconnect via AF_UNSPEC
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, cli, &LinuxSockAddr::Unspec)
        .unwrap();
    assert_eq!(
        sb.net.getpeername(&sb.vfs, &sb.thread, &sb.fds, cli),
        Err(Errno::ENOTCONN)
    );

    // UDPv6 loopback
    let srv6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    let v6_bind_wire = encode_sockaddr(&LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0), 28).0;
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv6,
            &decode_sockaddr(&v6_bind_wire).unwrap(),
        )
        .unwrap();
    let srv6_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, srv6)
        .unwrap();
    let cli6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            cli6,
            b"udp6-hi",
            MsgFlags::EMPTY,
            Some(&srv6_addr),
        )
        .unwrap();
    let (n6, src6, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            srv6,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..n6], b"udp6-hi");
    assert!(
        matches!(src6, Some(LinuxSockAddr::Inet6(ip, p, 0, 0)) if ip == Ipv6Addr::LOCALHOST && p != 0)
    );

    // ICMPv4 ping socket through Vfs (loopback auto-reply)
    let ping = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET as i32,
            SOCK_DGRAM,
            IPPROTO_ICMP,
        )
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ping,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet(_, echo_id) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, ping)
        .unwrap()
    else {
        panic!("expected AF_INET icmp sockname");
    };
    assert_ne!(echo_id, 0);
    let mut echo_req = vec![ICMPV4_ECHO_REQUEST, 0, 0, 0, 0, 0, 0, 7]; // seq = 7
    echo_req.extend_from_slice(b"ping-payload");
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ping,
            &echo_req,
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0)),
        )
        .unwrap();
    assert!(
        sb.vfs
            .poll_readiness(&sb.thread, &sb.fds, ping)
            .unwrap()
            .contains(PollEvents::IN)
    );
    assert_eq!(
        sb.vfs
            .ioctl(&sb.thread, &sb.fds, ping, FIONREAD, 0)
            .unwrap(),
        20
    );
    let (np, psrc, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ping,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(np, 20);
    assert_eq!(buf[0], 0); // Echo Reply type = 0
    assert_eq!(u16::from_be_bytes([buf[4], buf[5]]), echo_id);
    assert_eq!(u16::from_be_bytes([buf[6], buf[7]]), 7);
    assert_eq!(&buf[8..20], b"ping-payload");
    assert_eq!(
        psrc,
        Some(LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, echo_id))
    );

    for fd in [srv, cli, srv6, cli6, ping] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave2_udp_dual_stack_unspec_shutdown_and_tcp_recvfrom() {
    let sb = TestSandbox::new(9202);

    // 1. UDP bind(AF_UNSPEC) on AF_INET succeeds without locking an ephemeral port
    //    (Linux compat quirk tested by gVisor DisconnectAfterBindToUnspecAndConnect),
    //    and explicit bind(0.0.0.0:0) assigns an ephemeral port.
    let u4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, u4, &LinuxSockAddr::Unspec)
        .unwrap();
    assert_eq!(
        sb.net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, u4)
            .unwrap(),
        LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0)
    );
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u4,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet(u4_ip, u4_port) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, u4)
        .unwrap()
    else {
        panic!("expected AF_INET sockaddr");
    };
    assert_eq!(u4_ip, Ipv4Addr::UNSPECIFIED);
    assert_ne!(u4_port, 0);

    // 2. UDP connect(0.0.0.0:port) resolves to 127.0.0.1 and updates local_ip;
    //    disconnect via connect(AF_UNSPEC) restores 0.0.0.0 while keeping local_port.
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u4,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, u4_port),
        )
        .unwrap();
    assert_eq!(
        sb.net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, u4)
            .unwrap(),
        LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, u4_port)
    );
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, u4, &LinuxSockAddr::Unspec)
        .unwrap();
    assert_eq!(
        sb.net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, u4)
            .unwrap(),
        LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, u4_port)
    );

    // 3. Dual-stack AF_INET6 UDP socket connecting to AF_INET address & sending.
    let u6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u6,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, u4_port),
        )
        .unwrap();
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                u6,
                b"dual-v4",
                MsgFlags::EMPTY,
                None,
            )
            .unwrap(),
        7
    );
    let mut rbuf = [0u8; 32];
    let (rn, _, _) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, u4, &mut rbuf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(&rbuf[..rn], b"dual-v4");

    // 4. UDP SHUT_RD: empty queue returns EAGAIN with MSG_DONTWAIT, 0 (EOF) when blocking.
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, u6, ShutdownHow::Read)
        .unwrap();
    assert_eq!(
        sb.net.recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u6,
            &mut rbuf,
            MsgFlags::DONTWAIT,
        ),
        Err(Errno::EAGAIN)
    );
    let (eof_n, _, _) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, u6, &mut rbuf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(eof_n, 0);

    // 5. TCP recvfrom returns None for src_addr (Linux ignores src_addr on stream sockets).
    let tsrv = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tsrv,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet(_, tport) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, tsrv)
        .unwrap()
    else {
        panic!("expected AF_INET sockaddr");
    };
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, tsrv, 4)
        .unwrap();
    let tcli = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tcli,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, tport),
        )
        .unwrap();
    let (tacc, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, tsrv, 0)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tcli,
            b"tcp-hi",
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    let (tn, tsrc, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tacc,
            &mut rbuf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&rbuf[..tn], b"tcp-hi");
    assert_eq!(tsrc, None);

    for fd in [u4, u6, tsrv, tcli, tacc] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave3_udp_multicast_loopback_no_loop_and_drop_membership_all() {
    let sb = TestSandbox::new(820);
    let one = 1i32.to_le_bytes();
    let zero = 0i32.to_le_bytes();

    // 1. IP_MULTICAST_LOOP=0 on loopback interface (127.0.0.1) still loops back.
    let s1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    let mut mreq_if = [0u8; 8];
    mreq_if[4..8].copy_from_slice(&Ipv4Addr::LOCALHOST.octets());
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, s1, 0, 32, &mreq_if) // IP_MULTICAST_IF
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, s1, 0, 34, &zero) // IP_MULTICAST_LOOP = 0
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0),
        )
        .unwrap();
    let port1 = match sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, s1)
        .unwrap()
    {
        LinuxSockAddr::Inet(_, p) => p,
        other => panic!("expected Inet, got {other:?}"),
    };
    let group_ip = Ipv4Addr::new(224, 0, 2, 1);
    let mut mreq = [0u8; 8];
    mreq[0..4].copy_from_slice(&group_ip.octets());
    mreq[4..8].copy_from_slice(&Ipv4Addr::LOCALHOST.octets());
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, s1, 0, 35, &mreq) // IP_ADD_MEMBERSHIP
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1,
            b"lo-mcast",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(group_ip, port1)),
        )
        .unwrap();
    let mut buf = [0u8; 32];
    let (n, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s1,
            &mut buf,
            MsgFlags::DONTWAIT,
        )
        .unwrap();
    assert_eq!(&buf[..n], b"lo-mcast");
    sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();

    // 2. IP_MULTICAST_ALL default: two sockets on same port, drop membership on
    //    first -> both still receive until second also drops membership.
    let rx1 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    let rx2 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    let tx = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, tx, 0, 32, &mreq_if)
        .unwrap();
    for &rx in &[rx1, rx2] {
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx, 1, 15, &one) // SO_REUSEPORT
            .unwrap();
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx, 0, 35, &mreq) // IP_ADD_MEMBERSHIP
            .unwrap();
    }
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0),
        )
        .unwrap();
    let mport = match sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rx1)
        .unwrap()
    {
        LinuxSockAddr::Inet(_, p) => p,
        other => panic!("expected Inet, got {other:?}"),
    };
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, mport),
        )
        .unwrap();

    // Drop rx1 membership: both rx1 and rx2 still receive while rx2 is joined.
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx1, 0, 36, &mreq) // IP_DROP_MEMBERSHIP
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"still-one",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(group_ip, mport)),
        )
        .unwrap();
    for &rx in &[rx1, rx2] {
        let (n, _, _) = sb
            .net
            .recvfrom(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                rx,
                &mut buf,
                MsgFlags::DONTWAIT,
            )
            .unwrap();
        assert_eq!(&buf[..n], b"still-one");
    }

    // Drop rx2 membership: neither receives.
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx2, 0, 36, &mreq) // IP_DROP_MEMBERSHIP
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"nobody",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(group_ip, mport)),
        )
        .unwrap();
    for &rx in &[rx1, rx2] {
        assert_eq!(
            sb.net.recvfrom(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                rx,
                &mut buf,
                MsgFlags::DONTWAIT,
            ),
            Err(Errno::EAGAIN)
        );
    }

    for fd in [rx1, rx2, tx] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

#[test]
fn wave3_udp_connect_zero_port_and_bind_unspec_disconnect() {
    let sb = TestSandbox::new(821);

    // 1. connect(0.0.0.0:0) succeeds and leaves getpeername() -> ENOTCONN.
    let s = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            s,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0),
        )
        .unwrap();
    assert_eq!(
        sb.net.getpeername(&sb.vfs, &sb.thread, &sb.fds, s),
        Err(Errno::ENOTCONN)
    );
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, s, &LinuxSockAddr::Unspec)
        .unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s).unwrap();

    // 2. bind(AF_UNSPEC) on AF_INET UDP + connect + disconnect resets getsockname to 0.0.0.0:0.
    let peer = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peer,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let peer_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, peer)
        .unwrap();

    let c = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, c, &LinuxSockAddr::Unspec)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, c, &peer_addr)
        .unwrap();
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, c, &LinuxSockAddr::Unspec)
        .unwrap();
    assert_eq!(
        sb.net.getsockname(&sb.vfs, &sb.thread, &sb.fds, c).unwrap(),
        LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0)
    );
    assert_eq!(
        sb.net.getpeername(&sb.vfs, &sb.thread, &sb.fds, c),
        Err(Errno::ENOTCONN)
    );

    sb.vfs.close(&sb.thread, &sb.fds, c).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, peer).unwrap();
}

#[test]
fn wave4_udp_tos_tclass_ttl_hoplimit_pktinfo_pmtud_rcvbuf_and_timestamp() {
    let sb = TestSandbox::new(825);
    let one = 1i32.to_ne_bytes();
    let mut out4 = [0u8; 4];

    let rx4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    let tx4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();

    // 1. IP_MTU_DISCOVER (10): default WANT (1), valid 0..=5, invalid 99 -> EINVAL.
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, rx4, 0, 10, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 1);
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx4,
            0,
            10,
            &2i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, rx4, 0, 10, &mut out4)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out4), 2);
    assert_eq!(
        sb.net.setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx4,
            0,
            10,
            &99i32.to_ne_bytes()
        ),
        Err(Errno::EINVAL)
    );

    // 2. AF_INET rejects IPV6_RECVTCLASS with EOPNOTSUPP.
    assert_eq!(
        sb.net
            .getsockopt(&sb.vfs, &sb.thread, &sb.fds, rx4, 41, 66, &mut out4),
        Err(Errno::EOPNOTSUPP)
    );

    // 3. IP_PKTINFO + IP_RECVTTL + IP_RECVTOS + SO_TIMESTAMP cmsgs on IPv4 UDP.
    for opt in [8, 12, 13] {
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx4, 0, opt, &one)
            .unwrap();
    }
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx4, SOL_SOCKET, 29, &one) // SO_TIMESTAMP
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let dst4 = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rx4)
        .unwrap();

    // Send with per-packet IP_TOS=0x10 and IP_TTL=21 via sendmsg control.
    let ctrl = SendMsgControl::from_cmsgs(&[
        LinuxCmsg::Raw {
            level: 0,
            cmsg_type: 1,
            data: vec![0x10],
        },
        LinuxCmsg::Raw {
            level: 0,
            cmsg_type: 2,
            data: 21i32.to_ne_bytes().to_vec(),
        },
    ])
    .unwrap();
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx4,
            b"cmsg-v4",
            Some(&dst4),
            &ctrl,
            MsgFlags::EMPTY,
            PeerCredentials::default(),
        )
        .unwrap();

    let mut rbuf = [0u8; 32];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx4,
            &mut rbuf,
            MsgFlags::DONTWAIT,
            0,
        )
        .unwrap();
    assert_eq!(&rbuf[..out.bytes], b"cmsg-v4");
    assert!(out.extra_cmsgs.iter().any(|c| matches!(
        c,
        LinuxCmsg::Raw { level: 1, cmsg_type: 29, data } if data.len() == 16
    )));
    assert!(out.extra_cmsgs.iter().any(|c| matches!(
        c,
        LinuxCmsg::Raw { level: 0, cmsg_type: 8, data } if data.len() == 12
    )));
    assert!(out.extra_cmsgs.iter().any(|c| matches!(
        c,
        LinuxCmsg::Raw { level: 0, cmsg_type: 2, data } if i32::from_ne_bytes(data[..4].try_into().unwrap()) == 21
    )));
    assert!(out.extra_cmsgs.iter().any(|c| matches!(
        c,
        LinuxCmsg::Raw { level: 0, cmsg_type: 1, data } if data.as_slice() == [0x10]
    )));

    // 4. UDP SO_RCVBUF limits: small rcvbuf accepts first packet, drops excess packets.
    let rlim = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rlim,
            SOL_SOCKET,
            8,
            &0i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, rlim, SOL_SOCKET, 8, &mut out4)
        .unwrap();
    let min_buf = i32::from_ne_bytes(out4) as usize;
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rlim,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let rlim_addr = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rlim)
        .unwrap();
    let pkt = vec![0x55u8; min_buf];
    for _ in 0..5 {
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                tx4,
                &pkt,
                MsgFlags::EMPTY,
                Some(&rlim_addr),
            )
            .unwrap();
    }
    let mut recvd = 0;
    let mut big_buf = vec![0u8; min_buf];
    while sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rlim,
            &mut big_buf,
            MsgFlags::DONTWAIT,
        )
        .is_ok()
    {
        recvd += 1;
    }
    assert!(
        (1..5).contains(&recvd),
        "expected partial drop, got {recvd}"
    );

    for fd in [rx4, tx4, rlim] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}
