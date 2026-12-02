#![forbid(unsafe_code)]

//! End-to-end integration tests for the `rvisor-kernel-net` <-> `rvisor-kernel-fs`
//! VFS socket seam (Issue #13 Part 1):
//! 1. Full `AF_INET` & `AF_INET6` TCP client/server + dual-stack through `Vfs` + `FdTable`
//! 2. `AF_INET` & `AF_INET6` UDP + ICMP ping sockets through `Vfs` + `FdTable`
//! 3. `AF_UNIX` `socketpair`, named/abstract `bind`/`connect`/`accept4`, `SCM_RIGHTS` FD
//!    passing with `FileDescriptionTable::pin_counts` external/inflight accounting, and
//!    `SCM_CREDENTIALS`
//! 4. `AF_NETLINK` (`NETLINK_ROUTE`) `RTM_GETLINK` / `RTM_GETADDR` / `RTM_GETROUTE` and
//!    `SIOCGIF*` interface ioctls
//! 5. `ReadinessListener` wakeup delivery on RX, peer close, `tx_waker` + NIC RX/TX, and
//!    `NetSubsystem::on_clone` (proving callbacks fire strictly outside all locks)
//! 6. `/proc/net/*` and `/proc/sys/net/*` read & write through real `vfs.open`/`read`/`write`
//! 7. `sockabi` binary wire codecs, truncation semantics, and `cmsghdr` alignment

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLLERR, EPOLLET, EPOLLHUP, EPOLLIN, EPOLLRDHUP,
    EpollEvent, EpollWaitOutcome, FD_CLOEXEC, FdTable, MemFs, MountFlags, OpenFlags, PollEvents,
    ReadinessListener, S_IFMT, S_IFSOCK, SeekFrom, Vfs,
};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, Errno, IPPROTO_TCP, IPPROTO_UDP, MsgFlags,
    PeerCredentials, SCM_MAX_FD, SOCK_DGRAM, SOCK_SEQPACKET, SOCK_STREAM, SOL_SOCKET, ShutdownHow,
    net_errno,
};
use rvisor_kernel_net::addr::SandboxId;
use rvisor_kernel_net::icmp::IPPROTO_ICMP;
use rvisor_kernel_net::iface::{ETH0_IFINDEX, IFF_LOOPBACK, IFF_UP, LO_IFINDEX};
use rvisor_kernel_net::netlink::wire::{
    NETLINK_ROUTE, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_DONE, NlMsgHeader, RTM_GETADDR, RTM_GETLINK,
    RTM_GETROUTE, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE, parse_netlink_messages,
};
use rvisor_kernel_net::sockabi::{
    CMSG_HDR_LEN, FIONBIO, FIONREAD, IFREQ_LEN, LinuxCmsg, LinuxIovec, LinuxMsgHdr, LinuxSockAddr,
    SIOCGIFADDR, SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX, SIOCGIFMTU, SIOCGIFNETMASK,
    SOCK_CLOEXEC, SOCK_NONBLOCK, abi_errno_to_net, cmsg_align, cmsg_space, decode_accept4_flags,
    decode_cmsgs, decode_sock_type, decode_sockaddr, encode_cmsgs, encode_sockaddr,
    max_rights_for_cmsg_buf, net_errno_to_abi,
};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::unix::types::UnixAddr;
use rvisor_kernel_net::vfs_seam::{NetSubsystem, SendMsgControl};
use rvisor_kernel_net::wire::icmp::ICMPV4_ECHO_REQUEST;
use rvisor_kernel_net::wire::nic::VecTxSink;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{ClockId, Deadline, TaskHandleSet};

// ---------------------------------------------------------------------------
// 100% safe `#![forbid(unsafe_code)]` Rule-H1 TestHost
// ---------------------------------------------------------------------------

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
    fs_ctx: Handle<FsContext>,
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
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        let net = NetSubsystem::new_default(SandboxId::new(1, seq));
        net.register_with_vfs(&vfs);
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            fs_ctx,
            fds,
            net,
        }
    }
}

fn read_all_path(sb: &TestSandbox, path: &[u8]) -> String {
    let fd = sb
        .vfs
        .open(&sb.thread, sb.fs_ctx, &sb.fds, path, OpenFlags::RDONLY, 0)
        .unwrap();
    let mut out = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = sb.vfs.read(&sb.thread, &sb.fds, fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    String::from_utf8(out).unwrap()
}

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
        Err(net_errno::ENOTSOCK)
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
        Err(net_errno::ENOTCONN)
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
        Err(net_errno::ENOTCONN)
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
        Err(net_errno::ENOTCONN)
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
// 4. AF_NETLINK (NETLINK_ROUTE) & SIOCGIF* interface ioctls
// ===========================================================================

fn build_rtnetlink_dump_req(msg_type: u16, seq: u32, family: u8) -> Vec<u8> {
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
        Err(net_errno::EINPROGRESS)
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
    let reset_count = sb.net.on_clone(SandboxId::new(1, 999));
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
    // Errno lossless conversion across standard & socket errnos
    for e in [
        Errno::EPERM,
        Errno::EBADF,
        Errno::EAGAIN,
        Errno::EINVAL,
        net_errno::ENOTSOCK,
        net_errno::EADDRINUSE,
        net_errno::ECONNRESET,
        net_errno::EISCONN,
        net_errno::ENOTCONN,
        net_errno::EINPROGRESS,
    ] {
        let abi = net_errno_to_abi(e);
        assert_eq!(abi_errno_to_net(abi), e);
    }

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
    assert_eq!(
        decode_sockaddr(&[99, 0, 0, 0]),
        Err(net_errno::EAFNOSUPPORT)
    );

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
    let net = NetSubsystem::new_default(SandboxId::new(2, 1));
    net.set_clock(Some(Arc::new(|| 123_456)));
    assert_eq!(net.now_us(), 123_456);
    net.set_clock(None);
    let _ = NetStack::new_default(SandboxId::new(2, 2));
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
        let reset = net_bg.on_clone(SandboxId::new(1, 2008));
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
        Err(net_errno::EADDRINUSE)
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
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, a, 263, 16, &opt),
        Err(net_errno::EOPNOTSUPP)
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
        Err(net_errno::ENOTCONN)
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
        Err(net_errno::ECONNREFUSED)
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
        Err(net_errno::ECONNREFUSED)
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
        Err(net_errno::ECONNREFUSED),
        "loopback connect to closed port must fail with ECONNREFUSED, not Ok(())"
    );
    sb.vfs.close(&sb.thread, &sb.fds, lo_cli).unwrap();

    // 2. Concurrent external refusal: the RX pump delivers the peer's RST|ACK right
    //    after maybe_wake_tx() flushes the SYN and before connect_with_creds reads
    //    tcp_state(). This models the race observed in worker_net where connect()
    //    returned 0 and the subsequent write() failed with ECONNREFUSED.
    let peer = NetSubsystem::new_default(SandboxId::new(1, 9002));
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
        Err(net_errno::ECONNREFUSED),
        "external connect refused by peer RST before state check must fail with ECONNREFUSED"
    );
    sb.net.set_tx_waker(None);
    sb.vfs.close(&sb.thread, &sb.fds, ext_cli).unwrap();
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
        Err(net_errno::ENOTCONN)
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
        Err(net_errno::ENOTCONN)
    );

    sb.vfs.close(&sb.thread, &sb.fds, c).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, peer).unwrap();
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
        Err(net_errno::ENOTCONN)
    );

    for fd in [acc, cli, srv] {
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
        Err(net_errno::EOPNOTSUPP)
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

// ---------------------------------------------------------------------------
// Listening abstract AF_UNIX socket snapshot & restore through VfsSnapshot
// ---------------------------------------------------------------------------

fn new_restored_net_sandbox(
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
    let net = NetSubsystem::new_default(SandboxId::new(1, seq));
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
            assert_eq!(&data[..4], b"UXL2");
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
fn unix_snapshot_refuses_non_listening_abstract_states() {
    let assert_refused = |sb: &TestSandbox, expected_fd: u32, expected_substr: &str| {
        let err = rvisor_kernel_fs::VfsSnapshot::capture(
            &sb.vfs,
            &sb.thread,
            &[(1, sb.fs_ctx)],
            &[(1, &sb.fds)],
        )
        .unwrap_err();
        match err {
            rvisor_kernel_fs::VfsSnapshotError::UnsupportedFileKind { kind, fd, detail } => {
                assert_eq!(kind, rvisor_kernel_fs::FileKind::UNIX_SOCKET);
                assert_eq!(fd, Some(expected_fd));
                assert!(
                    detail.contains(expected_substr),
                    "expected detail containing {expected_substr:?}, got {detail:?}"
                );
            }
            other => panic!("expected UnsupportedFileKind, got {other:?}"),
        }
    };

    // 1. Connected pair (socketpair).
    {
        let sb = TestSandbox::new(710);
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
        assert_refused(&sb, a, "connected");
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    }

    // 2. Listening abstract socket with a pending connection in accept queue.
    {
        let sb = TestSandbox::new(711);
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
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"pending-listener").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        let client = sb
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
        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, client, &addr)
            .unwrap();
        assert_refused(&sb, listener, "pending connections");
        sb.vfs.close(&sb.thread, &sb.fds, client).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 3. Path-bound listening socket.
    {
        let sb = TestSandbox::new(712);
        let listener = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::pathname(b"/sock_test").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        assert_refused(&sb, listener, "path-bound");
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 4. Datagram socket (bound to abstract name).
    {
        let sb = TestSandbox::new(713);
        let dgram = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"dgram-sock").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, dgram, &addr)
            .unwrap();
        assert_refused(&sb, dgram, "datagram");
        sb.vfs.close(&sb.thread, &sb.fds, dgram).unwrap();
    }

    // 5. Unbound socket.
    {
        let sb = TestSandbox::new(714);
        let sock = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        assert_refused(&sb, sock, "unbound");
        sb.vfs.close(&sb.thread, &sb.fds, sock).unwrap();
    }

    // 6. Bound abstract socket not listening.
    {
        let sb = TestSandbox::new(715);
        let sock = sb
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
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"bound-not-listening").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, sock, &addr)
            .unwrap();
        assert_refused(&sb, sock, "non-listening");
        sb.vfs.close(&sb.thread, &sb.fds, sock).unwrap();
    }

    // 7. Listening abstract socket in flight over SCM_RIGHTS via VFS seam (FileDescription inflight_count > 0).
    {
        let sb = TestSandbox::new(716);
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
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"inflight-listener").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        let (a, b) = sb
            .net
            .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        sb.net
            .sendmsg(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                a,
                b"x",
                None,
                &SendMsgControl {
                    rights_fds: vec![listener as i32],
                    creds: None,
                    ..SendMsgControl::default()
                },
                MsgFlags::EMPTY,
                PeerCredentials::default(),
            )
            .unwrap();
        assert_refused(&sb, listener, "in flight");
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 8. Listening abstract socket in flight over SCM_RIGHTS in UnixTable (ep.refs.inflight_refs > 0).
    {
        let table = rvisor_kernel_net::unix::UnixTable::new();
        let listener = table
            .socket(
                rvisor_kernel_net::unix::types::UnixSockType::SeqPacket,
                PeerCredentials::default(),
            )
            .unwrap();
        table
            .bind(
                listener,
                UnixAddr::abstract_name(b"table-inflight").unwrap(),
            )
            .unwrap();
        table
            .listen(listener, 4, PeerCredentials::default())
            .unwrap();
        let (a, b) = table
            .socketpair(
                rvisor_kernel_net::unix::types::UnixSockType::Stream,
                PeerCredentials::default(),
            )
            .unwrap();
        let mut deferred = rvisor_kernel_net::abi::DeferredActions::new();
        table
            .sendmsg(
                a,
                b"x",
                None,
                rvisor_kernel_net::unix::types::SendControl {
                    rights: vec![rvisor_kernel_net::abi::FdHandle::unix(listener)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                PeerCredentials::default(),
                &mut deferred,
            )
            .unwrap();
        let err = table
            .capture_listening_abstract_snapshot(listener)
            .unwrap_err();
        assert!(err.contains("in flight"), "unexpected err: {err}");
        let _ = table.close(a, &mut deferred);
        let _ = table.close(b, &mut deferred);
        let _ = table.close(listener, &mut deferred);
    }

    // 9. Listening abstract socket with shutdown applied (SHUT_RD and SHUT_WR).
    for (seq, how) in [(717, ShutdownHow::Read), (718, ShutdownHow::Write)] {
        let sb = TestSandbox::new(seq);
        let listener = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"shut-listener").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        sb.net
            .shutdown(&sb.vfs, &sb.thread, &sb.fds, listener, how)
            .unwrap();
        assert_refused(&sb, listener, "shutdown");
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 10. Listening abstract socket with active blocker pin.
    {
        let table = rvisor_kernel_net::unix::UnixTable::new();
        let listener = table
            .socket(
                rvisor_kernel_net::unix::types::UnixSockType::Stream,
                PeerCredentials::default(),
            )
            .unwrap();
        table
            .bind(
                listener,
                UnixAddr::abstract_name(b"pinned-listener").unwrap(),
            )
            .unwrap();
        table
            .listen(listener, 4, PeerCredentials::default())
            .unwrap();
        let pin = table.pin_blocker_guard(listener).unwrap();
        let err = table
            .capture_listening_abstract_snapshot(listener)
            .unwrap_err();
        assert!(err.contains("blocker pins"), "unexpected err: {err}");
        let mut deferred = rvisor_kernel_net::abi::DeferredActions::new();
        pin.release(&mut deferred).unwrap();
        let _ = table.close(listener, &mut deferred);
    }
}

#[test]
fn unix_snapshot_rejects_corrupt_or_truncated_record() {
    let sb = TestSandbox::new(720);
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
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"corrupt-test").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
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
    let orig_data = match &snap.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { file_kind, data } => {
            assert_eq!(*file_kind, rvisor_kernel_fs::FileKind::UNIX_SOCKET.raw());
            data.clone()
        }
        other => panic!("expected Opaque target, got {other:?}"),
    };

    // Every truncated prefix must fail (empty at decode, non-empty at restore).
    for len in 0..orig_data.len() {
        let mut mutated = snap.clone();
        mutated.open_files[0].target = rvisor_kernel_fs::OpenFileTarget::Opaque {
            file_kind: rvisor_kernel_fs::FileKind::UNIX_SOCKET.raw(),
            data: orig_data[..len].to_vec(),
        };
        if len == 0 {
            match rvisor_kernel_fs::VfsSnapshot::decode(&mutated.encode()) {
                Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
                    assert!(
                        msg.contains("invalid opaque file payload length 0"),
                        "unexpected empty-payload err: {msg}"
                    );
                }
                other => panic!("expected Corrupt for empty payload, got {other:?}"),
            }
        } else {
            let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&mutated.encode()).unwrap();
            let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(721);
            match decoded.restore(&vfs2, &thread2) {
                Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
                    assert!(
                        msg.contains("unexpected end of snapshot buffer"),
                        "unexpected truncated err for len={len}: {msg}"
                    );
                }
                Err(other) => panic!("expected Corrupt for len={len}, got {other:?}"),
                Ok(_) => panic!("expected Corrupt for len={len}, got Ok"),
            }
            assert_eq!(net2.unix().live_count(), 0);
        }
    }

    assert_eq!(&orig_data[..4], b"UXL2");
    let opt_off = 9 + 4 + b"corrupt-test".len() + 12 + 1 + 12;
    assert_eq!(orig_data.len(), opt_off + 54);

    let mut bad_magic = orig_data.clone();
    bad_magic[0] ^= 0xFF;
    let mut old_uxl1_default = Vec::new();
    old_uxl1_default.extend_from_slice(b"UXL1");
    old_uxl1_default.extend_from_slice(&orig_data[4..opt_off]);
    old_uxl1_default.push(0);
    let mut old_uxl1_tagged = Vec::new();
    old_uxl1_tagged.extend_from_slice(b"UXL1");
    old_uxl1_tagged.extend_from_slice(&orig_data[4..opt_off]);
    old_uxl1_tagged.push(1);
    old_uxl1_tagged.extend_from_slice(&orig_data[opt_off..]);
    let mut bad_type = orig_data.clone();
    bad_type[4] = 9;
    let mut zero_backlog = orig_data.clone();
    zero_backlog[5..9].copy_from_slice(&0u32.to_le_bytes());
    let mut huge_backlog = orig_data.clone();
    huge_backlog[5..9].copy_from_slice(&99_999u32.to_le_bytes());
    let mut zero_name = Vec::new();
    zero_name.extend_from_slice(&orig_data[..9]);
    zero_name.extend_from_slice(&0u32.to_le_bytes());
    zero_name.extend_from_slice(&orig_data[9 + 4 + b"corrupt-test".len()..]);
    let mut oversized_name = Vec::new();
    oversized_name.extend_from_slice(&orig_data[..9]);
    oversized_name.extend_from_slice(&108u32.to_le_bytes());
    oversized_name.extend_from_slice(&[b'x'; 108]);
    oversized_name.extend_from_slice(&orig_data[9 + 4 + b"corrupt-test".len()..]);
    let mut bad_opt_flags = orig_data.clone();
    bad_opt_flags[opt_off..opt_off + 2].copy_from_slice(&(1u16 << 15).to_le_bytes());
    let mut bad_sndbuf = orig_data.clone();
    bad_sndbuf[opt_off + 2..opt_off + 6].copy_from_slice(&0u32.to_le_bytes());
    let mut huge_sndbuf = orig_data.clone();
    huge_sndbuf[opt_off + 2..opt_off + 6]
        .copy_from_slice(&(rvisor_kernel_net::sockopt::MAX_SO_BUF + 1).to_le_bytes());
    let mut bad_rcvbuf = orig_data.clone();
    bad_rcvbuf[opt_off + 6..opt_off + 10].copy_from_slice(&0u32.to_le_bytes());
    let mut huge_rcvbuf = orig_data.clone();
    huge_rcvbuf[opt_off + 6..opt_off + 10]
        .copy_from_slice(&(rvisor_kernel_net::sockopt::MAX_SO_BUF + 1).to_le_bytes());
    let mut bad_rcvtimeo = orig_data.clone();
    bad_rcvtimeo[opt_off + 14..opt_off + 22].copy_from_slice(&(-1i64).to_le_bytes());
    let mut bad_sndtimeo = orig_data.clone();
    bad_sndtimeo[opt_off + 38..opt_off + 46].copy_from_slice(&1_000_000i64.to_le_bytes());
    let mut bad_rcvlowat = orig_data.clone();
    bad_rcvlowat[opt_off + 46..opt_off + 50].copy_from_slice(&0i32.to_le_bytes());
    let mut bad_last_error = orig_data.clone();
    bad_last_error[opt_off + 50..opt_off + 54].copy_from_slice(&(-1i32).to_le_bytes());
    let mut with_trailing = orig_data.clone();
    with_trailing.push(0);

    for (bad, expected) in [
        (bad_magic, "invalid snapshot magic header"),
        (old_uxl1_default, "invalid snapshot magic header"),
        (old_uxl1_tagged, "invalid snapshot magic header"),
        (
            bad_type,
            "invalid snapshot data: invalid listening Unix socket type",
        ),
        (
            zero_backlog,
            "invalid snapshot data: invalid listening Unix socket backlog",
        ),
        (
            huge_backlog,
            "invalid snapshot data: invalid listening Unix socket backlog",
        ),
        (
            zero_name,
            "invalid snapshot data: invalid listening Unix socket abstract name length",
        ),
        (
            oversized_name,
            "invalid snapshot data: invalid listening Unix socket abstract name length",
        ),
        (
            bad_opt_flags,
            "invalid snapshot data: unknown Unix socket option flag bits",
        ),
        (
            bad_sndbuf,
            "invalid snapshot data: invalid Unix socket SO_SNDBUF",
        ),
        (
            huge_sndbuf,
            "invalid snapshot data: invalid Unix socket SO_SNDBUF",
        ),
        (
            bad_rcvbuf,
            "invalid snapshot data: invalid Unix socket SO_RCVBUF",
        ),
        (
            huge_rcvbuf,
            "invalid snapshot data: invalid Unix socket SO_RCVBUF",
        ),
        (
            bad_rcvtimeo,
            "invalid snapshot data: invalid Unix socket SO_RCVTIMEO",
        ),
        (
            bad_sndtimeo,
            "invalid snapshot data: invalid Unix socket SO_SNDTIMEO",
        ),
        (
            bad_rcvlowat,
            "invalid snapshot data: invalid Unix socket SO_RCVLOWAT",
        ),
        (
            bad_last_error,
            "invalid snapshot data: invalid Unix socket SO_ERROR",
        ),
        (
            with_trailing,
            "invalid snapshot data: trailing bytes in listening Unix socket record",
        ),
    ] {
        let mut mutated = snap.clone();
        mutated.open_files[0].target = rvisor_kernel_fs::OpenFileTarget::Opaque {
            file_kind: rvisor_kernel_fs::FileKind::UNIX_SOCKET.raw(),
            data: bad,
        };
        let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&mutated.encode()).unwrap();
        let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(722);
        match decoded.restore(&vfs2, &thread2) {
            Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
                assert_eq!(msg, expected);
            }
            Err(other) => panic!("expected Corrupt({expected:?}), got {other:?}"),
            Ok(_) => panic!("expected Corrupt({expected:?}), got Ok"),
        }
        assert_eq!(net2.unix().live_count(), 0);
    }

    // Duplicate abstract name in two OFDs must fail restore, roll back the first socket,
    // and leave the abstract name free for a fresh bind.
    let mut dup_snap = snap.clone();
    dup_snap.open_files.push(dup_snap.open_files[0].clone());
    dup_snap.fd_tables[0]
        .entries
        .push(rvisor_kernel_fs::FdEntrySnapshot {
            fd: listener + 1,
            ofd_id: 1,
            fd_flags: 0,
        });
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&dup_snap.encode()).unwrap();
    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(723);
    match decoded.restore(&vfs2, &thread2) {
        Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
            assert!(
                msg.contains("duplicate abstract Unix socket name in snapshot"),
                "unexpected dup err: {msg}"
            );
        }
        Err(other) => panic!("expected Corrupt for duplicate abstract name, got {other:?}"),
        Ok(_) => panic!("expected Corrupt for duplicate abstract name, got Ok"),
    }
    assert_eq!(net2.unix().live_count(), 0);
    let fds2 = FdTable::new(64);
    let fresh = net2
        .socket(&vfs2, &thread2, &fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.bind(&vfs2, &thread2, &fds2, fresh, &addr).unwrap();
    vfs2.close_all_fds(&thread2, &fds2);
    assert_eq!(net2.unix().live_count(), 0);

    // Duplicate abstract name against an existing listener must fail restore while
    // leaving the existing listener holding the name and accepting connections.
    let decoded_valid = rvisor_kernel_fs::VfsSnapshot::decode(&snap.encode()).unwrap();
    let (_d3, vfs3, thread3, net3) = new_restored_net_sandbox(724);
    let fds3 = FdTable::new(64);
    let existing = net3
        .socket(&vfs3, &thread3, &fds3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.bind(&vfs3, &thread3, &fds3, existing, &addr).unwrap();
    net3.listen(&vfs3, &thread3, &fds3, existing, 4).unwrap();
    match decoded_valid.restore(&vfs3, &thread3) {
        Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
            assert!(
                msg.contains("duplicate abstract Unix socket name in snapshot"),
                "unexpected pre-existing dup err: {msg}"
            );
        }
        Err(other) => panic!("expected Corrupt for pre-existing duplicate name, got {other:?}"),
        Ok(_) => panic!("expected Corrupt for pre-existing duplicate name, got Ok"),
    }
    assert_eq!(net3.unix().live_count(), 1);
    assert_eq!(net3.unix().snapshot().slots.len(), 2);
    // The unused slot allocated for the rejected duplicate restore must be returned
    // to the free list and reused by the next allocation (index 1, without growing slots).
    let reused = net3
        .unix()
        .socket(
            rvisor_kernel_net::unix::types::UnixSockType::Stream,
            PeerCredentials::default(),
        )
        .unwrap();
    assert_eq!(reused.index, 1);
    assert_eq!(net3.unix().snapshot().slots.len(), 2);
    let mut deferred = rvisor_kernel_net::abi::DeferredActions::new();
    net3.unix().close(reused, &mut deferred).unwrap();
    assert_eq!(net3.unix().live_count(), 1);
    assert_eq!(
        net3.getsockname(&vfs3, &thread3, &fds3, existing).unwrap(),
        addr
    );
    let client = net3
        .socket(&vfs3, &thread3, &fds3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.connect(&vfs3, &thread3, &fds3, client, &addr).unwrap();
    let (_accepted, _) = net3.accept4(&vfs3, &thread3, &fds3, existing, 0).unwrap();
    vfs3.close_all_fds(&thread3, &fds3);
    assert_eq!(net3.unix().live_count(), 0);
    assert_eq!(held_lock_count(), 0);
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
        Err(net_errno::ENOPROTOOPT)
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
        Err(net_errno::ENOPROTOOPT)
    );
    net2.setsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 27, &[])
        .unwrap();
    assert_eq!(
        net2.setsockopt(&vfs2, &thread2, fds2, listener, SOL_SOCKET, 27, &[]),
        Err(Errno::ENOENT)
    );

    // Field 17 (`last_error`): cover decode and encode at the codec level by patching the
    // trailing 4-byte `last_error` field in the UXL2 record to ECONNRESET (104), restoring,
    // re-capturing to verify encode, and reading `SO_ERROR` once (104) then again (0).
    let mut snap_with_err = snap.clone();
    let patched_data = match &mut snap_with_err.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { data, .. } => {
            let len = data.len();
            data[len - 4..len].copy_from_slice(&net_errno::ECONNRESET.0.to_le_bytes());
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
    assert_eq!(err_opts.last_error, net_errno::ECONNRESET.0);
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
        net_errno::ECONNRESET.0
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

#[test]
fn unix_snapshot_abort_open_releases_endpoint_and_name() {
    let sb = TestSandbox::new(728);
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
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"abort-open-test").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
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
    let payload = match &snap.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { data, .. } => data.clone(),
        other => panic!("expected Opaque target, got {other:?}"),
    };

    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(729);
    let ops = vfs2
        .ops_registry()
        .get(rvisor_kernel_fs::FileKind::UNIX_SOCKET)
        .expect("UNIX_SOCKET FileOps registered");
    let (backend_id, backend_aux) = ops.snapshot_restore(&thread2, &payload).unwrap();
    assert_eq!(net2.unix().live_count(), 1);

    let fds2 = FdTable::new(64);
    let probe = net2
        .socket(&vfs2, &thread2, &fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    assert_eq!(
        net2.bind(&vfs2, &thread2, &fds2, probe, &addr),
        Err(net_errno::EADDRINUSE)
    );
    vfs2.close(&thread2, &fds2, probe).unwrap();
    assert_eq!(net2.unix().live_count(), 1);

    ops.abort_open(&thread2, backend_id, backend_aux);
    assert_eq!(net2.unix().live_count(), 0);
    let fresh = net2
        .socket(&vfs2, &thread2, &fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.bind(&vfs2, &thread2, &fds2, fresh, &addr).unwrap();
    vfs2.close_all_fds(&thread2, &fds2);
    assert_eq!(net2.unix().live_count(), 0);
    assert_eq!(held_lock_count(), 0);
}
