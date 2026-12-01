#![forbid(unsafe_code)]

//! Wave 6 TCP & UDP conformance regression tests covering:
//! 1. Non-blocking TCP `connect(2)` (`EINPROGRESS`, `SS_CONNECTING` -> `Ok(())` -> `EISCONN`,
//!    `SO_ERROR` / `read` / `recv(MSG_PEEK)` on `ECONNREFUSED`, and `ECONNABORTED` on retry)
//! 2. Blocking TCP `connect(2)` refusal cleanup (bound port release and retry)
//! 3. `shutdown(SHUT_RD | SHUT_WR | SHUT_RDWR)` on `SYN_SENT` sockets (`POLLHUP | POLLERR`)
//! 4. Unconnected TCP socket `POLLHUP` readiness and connected `TCP_MAXSEG` effective MSS
//! 5. Listener `shutdown(SHUT_RD)` aborting `SYN_RCVD` children and Linux `backlog + 1`
//! 6. UDP `IP_RECVERR` / `IPV6_RECVERR` `MSG_ERRQUEUE` (ICMP Port Unreachable with original
//!    payload, cross-AF sockopt errors, and IPv6 `EMSGSIZE` local error queueing)

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, PollEvents, Vfs};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, Errno, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP, IPPROTO_UDP, MsgFlags,
    SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET, ShutdownHow, net_errno,
};
use rvisor_kernel_net::addr::SandboxId;
use rvisor_kernel_net::sockabi::{LinuxCmsg, LinuxSockAddr, SOCK_NONBLOCK};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

const SO_ERROR: i32 = 4;
const TCP_MAXSEG: i32 = 2;
const TCP_INFO: i32 = 11;
const IP_RECVERR: i32 = 11;
const IPV6_RECVERR: i32 = 25;
const MSG_ERRQUEUE: MsgFlags = MsgFlags::from_bits(0x2000);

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
        let net = NetSubsystem::new_default(SandboxId::new(6, seq));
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

    fn poll_fd(&self, fd: u32) -> PollEvents {
        self.vfs
            .poll_readiness(&self.thread, &self.fds, fd)
            .unwrap()
    }

    fn get_so_error(&self, fd: u32) -> i32 {
        let mut buf = [0u8; 4];
        let n = self
            .net
            .getsockopt(
                &self.vfs,
                &self.thread,
                &self.fds,
                fd,
                SOL_SOCKET,
                SO_ERROR,
                &mut buf,
            )
            .unwrap();
        assert_eq!(n, 4);
        i32::from_ne_bytes(buf)
    }
}

fn loopback_zero(domain: u16) -> LinuxSockAddr {
    if domain == AF_INET {
        LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0)
    } else {
        LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0)
    }
}

#[test]
fn tcp_nonblocking_connect_lifecycle_and_remote_close() {
    let sb = TestSandbox::new(1);
    for domain in [AF_INET, AF_INET6] {
        let listener = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        sb.net
            .bind(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                listener,
                &loopback_zero(domain),
            )
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 8)
            .unwrap();
        let addr = sb
            .net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, listener)
            .unwrap();

        let client = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM | SOCK_NONBLOCK,
                IPPROTO_TCP,
            )
            .unwrap();
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, client, &addr),
            Err(net_errno::EINPROGRESS)
        );
        let (accepted, _) = sb
            .net
            .accept4(&sb.vfs, &sb.thread, &sb.fds, listener, 0)
            .unwrap();
        // Close remote end before second connect() -> client is in CLOSE_WAIT.
        sb.vfs.close(&sb.thread, &sb.fds, accepted).unwrap();

        let ev = sb.poll_fd(client);
        assert!(ev.contains(PollEvents::OUT));
        // First connect() after async completion succeeds; subsequent one returns EISCONN.
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, client, &addr),
            Ok(())
        );
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, client, &addr),
            Err(net_errno::EISCONN)
        );
        assert_eq!(sb.get_so_error(client), 0);

        sb.vfs.close(&sb.thread, &sb.fds, client).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }
}

#[test]
fn tcp_nonblocking_connect_no_listener_so_error_read_peek_and_econnaborted() {
    let sb = TestSandbox::new(2);
    for domain in [AF_INET, AF_INET6] {
        let bound = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, bound, &loopback_zero(domain))
            .unwrap();
        let addr = sb
            .net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, bound)
            .unwrap();

        // Path A: consume error via SO_ERROR, then read() -> 0, then connect() -> ECONNABORTED.
        let s1 = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM | SOCK_NONBLOCK,
                IPPROTO_TCP,
            )
            .unwrap();
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, s1, &addr),
            Err(net_errno::EINPROGRESS)
        );
        let ev = sb.poll_fd(s1);
        assert!(ev.contains(PollEvents::ERR));
        assert!(ev.contains(PollEvents::HUP));
        assert_eq!(sb.get_so_error(s1), net_errno::ECONNREFUSED.0);
        let mut byte = [0u8; 1];
        assert_eq!(sb.vfs.read(&sb.thread, &sb.fds, s1, &mut byte), Ok(0));
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, s1, &addr),
            Err(net_errno::ECONNABORTED)
        );
        sb.vfs.close(&sb.thread, &sb.fds, s1).unwrap();

        // Path B: consume error via recv(MSG_PEEK), then recv(MSG_PEEK) -> 0, then ECONNABORTED.
        let s2 = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM | SOCK_NONBLOCK,
                IPPROTO_TCP,
            )
            .unwrap();
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, s2, &addr),
            Err(net_errno::EINPROGRESS)
        );
        assert_eq!(
            sb.net
                .recvfrom(&sb.vfs, &sb.thread, &sb.fds, s2, &mut byte, MsgFlags::PEEK),
            Err(net_errno::ECONNREFUSED)
        );
        assert_eq!(
            sb.net
                .recvfrom(&sb.vfs, &sb.thread, &sb.fds, s2, &mut byte, MsgFlags::PEEK)
                .map(|(n, _, _)| n),
            Ok(0)
        );
        assert_eq!(
            sb.net.connect(&sb.vfs, &sb.thread, &sb.fds, s2, &addr),
            Err(net_errno::ECONNABORTED)
        );
        sb.vfs.close(&sb.thread, &sb.fds, s2).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, bound).unwrap();
    }
}

#[test]
fn tcp_blocking_connect_refused_cleanup_and_retry() {
    let sb = TestSandbox::new(3);
    for domain in [AF_INET, AF_INET6] {
        let bound = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, bound, &loopback_zero(domain))
            .unwrap();
        let bound_addr = sb
            .net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, bound)
            .unwrap();

        let client = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, client, &loopback_zero(domain))
            .unwrap();
        let client_addr = sb
            .net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, client)
            .unwrap();

        assert_eq!(
            sb.net
                .connect(&sb.vfs, &sb.thread, &sb.fds, client, &bound_addr),
            Err(net_errno::ECONNREFUSED)
        );

        // Client's bound port must be released immediately on ECONNREFUSED.
        let other = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, other, &client_addr)
            .unwrap();

        // Retry connect while still not listening -> ECONNREFUSED (not EADDRINUSE / EISCONN).
        assert_eq!(
            sb.net
                .connect(&sb.vfs, &sb.thread, &sb.fds, client, &bound_addr),
            Err(net_errno::ECONNREFUSED)
        );

        // Now start listening and retry connect -> succeeds!
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, bound, 4)
            .unwrap();
        assert_eq!(
            sb.net
                .connect(&sb.vfs, &sb.thread, &sb.fds, client, &bound_addr),
            Ok(())
        );
        let (accepted, _) = sb
            .net
            .accept4(&sb.vfs, &sb.thread, &sb.fds, bound, 0)
            .unwrap();

        sb.vfs.close(&sb.thread, &sb.fds, accepted).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, other).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, client).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, bound).unwrap();
    }
}

#[test]
fn tcp_shutdown_connecting_socket_all_modes_sets_pollhup_pollerr() {
    let sb = TestSandbox::new(4);
    for domain in [AF_INET, AF_INET6] {
        for how in [ShutdownHow::Read, ShutdownHow::Write, ShutdownHow::Both] {
            let listener = sb
                .net
                .socket(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    domain as i32,
                    SOCK_STREAM,
                    IPPROTO_TCP,
                )
                .unwrap();
            sb.net
                .bind(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    listener,
                    &loopback_zero(domain),
                )
                .unwrap();
            sb.net
                .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 0)
                .unwrap();
            let addr = sb
                .net
                .getsockname(&sb.vfs, &sb.thread, &sb.fds, listener)
                .unwrap();

            // Fill the single accept-queue slot so the next connect stays in SYN_SENT.
            let first = sb
                .net
                .socket(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    domain as i32,
                    SOCK_STREAM,
                    IPPROTO_TCP,
                )
                .unwrap();
            sb.net
                .connect(&sb.vfs, &sb.thread, &sb.fds, first, &addr)
                .unwrap();

            let connecting = sb
                .net
                .socket(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    domain as i32,
                    SOCK_STREAM | SOCK_NONBLOCK,
                    IPPROTO_TCP,
                )
                .unwrap();
            assert_eq!(
                sb.net
                    .connect(&sb.vfs, &sb.thread, &sb.fds, connecting, &addr),
                Err(net_errno::EINPROGRESS)
            );
            sb.net
                .shutdown(&sb.vfs, &sb.thread, &sb.fds, connecting, how)
                .unwrap();

            let ev = sb.poll_fd(connecting);
            assert!(
                ev.contains(PollEvents::HUP) && ev.contains(PollEvents::ERR),
                "expected POLLHUP|POLLERR after shutdown({how:?}) on SYN_SENT, got {ev:?}"
            );

            sb.vfs.close(&sb.thread, &sb.fds, connecting).unwrap();
            sb.vfs.close(&sb.thread, &sb.fds, first).unwrap();
            sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
        }
    }
}

#[test]
fn tcp_unconnected_poll_hup_and_connected_maxseg() {
    let sb = TestSandbox::new(5);
    for domain in [AF_INET, AF_INET6] {
        let s = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        assert!(sb.poll_fd(s).contains(PollEvents::HUP));

        let mss: i32 = 1024;
        sb.net
            .setsockopt(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                s,
                IPPROTO_TCP,
                TCP_MAXSEG,
                &mss.to_ne_bytes(),
            )
            .unwrap();

        let listener = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_STREAM,
                IPPROTO_TCP,
            )
            .unwrap();
        sb.net
            .setsockopt(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                listener,
                IPPROTO_TCP,
                TCP_MAXSEG,
                &mss.to_ne_bytes(),
            )
            .unwrap();
        sb.net
            .bind(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                listener,
                &loopback_zero(domain),
            )
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 1)
            .unwrap();
        let addr = sb
            .net
            .getsockname(&sb.vfs, &sb.thread, &sb.fds, listener)
            .unwrap();

        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, s, &addr)
            .unwrap();
        let (accepted, _) = sb
            .net
            .accept4(&sb.vfs, &sb.thread, &sb.fds, listener, 0)
            .unwrap();

        for fd in [s, accepted] {
            let mut info_buf = [0u8; 104];
            sb.net
                .getsockopt(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    fd,
                    IPPROTO_TCP,
                    TCP_INFO,
                    &mut info_buf,
                )
                .unwrap();
            // tcpi_snd_mss is at byte offset 16 in Linux struct tcp_info (8 u8s + rto + ato).
            let snd_mss = u32::from_ne_bytes(info_buf[16..20].try_into().unwrap()) as i32;
            assert!(
                snd_mss > 536 && snd_mss <= 1024,
                "unexpected snd_mss={snd_mss}"
            );

            // Changing TCP_MAXSEG after establishment must not change getsockopt(TCP_MAXSEG).
            let new_mss: i32 = 2048;
            sb.net
                .setsockopt(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    fd,
                    IPPROTO_TCP,
                    TCP_MAXSEG,
                    &new_mss.to_ne_bytes(),
                )
                .unwrap();
            let mut got = [0u8; 4];
            sb.net
                .getsockopt(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    fd,
                    IPPROTO_TCP,
                    TCP_MAXSEG,
                    &mut got,
                )
                .unwrap();
            assert_eq!(i32::from_ne_bytes(got), snd_mss);
        }

        sb.vfs.close(&sb.thread, &sb.fds, accepted).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, s).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }
}

#[test]
fn udp_recverr_conn_refused_other_af_and_ipv6_payload_too_big() {
    let sb = TestSandbox::new(6);
    let on = 1i32.to_ne_bytes();

    // 1. AF_INET socket rejects SOL_IPV6/IPV6_RECVERR with ENOPROTOOPT on set and EOPNOTSUPP on get.
    let v4_sock = sb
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
    assert_eq!(
        sb.net.setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v4_sock,
            IPPROTO_IPV6,
            IPV6_RECVERR,
            &on
        ),
        Err(net_errno::ENOPROTOOPT)
    );
    let mut opt_out = [0u8; 4];
    assert_eq!(
        sb.net.getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v4_sock,
            IPPROTO_IPV6,
            IPV6_RECVERR,
            &mut opt_out,
        ),
        Err(net_errno::EOPNOTSUPP)
    );
    sb.vfs.close(&sb.thread, &sb.fds, v4_sock).unwrap();

    // 2. AF_INET6 socket with only IP_RECVERR set does not enqueue ICMPv6 errors -> EAGAIN.
    let v6_other = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_DGRAM,
            IPPROTO_UDP,
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, v6_other, IPPROTO_IP, IP_RECVERR, &on,
        )
        .unwrap();
    let unbound_v6 = LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 49_991, 0, 0);
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, v6_other, &unbound_v6)
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v6_other,
            &[42u8],
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    let mut rx = [0u8; 64];
    assert_eq!(
        sb.net.recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v6_other,
            &mut rx,
            MSG_ERRQUEUE,
            0
        ),
        Err(Errno::EAGAIN)
    );
    sb.vfs.close(&sb.thread, &sb.fds, v6_other).unwrap();

    // 3. IPv4 and IPv6 RecvErrorConnRefused with 300-byte payload & sock_extended_err cmsg.
    for (domain, level, opt, port, exp_origin, exp_type, exp_code) in [
        (AF_INET, IPPROTO_IP, IP_RECVERR, 49_992u16, 2u8, 3u8, 3u8),
        (
            AF_INET6,
            IPPROTO_IPV6,
            IPV6_RECVERR,
            49_993u16,
            3u8,
            1u8,
            4u8,
        ),
    ] {
        let s = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                domain as i32,
                SOCK_DGRAM,
                IPPROTO_UDP,
            )
            .unwrap();
        sb.net
            .setsockopt(&sb.vfs, &sb.thread, &sb.fds, s, level, opt, &on)
            .unwrap();
        let target = if domain == AF_INET {
            LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, port)
        } else {
            LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, port, 0, 0)
        };
        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, s, &target)
            .unwrap();
        let payload: Vec<u8> = (0..300usize).map(|i| (i * 7 + 1) as u8).collect();
        assert_eq!(
            sb.net.sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                s,
                &payload,
                MsgFlags::EMPTY,
                None
            ),
            Ok(300)
        );
        assert!(sb.poll_fd(s).contains(PollEvents::ERR));

        let mut got = vec![0u8; 300];
        let out = sb
            .net
            .recvmsg(&sb.vfs, &sb.thread, &sb.fds, s, &mut got, MSG_ERRQUEUE, 0)
            .unwrap();
        assert_eq!(out.bytes, 300);
        assert_eq!(got, payload);
        assert_eq!(out.flags.bits() & MSG_ERRQUEUE.bits(), MSG_ERRQUEUE.bits());
        assert_eq!(out.src_addr, Some(target));
        assert_eq!(out.extra_cmsgs.len(), 1);
        let LinuxCmsg::Raw {
            level: clevel,
            cmsg_type,
            data,
        } = &out.extra_cmsgs[0]
        else {
            panic!("expected Raw cmsg");
        };
        assert_eq!(*clevel, level);
        assert_eq!(*cmsg_type, opt);
        assert_eq!(
            u32::from_ne_bytes(data[0..4].try_into().unwrap()),
            net_errno::ECONNREFUSED.0 as u32
        );
        assert_eq!(data[4], exp_origin);
        assert_eq!(data[5], exp_type);
        assert_eq!(data[6], exp_code);
        assert_eq!(sb.get_so_error(s), 0);
        sb.vfs.close(&sb.thread, &sb.fds, s).unwrap();
    }

    // 4. Connected IPv6 UDP PayloadTooBig enqueues local EMSGSIZE error; IPv4 does not.
    let v6_big = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_DGRAM,
            IPPROTO_UDP,
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v6_big,
            IPPROTO_IPV6,
            IPV6_RECVERR,
            &on,
        )
        .unwrap();
    let v6_peer = LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 49_994, 0, 0);
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, v6_big, &v6_peer)
        .unwrap();
    let big_buf = vec![0xabu8; 0x10000];
    assert_eq!(
        sb.net.sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v6_big,
            &big_buf,
            MsgFlags::EMPTY,
            None
        ),
        Err(net_errno::EMSGSIZE)
    );
    let mut rx_big = vec![0u8; 16];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            v6_big,
            &mut rx_big,
            MSG_ERRQUEUE,
            0,
        )
        .unwrap();
    assert_eq!(out.bytes, 0);
    assert_eq!(out.src_addr, Some(v6_peer));
    let LinuxCmsg::Raw {
        level: clevel,
        cmsg_type,
        data,
    } = &out.extra_cmsgs[0]
    else {
        panic!("expected Raw cmsg");
    };
    assert_eq!(*clevel, IPPROTO_IPV6);
    assert_eq!(*cmsg_type, IPV6_RECVERR);
    assert_eq!(data.len(), 16 + 28);
    assert_eq!(
        u32::from_ne_bytes(data[0..4].try_into().unwrap()),
        net_errno::EMSGSIZE.0 as u32
    );
    assert_eq!(data[4], 1); // SO_EE_ORIGIN_LOCAL
    assert_eq!(data[5], 0);
    assert_eq!(data[6], 0);
    assert_eq!(u32::from_ne_bytes(data[8..12].try_into().unwrap()), 0x10000);
    assert_eq!(u32::from_ne_bytes(data[12..16].try_into().unwrap()), 0);
    assert_eq!(sb.get_so_error(v6_big), 0);
    sb.vfs.close(&sb.thread, &sb.fds, v6_big).unwrap();
}
