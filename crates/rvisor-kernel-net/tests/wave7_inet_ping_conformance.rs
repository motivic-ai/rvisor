#![forbid(unsafe_code)]

//! Regression tests for Phase 3 Wave 7b (Inet TCP/UDP/IP + Ping + Netlink conformance):
//! - `SOCK_RAW` unprivileged creation returns `EPERM`
//! - `IPV6_TCLASS` zero-size and sub-4-byte `getsockopt` truncation
//! - Netlink auto-bind prefers caller PID (`owner_pid`), falls back to negative port ID
//! - Dual-stack UDP `sendto` family/bind error semantics & unbound `sendto` unspecified `local_ip`
//! - TCP/UDP `SO_REUSEADDR` ephemeral port exhaustion (`EADDRINUSE` vs reusable port)
//! - TCP `TCP_INFO` state on control/listening sockets, `shutdown(SHUT_WR)`/`shutdown(SHUT_RD)`
//!   on listening sockets, and IPv4-mapped bound TCP connect to pure IPv6 (`EAFNOSUPPORT`)
//! - Ping sockets (`IPPROTO_ICMP` / `IPPROTO_ICMPV6`): bind validation, `connect`, `IP_TOS` /
//!   `IPV6_TCLASS` / `IP_TTL` / `IPV6_HOPLIMIT` options & echo reply metadata propagation
//! - `socketpair(AF_INET, 0, 0)` returns `ESOCKTNOSUPPORT`

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, Vfs};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP, SOCK_DGRAM, SOCK_RAW, SOCK_STREAM,
    SOL_SOCKET, WaitToken, net_errno,
};
use rvisor_kernel_net::addr::SandboxId;
use rvisor_kernel_net::icmp::{IPPROTO_ICMP, IPPROTO_ICMPV6};
use rvisor_kernel_net::netlink::wire::NETLINK_ROUTE;
use rvisor_kernel_net::netlink::{NetlinkAddr, NetlinkPortTable, NetlinkSocket};
use rvisor_kernel_net::sockabi::LinuxSockAddr;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr, TcpSocketId};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

const SO_REUSEADDR: i32 = 2;
const IP_TOS: i32 = 1;
const IP_RECVTOS: i32 = 13;
const IP_RECVTTL: i32 = 12;
const IP_PKTINFO: i32 = 8;
const IPV6_TCLASS: i32 = 67;
const IPV6_RECVTCLASS: i32 = 66;
const IPV6_RECVHOPLIMIT: i32 = 51;
const IPV6_RECVPKTINFO: i32 = 49;
const TCP_INFO: i32 = 11;

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SafeTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SafeTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for SafeTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (idx, b) in buf.iter_mut().enumerate() {
            *b = (idx as u8).wrapping_mul(17).wrapping_add(3);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<SafeTestHost> = OnceLock::new();
    let h = HOST.get_or_init(SafeTestHost::new);
    let _ = init_host(h);
}

struct TestSandbox {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    fds: Arc<FdTable>,
    net: Arc<NetSubsystem>,
}

impl TestSandbox {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fds = FdTable::with_default_limit();
        let net = NetSubsystem::new_default(SandboxId::new(7, SEQ.fetch_add(1, Ordering::Relaxed)));
        net.register_with_vfs(&vfs);
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            fds,
            net,
        }
    }
}

fn new_test_stack() -> NetStack {
    static SEQ: AtomicU64 = AtomicU64::new(100);
    NetStack::new_default(SandboxId::new(7, SEQ.fetch_add(1, Ordering::Relaxed)))
}

#[test]
fn sock_raw_returns_eperm_for_inet_and_inet6() {
    let sb = TestSandbox::new();
    let err4 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET),
            SOCK_RAW,
            17,
        )
        .unwrap_err();
    assert_eq!(err4, Errno::EPERM);

    let err6 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET6),
            SOCK_RAW,
            17,
        )
        .unwrap_err();
    assert_eq!(err6, Errno::EPERM);
}

#[test]
fn socketpair_invalid_type_on_inet_returns_esocktnosupport() {
    let sb = TestSandbox::new();
    let err4 = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, i32::from(AF_INET), 0, 0)
        .unwrap_err();
    assert_eq!(err4, net_errno::ESOCKTNOSUPPORT);

    let err6 = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, i32::from(AF_INET6), 0, 0)
        .unwrap_err();
    assert_eq!(err6, net_errno::ESOCKTNOSUPPORT);

    let err_stream = sb
        .net
        .socketpair(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET),
            SOCK_STREAM,
            0,
        )
        .unwrap_err();
    assert_eq!(err_stream, net_errno::EOPNOTSUPP);
}

#[test]
fn ipv6_tclass_getsockopt_allows_zero_and_small_buffers() {
    let stack = new_test_stack();
    let id = stack.udp_socket(AF_INET6).unwrap();

    // Zero-sized setsockopt fails with EINVAL, zero-sized getsockopt succeeds with 0 bytes.
    assert_eq!(
        stack.udp_setsockopt(id, IPPROTO_IPV6, IPV6_TCLASS, &[]),
        Err(Errno::EINVAL)
    );
    let mut empty = [];
    assert_eq!(
        stack
            .udp_getsockopt(id, IPPROTO_IPV6, IPV6_TCLASS, &mut empty)
            .unwrap(),
        0
    );

    // Set a non-zero traffic class and verify 1/2/3-byte partial getsockopt copies.
    stack
        .udp_setsockopt(id, IPPROTO_IPV6, IPV6_TCLASS, &0x42i32.to_ne_bytes())
        .unwrap();
    for len in 1..=3 {
        let mut buf = vec![0xffu8; len];
        let n = stack
            .udp_getsockopt(id, IPPROTO_IPV6, IPV6_TCLASS, &mut buf)
            .unwrap();
        assert_eq!(n, len);
        assert_eq!(buf[0], 0x42);
    }
    stack.udp_close(id).unwrap();
}

#[test]
fn netlink_autobind_prefers_owner_pid_and_falls_back_to_negative_port() {
    let mut ports = NetlinkPortTable::new();
    let mut s1 = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(1)).unwrap();
    s1.set_owner_pid(42);
    let a1 = s1.bind(NetlinkAddr::default(), &mut ports).unwrap();
    assert_eq!(a1.port_id, 42);

    // Second socket with same owner PID gets a negative (high-bit set) port ID.
    let mut s2 = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(2)).unwrap();
    s2.set_owner_pid(42);
    let a2 = s2.bind(NetlinkAddr::default(), &mut ports).unwrap();
    assert_ne!(a2.port_id, 42);
    assert!((a2.port_id as i32) < 0);

    // After closing s1, a new socket with PID 42 reclaims port_id 42.
    s1.close(&mut ports);
    let mut s3 = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(3)).unwrap();
    s3.set_owner_pid(42);
    let a3 = s3.bind(NetlinkAddr::default(), &mut ports).unwrap();
    assert_eq!(a3.port_id, 42);

    s2.close(&mut ports);
    s3.close(&mut ports);
}

#[test]
fn udp_dual_stack_sendto_errors_and_unbound_local_addr() {
    let stack = new_test_stack();

    // 1. Explicitly bound pure IPv6 socket sending to IPv4-mapped -> ENETUNREACH.
    let v6 = stack.udp_socket(AF_INET6).unwrap();
    stack
        .udp_bind(v6, SocketAddr::new(IpAddrBytes::LOOPBACK_V6, 0))
        .unwrap();
    let dst_mapped = SocketAddr::new(IpAddrBytes::to_ipv6_mapped(Ipv4Addr::LOCALHOST), 9999);
    assert_eq!(
        stack.udp_sendto(v6, b"hi", Some(dst_mapped), 1).err(),
        Some(net_errno::ENETUNREACH)
    );
    stack.udp_close(v6).unwrap();

    // 2. Bound IPv4-mapped socket sending to pure IPv6 -> EAFNOSUPPORT.
    let v4m = stack.udp_socket(AF_INET6).unwrap();
    stack
        .udp_bind(
            v4m,
            SocketAddr::new(IpAddrBytes::to_ipv6_mapped(Ipv4Addr::LOCALHOST), 0),
        )
        .unwrap();
    let dst_v6 = SocketAddr::new(IpAddrBytes::LOOPBACK_V6, 9999);
    assert_eq!(
        stack.udp_sendto(v4m, b"hi", Some(dst_v6), 2).err(),
        Some(net_errno::EAFNOSUPPORT)
    );
    stack.udp_close(v4m).unwrap();

    // 3. Unbound IPv6 socket calling sendto auto-binds port while keeping local_ip == ::.
    let unbound = stack.udp_socket(AF_INET6).unwrap();
    let (n, _) = stack
        .udp_sendto(unbound, b"hello", Some(dst_mapped), 3)
        .unwrap();
    assert_eq!(n, 5);
    let local = stack.udp_getsockname(unbound).unwrap();
    assert!(local.ip.is_unspecified());
    assert_ne!(local.port, 0);
    stack.udp_close(unbound).unwrap();
}

#[test]
fn tcp_and_udp_ephemeral_exhaustion_with_reuseaddr() {
    let stack = new_test_stack();
    stack
        .set_sysctl("net/ipv4/ip_local_port_range", "50000 50001")
        .unwrap();
    let on = 1i32.to_ne_bytes();

    // TCP: bind(port=0) with SO_REUSEADDR avoids already-bound ports and returns EADDRINUSE.
    let t1 = stack.tcp_socket(AF_INET).unwrap();
    let t2 = stack.tcp_socket(AF_INET).unwrap();
    let t3 = stack.tcp_socket(AF_INET).unwrap();
    for s in [t1, t2, t3] {
        stack
            .tcp_setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on, 1)
            .unwrap();
    }
    let a1 = stack
        .tcp_bind(t1, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    let a2 = stack
        .tcp_bind(t2, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    assert_ne!(a1.port, a2.port);
    assert_eq!(
        stack.tcp_bind(t3, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0)),
        Err(net_errno::EADDRINUSE)
    );
    for s in [t1, t2, t3] {
        let _ = stack.tcp_close(s, 2);
    }

    // UDP: bind(port=0) with SO_REUSEADDR falls back to reusing an already-bound port.
    let u1 = stack.udp_socket(AF_INET).unwrap();
    let u2 = stack.udp_socket(AF_INET).unwrap();
    let u3 = stack.udp_socket(AF_INET).unwrap();
    for s in [u1, u2, u3] {
        stack
            .udp_setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on)
            .unwrap();
    }
    let ua1 = stack
        .udp_bind(u1, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    let ua2 = stack
        .udp_bind(u2, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    let ua3 = stack
        .udp_bind(u3, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    assert_ne!(ua1.port, ua2.port);
    assert!(ua3.port == ua1.port || ua3.port == ua2.port);
    for s in [u1, u2, u3] {
        stack.udp_close(s).unwrap();
    }
}

#[test]
fn tcp_control_info_state_listen_shutdown_and_v4mapped_connect_v6() {
    let stack = new_test_stack();
    let srv = stack.tcp_socket(AF_INET).unwrap();

    // Unbound control socket reports TCP_CLOSE (7).
    let mut info = [0u8; 104];
    stack
        .tcp_getsockopt(srv, IPPROTO_TCP, TCP_INFO, &mut info, 1)
        .unwrap();
    assert_eq!(info[0], 7);

    stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    stack.tcp_listen(srv, 4).unwrap();

    // Listening socket reports TCP_LISTEN (10).
    stack
        .tcp_getsockopt(srv, IPPROTO_TCP, TCP_INFO, &mut info, 2)
        .unwrap();
    assert_eq!(info[0], 10);

    // shutdown(SHUT_WR) on a listening socket succeeds and leaves it listening.
    stack.tcp_shutdown(srv, false, true, 3).unwrap();
    stack
        .tcp_getsockopt(srv, IPPROTO_TCP, TCP_INFO, &mut info, 4)
        .unwrap();
    assert_eq!(info[0], 10);

    // shutdown(SHUT_RD) stops listening, transitions TCP_INFO to TCP_CLOSE, and accept returns EINVAL.
    stack.tcp_shutdown(srv, true, false, 5).unwrap();
    stack
        .tcp_getsockopt(srv, IPPROTO_TCP, TCP_INFO, &mut info, 6)
        .unwrap();
    assert_eq!(info[0], 7);
    assert_eq!(stack.tcp_accept(srv), Err(Errno::EINVAL));
    let _ = stack.tcp_close(srv, 7);

    // Dual-stack TCP socket bound to ::ffff:127.0.0.1 connecting to ::1 -> EAFNOSUPPORT.
    let v6 = stack.tcp_socket(AF_INET6).unwrap();
    stack
        .tcp_bind(
            v6,
            SocketAddr::new(IpAddrBytes::to_ipv6_mapped(Ipv4Addr::LOCALHOST), 0),
        )
        .unwrap();
    assert_eq!(
        stack
            .tcp_connect(v6, SocketAddr::new(IpAddrBytes::LOOPBACK_V6, 8080), 8)
            .unwrap_err(),
        net_errno::EAFNOSUPPORT
    );
    let _ = stack.tcp_close(
        TcpSocketId::Control(match v6 {
            TcpSocketId::Control(id) => id,
            TcpSocketId::Conn(_) => unreachable!(),
        }),
        9,
    );
}

#[test]
fn ping_socket_bind_validation_options_and_cmsg_roundtrip() {
    let sb = TestSandbox::new();
    let on = 1i32.to_ne_bytes();

    // ICMPv4 bind validation: reject broadcast / multicast / unknown unicast with EADDRNOTAVAIL.
    let p4 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET),
            SOCK_DGRAM,
            IPPROTO_ICMP,
        )
        .unwrap();
    assert_eq!(
        sb.net.bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p4,
            &LinuxSockAddr::Inet(Ipv4Addr::BROADCAST, 0),
        ),
        Err(net_errno::EADDRNOTAVAIL)
    );
    assert_eq!(
        sb.net.bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p4,
            &LinuxSockAddr::Inet(Ipv4Addr::new(224, 0, 2, 1), 0),
        ),
        Err(net_errno::EADDRNOTAVAIL)
    );
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p4,
            IPPROTO_IP,
            IP_TOS,
            &42i32.to_ne_bytes(),
        )
        .unwrap();
    for opt in [IP_RECVTOS, IP_RECVTTL, IP_PKTINFO] {
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, p4, IPPROTO_IP, opt, &on)
            .unwrap();
    }
    let echo_req = [8u8, 0, 0, 0, 0, 0, 0, 1];
    let sent = sb
        .net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p4,
            &echo_req,
            rvisor_kernel_net::abi::MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0)),
        )
        .unwrap();
    assert_eq!(sent, 8);

    let mut rx = [0u8; 32];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p4,
            &mut rx,
            rvisor_kernel_net::abi::MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out.bytes, 8);
    assert_eq!(rx[0], 0); // ICMP_ECHOREPLY
    assert_eq!(out.extra_cmsgs.len(), 3);

    // ICMPv6 bind validation + IPV6_TCLASS / IPV6_RECVTCLASS / IPV6_RECVHOPLIMIT / IPV6_RECVPKTINFO.
    let p6 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET6),
            SOCK_DGRAM,
            IPPROTO_ICMPV6,
        )
        .unwrap();
    assert_eq!(
        sb.net.bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        ),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.net.bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            &LinuxSockAddr::Inet6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1), 0, 0, 0),
        ),
        Err(Errno::EINVAL)
    );
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0),
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            IPPROTO_IPV6,
            IPV6_TCLASS,
            &42i32.to_ne_bytes(),
        )
        .unwrap();
    for opt in [IPV6_RECVTCLASS, IPV6_RECVHOPLIMIT, IPV6_RECVPKTINFO] {
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, p6, IPPROTO_IPV6, opt, &on)
            .unwrap();
    }
    let echo6_req = [128u8, 0, 0, 0, 0, 0, 0, 1];
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0),
        )
        .unwrap();
    let sent6 = sb
        .net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            &echo6_req,
            rvisor_kernel_net::abi::MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    assert_eq!(sent6, 8);
    let out6 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            p6,
            &mut rx,
            rvisor_kernel_net::abi::MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out6.bytes, 8);
    assert_eq!(rx[0], 129); // ICMP6_ECHO_REPLY
    assert_eq!(out6.extra_cmsgs.len(), 3);
}
