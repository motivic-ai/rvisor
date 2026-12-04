use super::*;

// ===========================================================================
// 4. AF_NETLINK (NETLINK_ROUTE) & SIOCGIF* interface ioctls
// ===========================================================================

pub(super) fn build_rtnetlink_dump_req(msg_type: u16, seq: u32, family: u8) -> Vec<u8> {
    // 16-byte nlmsghdr + 16-byte rtgenmsg/ifinfomsg minimal payload (32 bytes total).
    let mut req = vec![0u8; 32];
    let hdr = NlMsgHeader {
        nlmsg_len: 32,
        nlmsg_type: msg_type,
        nlmsg_flags: NLM_F_REQUEST | NLM_F_DUMP,
        nlmsg_seq: seq,
        nlmsg_pid: 0,
    };
    req[0..16].copy_from_slice(&hdr.to_bytes());
    req[16] = family;
    req
}

#[test]
fn netlink_route_queries_and_ifreq_ioctls_through_vfs() {
    let sb = TestSandbox::new(104);

    let nl_fd = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_NETLINK as i32,
            SOCK_DGRAM | SOCK_CLOEXEC,
            NETLINK_ROUTE,
        )
        .unwrap();
    assert_eq!(sb.net.live_netlink_count(), 1);
    assert_eq!(
        sb.vfs.fstat(&sb.thread, &sb.fds, nl_fd).unwrap().mode & S_IFMT,
        S_IFSOCK
    );

    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            nl_fd,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();
    let LinuxSockAddr::Netlink { pid, groups } = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, nl_fd)
        .unwrap()
    else {
        panic!("expected AF_NETLINK");
    };
    assert_ne!(pid, 0);
    assert_eq!(groups, 0);
    assert_eq!(
        sb.net
            .getpeername(&sb.vfs, &sb.thread, &sb.fds, nl_fd)
            .unwrap(),
        LinuxSockAddr::Netlink { pid: 0, groups: 0 }
    );

    let kernel_nl = LinuxSockAddr::Netlink { pid: 0, groups: 0 };
    for (req_type, expected_reply, seq) in [
        (RTM_GETLINK, RTM_NEWLINK, 1),
        (RTM_GETADDR, RTM_NEWADDR, 2),
        (RTM_GETROUTE, RTM_NEWROUTE, 3),
    ] {
        let req = build_rtnetlink_dump_req(req_type, seq, 0);
        assert_eq!(
            sb.net
                .sendto(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    nl_fd,
                    &req,
                    MsgFlags::EMPTY,
                    Some(&kernel_nl),
                )
                .unwrap(),
            req.len()
        );
        assert!(
            sb.vfs
                .poll_readiness(&sb.thread, &sb.fds, nl_fd)
                .unwrap()
                .contains(PollEvents::IN)
        );
        assert!(
            sb.vfs
                .ioctl(&sb.thread, &sb.fds, nl_fd, FIONREAD, 0)
                .unwrap()
                > 0
        );

        let mut saw_expected = false;
        let mut saw_done = false;
        let mut buf = vec![0u8; 4096];
        while !saw_done {
            let (n, src, _) = sb
                .net
                .recvfrom(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    nl_fd,
                    &mut buf,
                    MsgFlags::EMPTY,
                )
                .unwrap();
            assert_eq!(src, Some(kernel_nl.clone()));
            for msg in parse_netlink_messages(&buf[..n]).unwrap() {
                if msg.header.nlmsg_type == expected_reply {
                    saw_expected = true;
                }
                if msg.header.nlmsg_type == NLMSG_DONE {
                    saw_done = true;
                }
            }
        }
        assert!(
            saw_expected,
            "expected reply type {expected_reply} for request {req_type}"
        );
    }

    // Verify Vfs::write / Vfs::read also works directly on AF_NETLINK
    let req = build_rtnetlink_dump_req(RTM_GETLINK, 99, 0);
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, nl_fd, &req).unwrap(),
        req.len()
    );
    let mut rbuf = vec![0u8; 4096];
    let n = sb.vfs.read(&sb.thread, &sb.fds, nl_fd, &mut rbuf).unwrap();
    assert!(n >= 16);

    sb.vfs.close(&sb.thread, &sb.fds, nl_fd).unwrap();
    assert_eq!(sb.net.live_netlink_count(), 0);

    // Verify SIOCGIF* interface ioctls on lo and eth0
    let make_ifreq = |name: &str| {
        let mut ifr = [0u8; IFREQ_LEN];
        ifr[..name.len()].copy_from_slice(name.as_bytes());
        ifr
    };

    let mut ifr_lo = make_ifreq("lo");
    sb.net
        .socket_ifreq_ioctl(SIOCGIFINDEX, &mut ifr_lo)
        .unwrap();
    assert_eq!(
        i32::from_le_bytes(ifr_lo[16..20].try_into().unwrap()) as u32,
        LO_IFINDEX
    );
    sb.net
        .socket_ifreq_ioctl(SIOCGIFFLAGS, &mut ifr_lo)
        .unwrap();
    let lo_flags = u16::from_le_bytes([ifr_lo[16], ifr_lo[17]]) as u32;
    assert_ne!(lo_flags & IFF_UP, 0);
    assert_ne!(lo_flags & IFF_LOOPBACK, 0);
    sb.net.socket_ifreq_ioctl(SIOCGIFADDR, &mut ifr_lo).unwrap();
    assert_eq!(
        decode_sockaddr(&ifr_lo[16..32]).unwrap(),
        LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0)
    );
    sb.net
        .socket_ifreq_ioctl(SIOCGIFNETMASK, &mut ifr_lo)
        .unwrap();
    assert_eq!(
        decode_sockaddr(&ifr_lo[16..32]).unwrap(),
        LinuxSockAddr::Inet(Ipv4Addr::new(255, 0, 0, 0), 0)
    );

    let mut ifr_eth0 = make_ifreq("eth0");
    sb.net
        .socket_ifreq_ioctl(SIOCGIFINDEX, &mut ifr_eth0)
        .unwrap();
    assert_eq!(
        i32::from_le_bytes(ifr_eth0[16..20].try_into().unwrap()) as u32,
        ETH0_IFINDEX
    );
    sb.net
        .socket_ifreq_ioctl(SIOCGIFMTU, &mut ifr_eth0)
        .unwrap();
    assert_eq!(
        i32::from_le_bytes(ifr_eth0[16..20].try_into().unwrap()),
        1500
    );
    sb.net
        .socket_ifreq_ioctl(SIOCGIFHWADDR, &mut ifr_eth0)
        .unwrap();
    assert_eq!(&ifr_eth0[18..24], &sb.net.stack().identity().mac);

    let mut ifr_bad = make_ifreq("doesnotexist0");
    assert_eq!(
        sb.net.socket_ifreq_ioctl(SIOCGIFINDEX, &mut ifr_bad),
        Err(Errno::ENODEV)
    );
}

// ===========================================================================
// 6. /proc/net/* and /proc/sys/net/* read & write via real Vfs::open/read/write
// ===========================================================================

#[test]
fn proc_net_and_proc_sys_net_attr_files_through_vfs() {
    let sb = TestSandbox::new(106);
    let (_proc_net, _proc_sys_net) = sb
        .net
        .mount_proc_net(&sb.vfs, &sb.thread, sb.fs_ctx)
        .unwrap();

    // Create live IPv4 TCP listener, IPv6 TCP listener, IPv4 UDP, IPv6 UDP, and Unix sockets
    let tcp4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tcp4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 8081),
        )
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, tcp4, 8)
        .unwrap();

    let tcp6 = sb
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
            tcp6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 8086, 0, 0),
        )
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, tcp6, 8)
        .unwrap();

    let udp4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            udp4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 5353),
        )
        .unwrap();

    let udp6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            udp6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 5354, 0, 0),
        )
        .unwrap();

    sb.vfs.mkdir(&sb.thread, sb.fs_ctx, b"/tmp", 0o777).unwrap();
    let ux_path = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ux_path,
            &LinuxSockAddr::Unix(UnixAddr::pathname(b"/tmp/proc-test.sock").unwrap()),
        )
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, ux_path, 4)
        .unwrap();

    let ux_abs = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ux_abs,
            &LinuxSockAddr::Unix(UnixAddr::abstract_name(b"proc-abs").unwrap()),
        )
        .unwrap();

    // Read all 7 /proc/net/* files through real Vfs!
    let proc_tcp = read_all_path(&sb, b"/proc/net/tcp");
    assert!(proc_tcp.contains("local_address"));
    assert!(proc_tcp.contains(":1F91")); // 8081 == 0x1F91

    let proc_tcp6 = read_all_path(&sb, b"/proc/net/tcp6");
    assert!(proc_tcp6.contains("remote_address"));
    assert!(proc_tcp6.contains(":1F96")); // 8086 == 0x1F96

    let proc_udp = read_all_path(&sb, b"/proc/net/udp");
    assert!(proc_udp.contains(":14E9")); // 5353 == 0x14E9

    let proc_udp6 = read_all_path(&sb, b"/proc/net/udp6");
    assert!(proc_udp6.contains(":14EA")); // 5354 == 0x14EA

    let proc_unix = read_all_path(&sb, b"/proc/net/unix");
    assert!(proc_unix.contains("Num       RefCount Protocol Flags"));
    assert!(proc_unix.contains("/tmp/proc-test.sock"));
    assert!(proc_unix.contains("@proc-abs"));

    let proc_dev = read_all_path(&sb, b"/proc/net/dev");
    assert!(proc_dev.contains("lo:"));
    assert!(proc_dev.contains("eth0:"));

    let proc_route = read_all_path(&sb, b"/proc/net/route");
    assert!(proc_route.contains("Iface\tDestination"));
    assert!(proc_route.contains("eth0"));

    // Writing to read-only /proc/net/tcp fails with EACCES
    let ro_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &sb.fds,
            b"/proc/net/tcp",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, ro_fd, b"nope"),
        Err(Errno::EACCES)
    );
    sb.vfs.close(&sb.thread, &sb.fds, ro_fd).unwrap();

    // Read, write, lseek(0), and re-read EVERY required /proc/sys/net/* sysctl!
    let sysctl_updates: &[(&[u8], &[u8], &str)] = &[
        (b"/proc/sys/net/core/rmem_max", b"8388608\n", "8388608\n"),
        (b"/proc/sys/net/core/wmem_max", b"8388608\n", "8388608\n"),
        (b"/proc/sys/net/core/somaxconn", b"2048\n", "2048\n"),
        (
            b"/proc/sys/net/ipv4/ip_local_port_range",
            b"20000 50000\n",
            "20000\t50000\n",
        ),
        (
            b"/proc/sys/net/ipv4/tcp_congestion_control",
            b"reno\n",
            "reno\n",
        ),
        (
            b"/proc/sys/net/ipv4/tcp_rmem",
            b"4096 65536 2097152\n",
            "4096\t65536\t2097152\n",
        ),
        (
            b"/proc/sys/net/ipv4/tcp_wmem",
            b"4096 32768 2097152\n",
            "4096\t32768\t2097152\n",
        ),
        (b"/proc/sys/net/ipv4/tcp_timestamps", b"0\n", "0\n"),
        (b"/proc/sys/net/ipv4/tcp_sack", b"0\n", "0\n"),
        (b"/proc/sys/net/ipv4/tcp_window_scaling", b"0\n", "0\n"),
        (b"/proc/sys/net/ipv4/tcp_ecn", b"2\n", "2\n"),
    ];

    for &(path, new_val, expected) in sysctl_updates {
        let fd = sb
            .vfs
            .open(&sb.thread, sb.fs_ctx, &sb.fds, path, OpenFlags::RDWR, 0)
            .unwrap();
        let mut initial = [0u8; 128];
        let n0 = sb.vfs.read(&sb.thread, &sb.fds, fd, &mut initial).unwrap();
        assert!(n0 > 0);

        assert_eq!(
            sb.vfs.write(&sb.thread, &sb.fds, fd, new_val).unwrap(),
            new_val.len()
        );
        // FreshOnOffsetZero: seeking back to 0 regenerates the updated sysctl value!
        sb.vfs
            .lseek(&sb.thread, &sb.fds, fd, SeekFrom::Start(0))
            .unwrap();
        let mut updated = [0u8; 128];
        let n1 = sb.vfs.read(&sb.thread, &sb.fds, fd, &mut updated).unwrap();
        assert_eq!(
            core::str::from_utf8(&updated[..n1]).unwrap(),
            expected,
            "mismatch for {}",
            String::from_utf8_lossy(path)
        );
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }

    // Invalid sysctl writes return EINVAL / ENOENT
    let ecn_fd = sb
        .vfs
        .open(
            &sb.thread,
            sb.fs_ctx,
            &sb.fds,
            b"/proc/sys/net/ipv4/tcp_ecn",
            OpenFlags::WRONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        sb.vfs.write(&sb.thread, &sb.fds, ecn_fd, b"99\n"),
        Err(Errno::EINVAL)
    );
    sb.vfs.close(&sb.thread, &sb.fds, ecn_fd).unwrap();

    for fd in [tcp4, tcp6, udp4, udp6, ux_path, ux_abs] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}

// ===========================================================================
// 7. Comprehensive sockabi binary wire round-trip & edge-case tests
// ===========================================================================

#[test]
fn sockabi_codecs_truncation_alignment_and_bounds() {
    // SOCK_NONBLOCK / SOCK_CLOEXEC extraction
    let dt = decode_sock_type(SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC).unwrap();
    assert_eq!(dt.sock_type, SOCK_DGRAM);
    assert!(dt.nonblock && dt.cloexec);
    assert_eq!(decode_accept4_flags(SOCK_NONBLOCK), Ok((true, false)));
    assert_eq!(decode_accept4_flags(0x10), Err(Errno::EINVAL));

    // sockaddr_in / sockaddr_in6 / sockaddr_un / sockaddr_nl round-trips & truncation
    let addrs = vec![
        LinuxSockAddr::Unspec,
        LinuxSockAddr::Inet(Ipv4Addr::new(192, 0, 2, 55), 54321),
        LinuxSockAddr::Inet6(
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x42),
            8443,
            0x000a_bcde,
            7,
        ),
        LinuxSockAddr::Unix(UnixAddr::Unbound),
        LinuxSockAddr::Unix(UnixAddr::pathname(b"/var/run/docker.sock").unwrap()),
        LinuxSockAddr::Unix(UnixAddr::abstract_name(b"abs\0with\0nuls").unwrap()),
        LinuxSockAddr::Netlink {
            pid: 9999,
            groups: 0x0000_00ff,
        },
    ];
    for addr in &addrs {
        let (full, full_len) = encode_sockaddr(addr, 256);
        assert_eq!(full.len(), full_len as usize);
        assert_eq!(decode_sockaddr(&full).unwrap(), *addr);

        // Truncated to 2 bytes still returns exact untruncated socklen_t!
        let (trunc, reported_len) = encode_sockaddr(addr, 2);
        assert_eq!(trunc.len(), 2);
        assert_eq!(reported_len, full_len);
    }

    // Invalid sockaddr inputs
    assert_eq!(decode_sockaddr(&[2]), Err(Errno::EINVAL));
    assert_eq!(decode_sockaddr(&[2, 0, 0, 0]), Err(Errno::EINVAL)); // too short for AF_INET
    assert_eq!(
        decode_sockaddr(&[10, 0, 0, 0, 0, 0, 0, 0]),
        Err(Errno::EINVAL)
    ); // too short for AF_INET6
    assert_eq!(decode_sockaddr(&[99, 0, 0, 0]), Err(Errno::EAFNOSUPPORT));

    // LinuxIovec (16 B) & LinuxMsgHdr (56 B)
    let iov = LinuxIovec {
        iov_base: 0xdead_beef_cafe_0000,
        iov_len: 16384,
    };
    assert_eq!(iov.encode().len(), 16);
    assert_eq!(LinuxIovec::decode(&iov.encode()).unwrap(), iov);

    let mh = LinuxMsgHdr {
        msg_name: 0x1000_0000,
        msg_namelen: 28,
        msg_iov: 0x2000_0000,
        msg_iovlen: 4,
        msg_control: 0x3000_0000,
        msg_controllen: 128,
        msg_flags: MsgFlags::CTRUNC.bits(),
    };
    let enc_mh = mh.encode();
    assert_eq!(enc_mh.len(), 56);
    assert_eq!(LinuxMsgHdr::decode(&enc_mh).unwrap(), mh);

    // cmsghdr alignment & SCM_RIGHTS cap (253 allowed, 254 rejected!)
    assert_eq!(cmsg_align(1), 8);
    assert_eq!(cmsg_align(16), 16);
    assert_eq!(cmsg_align(20), 24);
    assert_eq!(cmsg_space(12), 32);
    assert_eq!(max_rights_for_cmsg_buf(CMSG_HDR_LEN + 12, false), 3);
    assert_eq!(max_rights_for_cmsg_buf(32 + CMSG_HDR_LEN + 8, true), 2);

    let max_fds: Vec<i32> = (0..SCM_MAX_FD as i32).collect();
    let (buf_253, trunc_253) = encode_cmsgs(&[LinuxCmsg::Rights(max_fds.clone())], 4096);
    assert!(!trunc_253);
    assert_eq!(
        decode_cmsgs(&buf_253).unwrap(),
        vec![LinuxCmsg::Rights(max_fds)]
    );

    // 254 FDs rejected with EINVAL on decode!
    let too_many_fds: Vec<i32> = (0..=(SCM_MAX_FD as i32)).collect();
    let (buf_254, _) = encode_cmsgs(&[LinuxCmsg::Rights(too_many_fds)], 4096);
    assert_eq!(decode_cmsgs(&buf_254), Err(Errno::EINVAL));

    // Combined SCM_CREDENTIALS + SCM_RIGHTS round-trip
    let creds = PeerCredentials::new(42, 1001, 1002);
    let combo = vec![LinuxCmsg::Credentials(creds), LinuxCmsg::Rights(vec![5, 9])];
    let (wire, was_trunc) = encode_cmsgs(&combo, 128);
    assert!(!was_trunc);
    assert_eq!(decode_cmsgs(&wire).unwrap(), combo);

    // Clock override smoke test on NetSubsystem
    let net = NetSubsystem::new_default(JobId::new(2, 1));
    net.set_clock(Some(Arc::new(|| 123_456)));
    assert_eq!(net.now_us(), 123_456);
    net.set_clock(None);
    let _ = NetStack::new_default(JobId::new(2, 2));
}

#[test]
fn wave1_udp_shutdown_reuseaddr_and_netlink_uevent_sockopts() {
    use rvisor_kernel_net::abi::{DeferredActions, IPPROTO_IP, SOCK_RAW};
    use rvisor_kernel_net::netlink::wire::NETLINK_KOBJECT_UEVENT;
    use rvisor_kernel_net::sockopt;
    use rvisor_kernel_net::tcp::SocketAddr;
    use rvisor_kernel_net::udp::{UdpDeliverOutcome, UdpTable};
    use rvisor_kernel_net::wire::ip::IpAddrBytes;
    use rvisor_kernel_net::wire::nic::ChecksumMode;
    use rvisor_kernel_net::wire::udp::ParsedUdpDatagram;

    let sb = TestSandbox::new(805);

    // 1. UDP shutdown(SHUT_RD / SHUT_WR).
    let u = sb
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
    let lo = LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0);
    sb.net.bind(&sb.vfs, &sb.thread, &sb.fds, u, &lo).unwrap();
    let bound = sb.net.getsockname(&sb.vfs, &sb.thread, &sb.fds, u).unwrap();

    assert_eq!(
        sb.net
            .shutdown(&sb.vfs, &sb.thread, &sb.fds, u, ShutdownHow::Read),
        Err(Errno::ENOTCONN)
    );
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, u, &bound)
        .unwrap();
    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, u, ShutdownHow::Read)
        .unwrap();
    let mut buf = [0u8; 32];
    let (n, _, _) = sb
        .net
        .recvfrom(&sb.vfs, &sb.thread, &sb.fds, u, &mut buf, MsgFlags::EMPTY)
        .unwrap();
    assert_eq!(n, 0);
    let ev = sb.vfs.poll_readiness(&sb.thread, &sb.fds, u).unwrap();
    assert!(ev.contains(PollEvents::IN));
    assert!(ev.contains(PollEvents::RDHUP));

    sb.net
        .shutdown(&sb.vfs, &sb.thread, &sb.fds, u, ShutdownHow::Write)
        .unwrap();
    assert_eq!(
        sb.net
            .sendto(&sb.vfs, &sb.thread, &sb.fds, u, b"x", MsgFlags::EMPTY, None),
        Err(Errno::EPIPE)
    );
    let ev = sb.vfs.poll_readiness(&sb.thread, &sb.fds, u).unwrap();
    assert!(ev.contains(PollEvents::HUP));

    // 2. UDP multicast + SO_NO_CHECK + SO_TIMESTAMP sockopts.
    let one = 1i32.to_ne_bytes();
    let mut out = [0u8; 4];
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, u, SOL_SOCKET, 11, &one)
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, u, SOL_SOCKET, 11, &mut out)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out), 1);

    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, u, SOL_SOCKET, 29, &one)
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, u, SOL_SOCKET, 29, &mut out)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out), 1);

    let lo_bytes = Ipv4Addr::LOCALHOST.octets();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, u, IPPROTO_IP, 32, &lo_bytes)
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, u, IPPROTO_IP, 32, &mut out)
        .unwrap();
    assert_eq!(out, lo_bytes);

    let ttl = 5i32.to_ne_bytes();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, u, IPPROTO_IP, 33, &ttl)
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, u, IPPROTO_IP, 33, &mut out)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out), 5);

    let zero = 0i32.to_ne_bytes();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, u, IPPROTO_IP, 34, &zero)
        .unwrap();
    sb.net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, u, IPPROTO_IP, 34, &mut out)
        .unwrap();
    assert_eq!(i32::from_ne_bytes(out), 0);

    // 3. UDP SO_REUSEADDR unicast delivery selects most recently bound socket.
    let mut table = UdpTable::new(16, ChecksumMode::Software);
    let s1 = table.socket(AF_INET).unwrap();
    table.setsockopt(s1, SOL_SOCKET, 2, &one).unwrap();
    let bound_addr = table
        .bind(s1, SocketAddr::new(IpAddrBytes::v4(127, 0, 0, 1), 0))
        .unwrap();
    let s2 = table.socket(AF_INET).unwrap();
    table.setsockopt(s2, SOL_SOCKET, 2, &one).unwrap();
    table.bind(s2, bound_addr).unwrap();
    let s3 = table.socket(AF_INET).unwrap();
    table.setsockopt(s3, SOL_SOCKET, 2, &one).unwrap();
    table.bind(s3, bound_addr).unwrap();

    for src_port in 40_000u16..40_010u16 {
        let mut actions = DeferredActions::new();
        let dgram = ParsedUdpDatagram {
            src_ip: IpAddrBytes::v4(127, 0, 0, 1),
            dst_ip: IpAddrBytes::v4(127, 0, 0, 1),
            src_port,
            dst_port: bound_addr.port,
            ttl: 64,
            dscp_ecn: 0,
            checksum: 0,
            payload: b"ping",
        };
        assert_eq!(
            table.on_udp_datagram(&dgram, &mut actions),
            UdpDeliverOutcome::Delivered(s3)
        );
    }

    // 4. NETLINK_KOBJECT_UEVENT + SO_ATTACH_FILTER / SO_DETACH_FILTER + NETLINK_*_MEMBERSHIP.
    let nl = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_NETLINK as i32,
            SOCK_RAW,
            NETLINK_KOBJECT_UEVENT,
        )
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            nl,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();
    assert_eq!(
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, SOL_SOCKET, 27, &one),
        Err(Errno::ENOENT)
    );
    let mut fprog = [0u8; 16];
    fprog[0..2].copy_from_slice(&1u16.to_ne_bytes());
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, SOL_SOCKET, 26, &fprog)
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, SOL_SOCKET, 27, &one)
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, 270, 1, &one)
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, 270, 2, &one)
        .unwrap();

    assert!(sockopt::lookup_sockopt(SOL_SOCKET, 26).is_some());
    assert!(sockopt::lookup_sockopt(SOL_SOCKET, 27).is_some());
    assert!(sockopt::lookup_sockopt(IPPROTO_IP, 32).is_some());

    sb.vfs.close(&sb.thread, &sb.fds, nl).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, u).unwrap();
}

#[test]
fn wave2_udp_ipv6_cmsgs_multicast_broadcast_and_netlink_route() {
    let sb = TestSandbox::new(9203);

    // 1. IPV6_RECVPKTINFO & IPV6_RECVORIGDSTADDR on AF_INET6 UDP socket.
    let rx6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    let one = 1i32.to_le_bytes();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx6, 41, 49, &one) // IPV6_RECVPKTINFO
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, rx6, 41, 74, &one) // IPV6_RECVORIGDSTADDR
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx6,
            &LinuxSockAddr::Inet6(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet6(_, rx6_port, _, _) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rx6)
        .unwrap()
    else {
        panic!("expected AF_INET6 sockaddr");
    };
    let tx6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx6,
            b"v6-cmsg",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, rx6_port, 0, 0)),
        )
        .unwrap();
    let mut buf = [0u8; 32];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx6,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..out.bytes], b"v6-cmsg");
    assert_eq!(out.extra_cmsgs.len(), 2);
    assert!(matches!(
        &out.extra_cmsgs[0],
        LinuxCmsg::Raw {
            level: 41,
            cmsg_type: 50,
            data
        } if data.len() == 20
    ));
    assert!(matches!(
        &out.extra_cmsgs[1],
        LinuxCmsg::Raw {
            level: 41,
            cmsg_type: 74,
            data
        } if data.len() == 28
    ));

    // 2. IPv4 UDP multicast (IP_ADD_MEMBERSHIP / IP_MULTICAST_IF / IP_DROP_MEMBERSHIP).
    let mrx = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            mrx,
            &LinuxSockAddr::Inet(Ipv4Addr::UNSPECIFIED, 0),
        )
        .unwrap();
    let LinuxSockAddr::Inet(_, mport) = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, mrx)
        .unwrap()
    else {
        panic!("expected AF_INET sockaddr");
    };
    let mut mreq = [0u8; 8];
    mreq[..4].copy_from_slice(&[224, 0, 2, 1]);
    mreq[4..8].copy_from_slice(&[127, 0, 0, 1]);
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, mrx, 0, 35, &mreq) // IP_ADD_MEMBERSHIP
        .unwrap();
    let mtx = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, mtx, 0, 32, &[127, 0, 0, 1]) // IP_MULTICAST_IF
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            mtx,
            b"mcast!",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(Ipv4Addr::new(224, 0, 2, 1), mport)),
        )
        .unwrap();
    let (mn, _, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            mrx,
            &mut buf,
            MsgFlags::DONTWAIT,
        )
        .unwrap();
    assert_eq!(&buf[..mn], b"mcast!");
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, mrx, 0, 36, &mreq) // IP_DROP_MEMBERSHIP
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            mtx,
            b"dropped",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(Ipv4Addr::new(224, 0, 2, 1), mport)),
        )
        .unwrap();
    assert_eq!(
        sb.net.recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            mrx,
            &mut buf,
            MsgFlags::DONTWAIT
        ),
        Err(Errno::EAGAIN)
    );

    // 3. SOL_NETLINK NETLINK_ADD_MEMBERSHIP / NETLINK_LIST_MEMBERSHIPS / NETLINK_DROP_MEMBERSHIP.
    let nl = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_NETLINK as i32,
            SOCK_DGRAM,
            0, // NETLINK_ROUTE
        )
        .unwrap();
    let grp: u32 = 1; // RTNLGRP_LINK
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, 270, 1, &grp.to_le_bytes())
        .unwrap();
    let mut mask_out = [0u8; 4];
    let mlen = sb
        .net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, 270, 9, &mut mask_out)
        .unwrap();
    assert_eq!(mlen, 4);
    assert_eq!(u32::from_le_bytes(mask_out), 1);
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, 270, 2, &grp.to_le_bytes())
        .unwrap();
    let mlen2 = sb
        .net
        .getsockopt(&sb.vfs, &sb.thread, &sb.fds, nl, 270, 9, &mut mask_out)
        .unwrap();
    assert_eq!(mlen2, 0);

    // 4. Dual-stack AF_INET6 receiving an IPv4 loopback packet must report 127.0.0.1 in
    //    IP_ORIGDSTADDR and ifindex=1 (lo) in IPV6_PKTINFO.
    let ds_rx = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    let one = 1i32.to_le_bytes();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, ds_rx, 0, 20, &one) // IP_RECVORIGDSTADDR
        .unwrap();
    sb.net
        .setsockopt(&sb.vfs, &sb.thread, &sb.fds, ds_rx, 41, 49, &one) // IPV6_RECVPKTINFO
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ds_rx,
            &LinuxSockAddr::Inet6(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        )
        .unwrap();
    let ds_port = match sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, ds_rx)
        .unwrap()
    {
        LinuxSockAddr::Inet6(_, p, _, _) => p,
        other => panic!("expected Inet6, got {other:?}"),
    };
    let v4_tx = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v4_tx,
            b"v4-to-v6",
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, ds_port)),
        )
        .unwrap();
    let mut ds_buf = [0u8; 64];
    let ds_out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            ds_rx,
            &mut ds_buf,
            MsgFlags::DONTWAIT,
            0,
        )
        .unwrap();
    assert_eq!(&ds_buf[..ds_out.bytes], b"v4-to-v6");
    let mut saw_v4_origdst = false;
    let mut saw_v6_pktinfo = false;
    for cm in &ds_out.extra_cmsgs {
        if let LinuxCmsg::Raw {
            level,
            cmsg_type,
            data,
        } = cm
        {
            if *level == 0 && *cmsg_type == 20 {
                // IP_ORIGDSTADDR -> sockaddr_in(127.0.0.1, ds_port)
                assert_eq!(
                    decode_sockaddr(data).unwrap(),
                    LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, ds_port)
                );
                saw_v4_origdst = true;
            } else if *level == 41 && *cmsg_type == 50 {
                // IPV6_PKTINFO -> (::ffff:127.0.0.1, ifindex=1)
                assert_eq!(data.len(), 20);
                assert_eq!(u32::from_le_bytes(data[16..20].try_into().unwrap()), 1);
                saw_v6_pktinfo = true;
            }
        }
    }
    assert!(
        saw_v4_origdst,
        "expected IP_ORIGDSTADDR cmsg on dual-stack socket"
    );
    assert!(
        saw_v6_pktinfo,
        "expected IPV6_PKTINFO cmsg on dual-stack socket"
    );

    for fd in [rx6, tx6, mrx, mtx, nl, ds_rx, v4_tx] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
}
