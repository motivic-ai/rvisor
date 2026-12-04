#![forbid(unsafe_code)]

//! Wave 8b Slice 3 conformance regression tests covering:
//! 1. IPv6 multicast socket options (`IPV6_MULTICAST_IF`, `IPV6_MULTICAST_HOPS`,
//!    `IPV6_MULTICAST_LOOP`, `IPV6_ADD_MEMBERSHIP`, `IPV6_DROP_MEMBERSHIP`).
//! 2. End-to-end IPv6 UDP multicast send/receive, fanout, `IPV6_MULTICAST_LOOP`
//!    suppression, `IPV6_MULTICAST_HOPS`, `IPV6_RECVHOPLIMIT`, and `IPV6_HOPLIMIT`
//!    cmsg override.
//! 3. Strict `sendmsg` IP/IPv6 cmsg validation (`IP_TTL`, `IPV6_HOPLIMIT`,
//!    `IPV6_TCLASS`, `IP_PKTINFO`, `IPV6_PKTINFO`).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, Vfs};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, Errno, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_UDP, MsgFlags, PeerCredentials,
    SOCK_DGRAM, SOL_SOCKET, net_errno,
};
use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::sockabi::{LinuxCmsg, LinuxSockAddr, SOCK_NONBLOCK};
use rvisor_kernel_net::vfs_seam::{NetSubsystem, SendMsgControl};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

const SO_REUSEADDR: i32 = 2;

const IP_TTL: i32 = 2;
const IP_PKTINFO: i32 = 8;

const IPV6_MULTICAST_IF: i32 = 17;
const IPV6_MULTICAST_HOPS: i32 = 18;
const IPV6_MULTICAST_LOOP: i32 = 19;
const IPV6_ADD_MEMBERSHIP: i32 = 20;
const IPV6_DROP_MEMBERSHIP: i32 = 21;
const IPV6_PKTINFO: i32 = 50;
const IPV6_RECVHOPLIMIT: i32 = 51;
const IPV6_HOPLIMIT: i32 = 52;
const IPV6_TCLASS: i32 = 67;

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
    fn new(seq: u64) -> Self {
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let _fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        let net = NetSubsystem::new_default(JobId::new(8, seq));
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

    fn udp_socket(&self, domain: u16) -> u32 {
        self.net
            .socket(
                &self.vfs,
                &self.thread,
                &self.fds,
                i32::from(domain),
                SOCK_DGRAM | SOCK_NONBLOCK,
                IPPROTO_UDP,
            )
            .unwrap()
    }

    fn setsockopt(&self, fd: u32, level: i32, optname: i32, val: &[u8]) -> Result<(), Errno> {
        self.net
            .setsockopt(&self.vfs, &self.thread, &self.fds, fd, level, optname, val)
    }

    fn getsockopt(
        &self,
        fd: u32,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        self.net
            .getsockopt(&self.vfs, &self.thread, &self.fds, fd, level, optname, out)
    }

    fn setsockopt_i32(&self, fd: u32, level: i32, optname: i32, v: i32) -> Result<(), Errno> {
        self.setsockopt(fd, level, optname, &v.to_ne_bytes())
    }

    fn getsockopt_i32(&self, fd: u32, level: i32, optname: i32) -> Result<i32, Errno> {
        let mut buf = [0u8; 4];
        let n = self.getsockopt(fd, level, optname, &mut buf)?;
        assert_eq!(n, 4);
        Ok(i32::from_ne_bytes(buf))
    }

    fn close(&self, fd: u32) {
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
    }
}

fn encode_ipv6_mreq(group: Ipv6Addr, ifindex: u32) -> [u8; 20] {
    let mut buf = [0u8; 20];
    buf[0..16].copy_from_slice(&group.octets());
    buf[16..20].copy_from_slice(&ifindex.to_ne_bytes());
    buf
}

fn encode_ip_pktinfo(ifindex: i32, spec_dst: Ipv4Addr, addr: Ipv4Addr) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0..4].copy_from_slice(&ifindex.to_ne_bytes());
    buf[4..8].copy_from_slice(&spec_dst.octets());
    buf[8..12].copy_from_slice(&addr.octets());
    buf
}

fn encode_ipv6_pktinfo(addr: Ipv6Addr, ifindex: u32) -> [u8; 20] {
    let mut buf = [0u8; 20];
    buf[0..16].copy_from_slice(&addr.octets());
    buf[16..20].copy_from_slice(&ifindex.to_ne_bytes());
    buf
}

#[test]
fn ipv6_multicast_if_sockopt() {
    let sb = TestSandbox::new(1);
    let fd6 = sb.udp_socket(AF_INET6);
    let fd4 = sb.udp_socket(AF_INET);

    // Default is 0.
    assert_eq!(
        sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_IF)
            .unwrap(),
        0
    );

    // Valid ifindices: 1 (lo), 2 (eth0), 0 (default).
    for idx in [1, 2, 0] {
        sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_IF, idx)
            .unwrap();
        assert_eq!(
            sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_IF)
                .unwrap(),
            idx
        );
    }

    // Unknown or negative ifindex -> ENODEV.
    for bad in [-1, -42, 3, 99] {
        assert_eq!(
            sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_IF, bad),
            Err(Errno::ENODEV)
        );
    }

    // Short buffers -> EINVAL.
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_MULTICAST_IF, &[0u8; 2]),
        Err(Errno::EINVAL)
    );
    let mut short = [0u8; 2];
    assert_eq!(
        sb.getsockopt(fd6, IPPROTO_IPV6, IPV6_MULTICAST_IF, &mut short),
        Err(Errno::EINVAL)
    );

    // AF_INET socket -> EOPNOTSUPP.
    assert_eq!(
        sb.getsockopt_i32(fd4, IPPROTO_IPV6, IPV6_MULTICAST_IF),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.setsockopt_i32(fd4, IPPROTO_IPV6, IPV6_MULTICAST_IF, 1),
        Err(net_errno::EOPNOTSUPP)
    );
}

#[test]
fn ipv6_multicast_hops_sockopt() {
    let sb = TestSandbox::new(2);
    let fd6 = sb.udp_socket(AF_INET6);
    let fd4 = sb.udp_socket(AF_INET);

    // Default is 1.
    assert_eq!(
        sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS)
            .unwrap(),
        1
    );

    // Valid values 0..=255.
    for hops in [0, 1, 17, 255] {
        sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, hops)
            .unwrap();
        assert_eq!(
            sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS)
                .unwrap(),
            hops
        );
    }

    // -1 resets to default (1).
    sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, -1)
        .unwrap();
    assert_eq!(
        sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS)
            .unwrap(),
        1
    );

    // Out-of-range -> EINVAL.
    for bad in [-2, -100, 256, 1000] {
        assert_eq!(
            sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, bad),
            Err(Errno::EINVAL)
        );
    }

    // Short buffers -> EINVAL.
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, &[1u8; 3]),
        Err(Errno::EINVAL)
    );
    let mut short = [0u8; 3];
    assert_eq!(
        sb.getsockopt(fd6, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, &mut short),
        Err(Errno::EINVAL)
    );

    // AF_INET socket -> EOPNOTSUPP.
    assert_eq!(
        sb.getsockopt_i32(fd4, IPPROTO_IPV6, IPV6_MULTICAST_HOPS),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.setsockopt_i32(fd4, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, 5),
        Err(net_errno::EOPNOTSUPP)
    );
}

#[test]
fn ipv6_multicast_loop_sockopt() {
    let sb = TestSandbox::new(3);
    let fd6 = sb.udp_socket(AF_INET6);
    let fd4 = sb.udp_socket(AF_INET);

    // Default is 1 (enabled).
    assert_eq!(
        sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP)
            .unwrap(),
        1
    );

    // Disable -> 0; nonzero -> 1.
    sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, 0)
        .unwrap();
    assert_eq!(
        sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP)
            .unwrap(),
        0
    );
    sb.setsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, 7)
        .unwrap();
    assert_eq!(
        sb.getsockopt_i32(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP)
            .unwrap(),
        1
    );

    // Short buffers -> EINVAL.
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, &[1u8]),
        Err(Errno::EINVAL)
    );
    let mut short = [0u8; 2];
    assert_eq!(
        sb.getsockopt(fd6, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, &mut short),
        Err(Errno::EINVAL)
    );

    // AF_INET socket -> EOPNOTSUPP.
    assert_eq!(
        sb.getsockopt_i32(fd4, IPPROTO_IPV6, IPV6_MULTICAST_LOOP),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.setsockopt_i32(fd4, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, 0),
        Err(net_errno::EOPNOTSUPP)
    );
}

#[test]
fn ipv6_membership_sockopt_validation() {
    let sb = TestSandbox::new(4);
    let fd6 = sb.udp_socket(AF_INET6);
    let fd4 = sb.udp_socket(AF_INET);

    let group: Ipv6Addr = "ff02::1234".parse().unwrap();
    let unicast: Ipv6Addr = "2001:db8::1".parse().unwrap();

    // Write-only: getsockopt returns ENOPROTOOPT.
    let mut out = [0u8; 20];
    assert_eq!(
        sb.getsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mut out),
        Err(net_errno::ENOPROTOOPT)
    );
    assert_eq!(
        sb.getsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mut out),
        Err(net_errno::ENOPROTOOPT)
    );

    // Short buffer (< 20 bytes) -> EINVAL.
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &[0u8; 19]),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &[0u8; 19]),
        Err(Errno::EINVAL)
    );

    // Non-multicast group -> EINVAL.
    let bad_group = encode_ipv6_mreq(unicast, 0);
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &bad_group),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &bad_group),
        Err(Errno::EINVAL)
    );

    // Unknown ifindex -> ENODEV.
    for bad_if in [3u32, 99, u32::MAX] {
        let mreq = encode_ipv6_mreq(group, bad_if);
        assert_eq!(
            sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq),
            Err(Errno::ENODEV)
        );
        assert_eq!(
            sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq),
            Err(Errno::ENODEV)
        );
    }

    // AF_INET socket -> EOPNOTSUPP.
    let mreq0 = encode_ipv6_mreq(group, 0);
    assert_eq!(
        sb.setsockopt(fd4, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq0),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.setsockopt(fd4, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq0),
        Err(net_errno::EOPNOTSUPP)
    );

    // Drop before add -> EADDRNOTAVAIL.
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq0),
        Err(net_errno::EADDRNOTAVAIL)
    );

    // Add on default ifindex (0 -> resolved to 2), then duplicate on 0 or 2 -> EADDRINUSE.
    sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq0)
        .unwrap();
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq0),
        Err(net_errno::EADDRINUSE)
    );
    let mreq2 = encode_ipv6_mreq(group, 2);
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq2),
        Err(net_errno::EADDRINUSE)
    );

    // Same group on distinct interface (1 = lo) succeeds independently.
    let mreq1 = encode_ipv6_mreq(group, 1);
    sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq1)
        .unwrap();

    // Drop both memberships, then dropping again returns EADDRNOTAVAIL.
    sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq2)
        .unwrap();
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq0),
        Err(net_errno::EADDRNOTAVAIL)
    );
    sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq1)
        .unwrap();
    assert_eq!(
        sb.setsockopt(fd6, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq1),
        Err(net_errno::EADDRNOTAVAIL)
    );
}

#[test]
fn ipv6_udp_multicast_send_recv_loop_and_hops() {
    let sb = TestSandbox::new(5);
    let group: Ipv6Addr = "ff02::2345".parse().unwrap();

    let rx1 = sb.udp_socket(AF_INET6);
    let rx2 = sb.udp_socket(AF_INET6);
    let tx = sb.udp_socket(AF_INET6);

    sb.setsockopt_i32(rx1, SOL_SOCKET, SO_REUSEADDR, 1).unwrap();
    sb.setsockopt_i32(rx2, SOL_SOCKET, SO_REUSEADDR, 1).unwrap();
    sb.setsockopt_i32(rx1, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, 1)
        .unwrap();

    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &LinuxSockAddr::Inet6(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        )
        .unwrap();
    let port = match sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rx1)
        .unwrap()
    {
        LinuxSockAddr::Inet6(_, p, _, _) => p,
        other => panic!("unexpected getsockname: {other:?}"),
    };
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &LinuxSockAddr::Inet6(Ipv6Addr::UNSPECIFIED, port, 0, 0),
        )
        .unwrap();

    let mreq = encode_ipv6_mreq(group, 0);
    sb.setsockopt(rx1, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq)
        .unwrap();
    let dst = LinuxSockAddr::Inet6(group, port, 0, 0);

    // 1. Default IPV6_MULTICAST_HOPS (1) + IPV6_MULTICAST_LOOP (1) -> both receivers get packet.
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"mcast-default",
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();

    let mut buf = [0u8; 64];
    let r1 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"mcast-default");
    let hl1 = r1.extra_cmsgs.iter().find_map(|c| match c {
        LinuxCmsg::Raw {
            level: 41,
            cmsg_type: 52,
            data,
        } if data.len() == 4 => Some(i32::from_ne_bytes(data[..4].try_into().unwrap())),
        _ => None,
    });
    assert_eq!(hl1, Some(1));

    let r2 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r2.bytes], b"mcast-default");

    // 2. IPV6_MULTICAST_HOPS = 17 reflected via IPV6_RECVHOPLIMIT.
    sb.setsockopt_i32(tx, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, 17)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"mcast-hops17",
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    let r1 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"mcast-hops17");
    let hl2 = r1.extra_cmsgs.iter().find_map(|c| match c {
        LinuxCmsg::Raw {
            level: 41,
            cmsg_type: 52,
            data,
        } if data.len() == 4 => Some(i32::from_ne_bytes(data[..4].try_into().unwrap())),
        _ => None,
    });
    assert_eq!(hl2, Some(17));
    // Drain rx2.
    let _ = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();

    // 3. Per-packet IPV6_HOPLIMIT cmsg overrides IPV6_MULTICAST_HOPS.
    let ctrl = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IPV6,
        cmsg_type: IPV6_HOPLIMIT,
        data: 9i32.to_ne_bytes().to_vec(),
    }])
    .unwrap();
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"mcast-cmsg9",
            Some(&dst),
            &ctrl,
            MsgFlags::EMPTY,
            PeerCredentials::default(),
        )
        .unwrap();
    let r1 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"mcast-cmsg9");
    let hl3 = r1.extra_cmsgs.iter().find_map(|c| match c {
        LinuxCmsg::Raw {
            level: 41,
            cmsg_type: 52,
            data,
        } if data.len() == 4 => Some(i32::from_ne_bytes(data[..4].try_into().unwrap())),
        _ => None,
    });
    assert_eq!(hl3, Some(9));
    let _ = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();

    // 4. IPV6_MULTICAST_LOOP = 0 suppresses local loopback delivery (packet goes to egress TX).
    sb.setsockopt_i32(tx, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, 0)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"mcast-noloop",
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    assert_eq!(
        sb.net.recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &mut buf,
            MsgFlags::EMPTY,
            0
        ),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        sb.net.recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &mut buf,
            MsgFlags::EMPTY,
            0
        ),
        Err(Errno::EAGAIN)
    );
    assert!(
        sb.net.stack().has_pending_tx(),
        "loop=0 multicast frame should be queued on external TX"
    );

    // 5. Re-enable IPV6_MULTICAST_LOOP, drop membership -> delivery stops.
    sb.setsockopt_i32(tx, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, 1)
        .unwrap();
    sb.setsockopt(rx1, IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP, &mreq)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"mcast-dropped",
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    assert_eq!(
        sb.net.recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx1,
            &mut buf,
            MsgFlags::EMPTY,
            0
        ),
        Err(Errno::EAGAIN)
    );
    assert_eq!(
        sb.net.recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &mut buf,
            MsgFlags::EMPTY,
            0
        ),
        Err(Errno::EAGAIN)
    );

    // 6. Re-join on rx1, then close rx1 -> close() clears mcast_groups_v6 so rx2 stops receiving.
    sb.setsockopt(rx1, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, &mreq)
        .unwrap();
    sb.close(rx1);
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx,
            b"mcast-after-close",
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    assert_eq!(
        sb.net.recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx2,
            &mut buf,
            MsgFlags::EMPTY,
            0
        ),
        Err(Errno::EAGAIN)
    );
}

#[test]
fn sendmsg_cmsg_validation() {
    // 1. IP_TTL exact 4-byte length check.
    let ok_ttl = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IP,
        cmsg_type: IP_TTL,
        data: 32i32.to_ne_bytes().to_vec(),
    }])
    .unwrap();
    assert_eq!(ok_ttl.ip_ttl, Some(32));

    for bad_len in [0usize, 1, 2, 3, 5, 8] {
        let mut data = vec![0u8; bad_len];
        if bad_len >= 4 {
            data[..4].copy_from_slice(&32i32.to_ne_bytes());
        }
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IP,
                cmsg_type: IP_TTL,
                data,
            }]),
            Err(Errno::EINVAL),
            "IP_TTL with len={bad_len} must fail with EINVAL"
        );
    }
    for bad_val in [0i32, -1, 256] {
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IP,
                cmsg_type: IP_TTL,
                data: bad_val.to_ne_bytes().to_vec(),
            }]),
            Err(Errno::EINVAL)
        );
    }

    // 2. IPV6_HOPLIMIT exact 4-byte length check.
    let ok_hl = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IPV6,
        cmsg_type: IPV6_HOPLIMIT,
        data: 12i32.to_ne_bytes().to_vec(),
    }])
    .unwrap();
    assert_eq!(ok_hl.ipv6_hoplimit, Some(12));
    let reset_hl = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IPV6,
        cmsg_type: IPV6_HOPLIMIT,
        data: (-1i32).to_ne_bytes().to_vec(),
    }])
    .unwrap();
    assert_eq!(reset_hl.ipv6_hoplimit, None);

    for bad_len in [0usize, 1, 2, 3, 5, 8] {
        let mut data = vec![0u8; bad_len];
        if bad_len >= 4 {
            data[..4].copy_from_slice(&12i32.to_ne_bytes());
        }
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IPV6,
                cmsg_type: IPV6_HOPLIMIT,
                data,
            }]),
            Err(Errno::EINVAL),
            "IPV6_HOPLIMIT with len={bad_len} must fail with EINVAL"
        );
    }
    for bad_val in [-2i32, 256] {
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IPV6,
                cmsg_type: IPV6_HOPLIMIT,
                data: bad_val.to_ne_bytes().to_vec(),
            }]),
            Err(Errno::EINVAL)
        );
    }

    // 3. IPV6_TCLASS exact 4-byte length check.
    let ok_tc = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IPV6,
        cmsg_type: IPV6_TCLASS,
        data: 0x28i32.to_ne_bytes().to_vec(),
    }])
    .unwrap();
    assert_eq!(ok_tc.ipv6_tclass, Some(0x28));

    for bad_len in [0usize, 1, 2, 3, 5, 8] {
        let mut data = vec![0u8; bad_len];
        if bad_len >= 4 {
            data[..4].copy_from_slice(&0x28i32.to_ne_bytes());
        }
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IPV6,
                cmsg_type: IPV6_TCLASS,
                data,
            }]),
            Err(Errno::EINVAL),
            "IPV6_TCLASS with len={bad_len} must fail with EINVAL"
        );
    }
    for bad_val in [-2i32, 256] {
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IPV6,
                cmsg_type: IPV6_TCLASS,
                data: bad_val.to_ne_bytes().to_vec(),
            }]),
            Err(Errno::EINVAL)
        );
    }

    // 4. IP_PKTINFO (exact 12 bytes, ifindex 0/1/2).
    for valid_if in [0, 1, 2] {
        let pkt = encode_ip_pktinfo(valid_if, Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED);
        let ctrl = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
            level: IPPROTO_IP,
            cmsg_type: IP_PKTINFO,
            data: pkt.to_vec(),
        }])
        .unwrap();
        assert_eq!(
            ctrl.ip_pktinfo,
            Some((
                valid_if,
                Ipv4Addr::LOCALHOST.octets(),
                Ipv4Addr::UNSPECIFIED.octets()
            ))
        );
        assert!(ctrl.has_ip_overrides());
    }
    for bad_len in [0usize, 4, 11, 13, 16] {
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IP,
                cmsg_type: IP_PKTINFO,
                data: vec![0u8; bad_len],
            }]),
            Err(Errno::EINVAL),
            "IP_PKTINFO with len={bad_len} must fail with EINVAL"
        );
    }
    for bad_if in [-1, 3, 99] {
        let pkt = encode_ip_pktinfo(bad_if, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IP,
                cmsg_type: IP_PKTINFO,
                data: pkt.to_vec(),
            }]),
            Err(Errno::ENODEV),
            "IP_PKTINFO with ifindex={bad_if} must fail with ENODEV"
        );
    }

    // 5. IPV6_PKTINFO (exact 20 bytes, ifindex 0/1/2).
    for valid_if in [0u32, 1, 2] {
        let pkt = encode_ipv6_pktinfo(Ipv6Addr::LOCALHOST, valid_if);
        let ctrl = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
            level: IPPROTO_IPV6,
            cmsg_type: IPV6_PKTINFO,
            data: pkt.to_vec(),
        }])
        .unwrap();
        assert_eq!(
            ctrl.ipv6_pktinfo,
            Some((Ipv6Addr::LOCALHOST.octets(), valid_if))
        );
        assert!(ctrl.has_ip_overrides());
    }
    for bad_len in [0usize, 16, 19, 21, 24] {
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IPV6,
                cmsg_type: IPV6_PKTINFO,
                data: vec![0u8; bad_len],
            }]),
            Err(Errno::EINVAL),
            "IPV6_PKTINFO with len={bad_len} must fail with EINVAL"
        );
    }
    for bad_if in [3u32, 99, u32::MAX] {
        let pkt = encode_ipv6_pktinfo(Ipv6Addr::UNSPECIFIED, bad_if);
        assert_eq!(
            SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
                level: IPPROTO_IPV6,
                cmsg_type: IPV6_PKTINFO,
                data: pkt.to_vec(),
            }]),
            Err(Errno::ENODEV),
            "IPV6_PKTINFO with ifindex={bad_if} must fail with ENODEV"
        );
    }

    // 6. End-to-end sendmsg with valid IP_PKTINFO and IPV6_PKTINFO on loopback UDP.
    let sb = TestSandbox::new(6);
    let rx4 = sb.udp_socket(AF_INET);
    let tx4 = sb.udp_socket(AF_INET);
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0),
        )
        .unwrap();
    let p4 = match sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rx4)
        .unwrap()
    {
        LinuxSockAddr::Inet(_, p) => p,
        other => panic!("unexpected getsockname: {other:?}"),
    };
    let ctrl4 = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IP,
        cmsg_type: IP_PKTINFO,
        data: encode_ip_pktinfo(1, Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED).to_vec(),
    }])
    .unwrap();
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx4,
            b"pktinfo-v4",
            Some(&LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, p4)),
            &ctrl4,
            MsgFlags::EMPTY,
            PeerCredentials::default(),
        )
        .unwrap();
    let mut buf = [0u8; 32];
    let r4 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx4,
            &mut buf,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(&buf[..r4.bytes], b"pktinfo-v4");

    let rx6 = sb.udp_socket(AF_INET6);
    let tx6 = sb.udp_socket(AF_INET6);
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0),
        )
        .unwrap();
    let p6 = match sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, rx6)
        .unwrap()
    {
        LinuxSockAddr::Inet6(_, p, _, _) => p,
        other => panic!("unexpected getsockname: {other:?}"),
    };
    let ctrl6 = SendMsgControl::from_cmsgs(&[LinuxCmsg::Raw {
        level: IPPROTO_IPV6,
        cmsg_type: IPV6_PKTINFO,
        data: encode_ipv6_pktinfo(Ipv6Addr::LOCALHOST, 1).to_vec(),
    }])
    .unwrap();
    sb.net
        .sendmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            tx6,
            b"pktinfo-v6",
            Some(&LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, p6, 0, 0)),
            &ctrl6,
            MsgFlags::EMPTY,
            PeerCredentials::default(),
        )
        .unwrap();
    let r6 = sb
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
    assert_eq!(&buf[..r6.bytes], b"pktinfo-v6");
}
