#![forbid(unsafe_code)]

//! Permanent acceptance, hazard, stress, and benchmark suite for Packages T3
//! (`AF_UNIX` + cycle collector), T4 (sandbox addressing, interface/route table,
//! `NETLINK_ROUTE`), and Repo Rule 6 one-file-per-item `sockopt/` codegen.

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_UNSPEC, DeferredActions, EndpointId, FdHandle, FdReleaser, IPPROTO_IP,
    IPPROTO_IPV6, IPPROTO_TCP, MsgFlags, PeerCredentials, Readiness, SCM_MAX_FD, SOCK_DGRAM,
    SOCK_RAW, SOCK_STREAM, SOL_SOCKET, SandboxEpoch, ShutdownHow, WaitNotifier, WaitToken,
    WakeEvent, net_errno,
};
use rvisor_kernel_net::addr::{
    DEFAULT_CONTROL_PREFIX, DEFAULT_LOCAL_IPV4, DEFAULT_PRIVATE_PREFIX, Ipv6Prefix48, JobId,
    LOOPBACK_IPV4, LOOPBACK_IPV6, SandboxNetworkIdentity,
};
use rvisor_kernel_net::iface::{
    ARPHRD_ETHER, ARPHRD_LOOPBACK, DEFAULT_ETH0_MTU, DEFAULT_LO_MTU, DEFAULT_TXQLEN, ETH0_IFINDEX,
    IF_OPER_UP, IFA_F_PERMANENT, IFF_BROADCAST, IFF_LOOPBACK, IFF_MULTICAST, IFF_RUNNING, IFF_UP,
    InterfaceTable, InterfaceTableSnapshot, LO_IFINDEX, RT_SCOPE_UNIVERSE, RT_TABLE_MAIN,
    RTN_UNICAST, RTPROT_STATIC, RouteEntry,
};
use rvisor_kernel_net::netlink::wire::{
    IFA_ADDRESS, IFA_FLAGS, IFA_LABEL, IFA_LOCAL, IFLA_ADDRESS, IFLA_BROADCAST, IFLA_IFNAME,
    IFLA_MTU, IFLA_OPERSTATE, IFLA_TXQLEN, IfAddrMsg, IfInfoMsg, NETLINK_ROUTE, NLM_F_ACK,
    NLM_F_DUMP, NLM_F_MULTI, NLM_F_REQUEST, NLMSG_DONE, NLMSG_ERROR, NLMSG_NOOP, NetlinkMsgBuilder,
    NlMsgErr, NlMsgHeader, RTA_DST, RTA_GATEWAY, RTA_OIF, RTA_PREFSRC, RTA_TABLE, RTM_GETADDR,
    RTM_GETLINK, RTM_GETROUTE, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE, RtAttrHeader, RtMsg,
    nla_align, nlmsg_align, parse_netlink_messages, parse_rtattrs,
};
use rvisor_kernel_net::netlink::{NetlinkAddr, NetlinkPortTable, NetlinkSocket};
use rvisor_kernel_net::sockopt::{
    self, DEFAULT_IP_TTL, DEFAULT_IPV6_UNICAST_HOPS, EDOM, REGISTERED_SOCKOPTS, SocketOptions,
    SockoptTarget, TcpInfo,
};
use rvisor_kernel_net::unix::types::{
    RecvControlLimit, SendControl, UnixAddr, UnixPathHook, UnixSockType,
};
use rvisor_kernel_net::unix::{UnixTable, UnixTableSnapshot, should_raise_sigpipe};

// ---------------------------------------------------------------------------
// Shared test helpers (unique temp dirs, recording notifier/releaser, condvar wake)
// ---------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct RecordingNotifier {
    events: Mutex<Vec<WakeEvent>>,
}

impl RecordingNotifier {
    fn take(&self) -> Vec<WakeEvent> {
        core::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl WaitNotifier for RecordingNotifier {
    fn notify(&self, token: WaitToken, readiness: Readiness) {
        self.events
            .lock()
            .unwrap()
            .push(WakeEvent { token, readiness });
    }
}

#[derive(Default)]
struct RecordingReleaser {
    released: Mutex<Vec<FdHandle>>,
}

impl RecordingReleaser {
    fn take(&self) -> Vec<FdHandle> {
        core::mem::take(&mut *self.released.lock().unwrap())
    }
}

impl FdReleaser for RecordingReleaser {
    fn release_fd(&self, fd: FdHandle) {
        self.released.lock().unwrap().push(fd);
    }
}

/// Condvar-backed notifier for genuine multi-threaded blocking tests (O:D11.4).
#[derive(Default)]
struct CondvarNotifier {
    state: Mutex<u64>,
    cv: Condvar,
}

impl CondvarNotifier {
    fn wake_count(&self) -> u64 {
        *self.state.lock().unwrap()
    }

    fn wait_since(&self, seen: u64) -> u64 {
        let mut g = self.state.lock().unwrap();
        while *g == seen {
            g = self.cv.wait(g).unwrap();
        }
        *g
    }
}

impl WaitNotifier for CondvarNotifier {
    fn notify(&self, _token: WaitToken, _readiness: Readiness) {
        let mut g = self.state.lock().unwrap();
        *g += 1;
        self.cv.notify_all();
    }
}

/// Mock VFS filesystem path hook verifying the `UnixPathHook` seam.
#[derive(Default)]
struct MockVfsPathHook {
    entries: Mutex<BTreeMap<Vec<u8>, EndpointId>>,
    binds: AtomicUsize,
    unbinds: AtomicUsize,
}

impl UnixPathHook for MockVfsPathHook {
    fn bind_path(&self, path: &[u8], endpoint: EndpointId) -> Result<(), Errno> {
        let mut map = self.entries.lock().unwrap();
        if map.contains_key(path) {
            return Err(net_errno::EADDRINUSE);
        }
        map.insert(path.to_vec(), endpoint);
        self.binds.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn lookup_path(&self, path: &[u8]) -> Result<EndpointId, Errno> {
        self.entries
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .ok_or(Errno::ENOENT)
    }

    fn unbind_path(&self, path: &[u8], endpoint: EndpointId) {
        let mut map = self.entries.lock().unwrap();
        if map.get(path) == Some(&endpoint) {
            map.remove(path);
            self.unbinds.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Mock TCP/IPv6 socket implementing `SockoptTarget` to test all `IPPROTO_TCP`/`IP`/`IPV6` options.
struct MockTcpSocket {
    domain: i32,
    options: SocketOptions,
    info: TcpInfo,
    listening: bool,
    peer_creds: Option<PeerCredentials>,
    sndbuf_callbacks: usize,
    rcvbuf_callbacks: usize,
}

impl MockTcpSocket {
    fn new(domain: i32) -> Self {
        Self {
            domain,
            options: SocketOptions::default(),
            info: TcpInfo {
                tcpi_state: 1, // TCP_ESTABLISHED
                tcpi_snd_mss: 1448,
                tcpi_rcv_mss: 1448,
                tcpi_rtt: 1200,
                tcpi_snd_cwnd: 10,
                ..TcpInfo::default()
            },
            listening: false,
            peer_creds: Some(PeerCredentials::new(4242, 1000, 1000)),
            sndbuf_callbacks: 0,
            rcvbuf_callbacks: 0,
        }
    }
}

impl SockoptTarget for MockTcpSocket {
    fn domain(&self) -> i32 {
        self.domain
    }

    fn sock_type(&self) -> i32 {
        SOCK_STREAM
    }

    fn protocol(&self) -> i32 {
        IPPROTO_TCP
    }

    fn is_listening(&self) -> bool {
        self.listening
    }

    fn peer_credentials(&self) -> Option<PeerCredentials> {
        self.peer_creds
    }

    fn options(&self) -> &SocketOptions {
        &self.options
    }

    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.options
    }

    fn supports_tcp_opts(&self) -> bool {
        true
    }

    fn supports_ip_opts(&self) -> bool {
        self.domain == AF_INET as i32 || self.domain == AF_INET6 as i32
    }

    fn supports_ipv6_opts(&self) -> bool {
        self.domain == AF_INET6 as i32
    }

    fn tcp_info(&self) -> Option<TcpInfo> {
        Some(self.info)
    }

    fn on_set_sndbuf(&mut self, _size: u32) {
        self.sndbuf_callbacks += 1;
    }

    fn on_set_rcvbuf(&mut self, _size: u32) {
        self.rcvbuf_callbacks += 1;
    }
}

// ===========================================================================
// 1. Package T3: AF_UNIX — Stream, Datagram, SeqPacket, Creds, Shutdown, VFS Hook
// ===========================================================================

#[test]
fn t3_unix_stream_lifecycle_partial_io_peek_shutdown_and_creds() {
    let table = UnixTable::new();
    let notifier = RecordingNotifier::default();
    let mut deferred = DeferredActions::new();

    let server_creds = PeerCredentials::new(100, 1000, 1000);
    let client_creds = PeerCredentials::new(200, 2000, 2000);

    // Bind in abstract namespace, listen, verify SO_ACCEPTCONN & getsockname.
    let listener = table.socket(UnixSockType::Stream, server_creds).unwrap();
    let addr = UnixAddr::abstract_name(b"rvisor-stream-test").unwrap();
    table.bind(listener, addr.clone()).unwrap();
    // Duplicate abstract bind must fail with EADDRINUSE.
    let dup = table.socket(UnixSockType::Stream, server_creds).unwrap();
    assert_eq!(table.bind(dup, addr.clone()), Err(net_errno::EADDRINUSE));
    table.close(dup, &mut deferred).unwrap();

    table.listen(listener, 4, server_creds).unwrap();
    assert_eq!(table.getsockname(listener).unwrap(), addr);

    let mut opt_buf = [0u8; 16];
    let n = table
        .getsockopt(
            listener,
            SOL_SOCKET,
            30, /* SO_ACCEPTCONN */
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(opt_buf[..4].try_into().unwrap()), 1);

    // Connect client -> wakes listener POLLIN.
    let client = table.socket(UnixSockType::Stream, client_creds).unwrap();
    let client_addr = UnixAddr::abstract_name(b"rvisor-client").unwrap();
    table.bind(client, client_addr.clone()).unwrap();

    // Connecting listener to itself must not deadlock and returns EINVAL.
    assert_eq!(
        table.connect(listener, &addr, server_creds, &mut deferred),
        Err(Errno::EINVAL)
    );

    table
        .connect(client, &addr, client_creds, &mut deferred)
        .unwrap();
    deferred.execute(Some(&notifier), None);
    let wakes = notifier.take();
    assert!(
        wakes
            .iter()
            .any(|w| w.token == listener.wait_token() && w.readiness.contains(Readiness::IN))
    );
    assert!(
        table
            .poll_readiness(listener)
            .unwrap()
            .contains(Readiness::IN)
    );

    // Accept and verify peer names and SO_PEERCRED on both sides.
    let (accepted, peer_addr) = table.accept(listener, &mut deferred).unwrap();
    assert_eq!(peer_addr, client_addr);
    assert_eq!(table.getpeername(accepted).unwrap(), client_addr);
    assert_eq!(table.getpeername(client).unwrap(), addr);

    let n = table
        .getsockopt(
            accepted,
            SOL_SOCKET,
            17, /* SO_PEERCRED */
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(n, PeerCredentials::WIRE_LEN);
    assert_eq!(
        PeerCredentials::from_le_bytes(&opt_buf).unwrap(),
        client_creds
    );

    table
        .getsockopt(client, SOL_SOCKET, 17 /* SO_PEERCRED */, &mut opt_buf)
        .unwrap();
    assert_eq!(
        PeerCredentials::from_le_bytes(&opt_buf).unwrap(),
        server_creds
    );

    // Enable SO_PASSCRED on accepted side to receive SCM_CREDENTIALS.
    table
        .setsockopt(
            accepted,
            SOL_SOCKET,
            16, /* SO_PASSCRED */
            &1i32.to_ne_bytes(),
        )
        .unwrap();

    // Shrink accepted SO_RCVBUF to exercise partial writes and backpressure.
    table
        .setsockopt(
            accepted,
            SOL_SOCKET,
            8, /* SO_RCVBUF */
            &2048i32.to_ne_bytes(),
        )
        .unwrap();
    let mut rcvbuf_out = [0u8; 4];
    table
        .getsockopt(accepted, SOL_SOCKET, 8, &mut rcvbuf_out)
        .unwrap();
    let effective_rcvbuf = i32::from_ne_bytes(rcvbuf_out) as usize;
    assert_eq!(effective_rcvbuf, 4096); // Linux doubles 2048 -> 4096.

    let big = vec![0xABu8; 5000];
    let sent1 = table
        .send(
            client,
            &big,
            MsgFlags::DONTWAIT,
            client_creds,
            &mut deferred,
        )
        .unwrap();
    assert_eq!(sent1, 4096);
    // Buffer now full -> EAGAIN and POLLOUT cleared!
    assert_eq!(
        table.send(
            client,
            &big[sent1..],
            MsgFlags::DONTWAIT,
            client_creds,
            &mut deferred
        ),
        Err(Errno::EAGAIN)
    );
    assert!(
        !table
            .poll_readiness(client)
            .unwrap()
            .contains(Readiness::OUT)
    );

    // MSG_PEEK reads prefix without consuming bytes.
    let mut peek_buf = [0u8; 16];
    let peeked = table
        .recv(accepted, &mut peek_buf, MsgFlags::PEEK, &mut deferred)
        .unwrap();
    assert_eq!(peeked.bytes, 16);
    assert_eq!(&peek_buf, &[0xABu8; 16]);
    assert_eq!(peeked.creds, Some(client_creds));

    // Partial read drains 1000 bytes and wakes client POLLOUT.
    let mut part = [0u8; 1000];
    let r1 = table
        .recv(accepted, &mut part, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(r1.bytes, 1000);
    assert_eq!(r1.creds, Some(client_creds));
    deferred.execute(Some(&notifier), None);
    let wakes = notifier.take();
    assert!(
        wakes
            .iter()
            .any(|w| w.token == client.wait_token() && w.readiness.contains(Readiness::OUT))
    );

    // Now remaining 904 bytes send cleanly.
    let sent2 = table
        .send(
            client,
            &big[sent1..],
            MsgFlags::DONTWAIT,
            client_creds,
            &mut deferred,
        )
        .unwrap();
    assert_eq!(sent2, 904);

    // Drain remaining 4000 bytes.
    let mut rest = vec![0u8; 5000];
    let r2 = table
        .recv(accepted, &mut rest, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(r2.bytes, 4000);
    assert!(rest[..4000].iter().all(|&b| b == 0xAB));

    // SHUT_WR on client -> accepted sees POLLIN | POLLRDHUP and reads 0 (EOF),
    // while client cannot write (EPIPE) and MSG_NOSIGNAL suppresses SIGPIPE.
    table
        .shutdown(client, ShutdownHow::Write, &mut deferred)
        .unwrap();
    let epipe = table
        .send(client, b"x", MsgFlags::EMPTY, client_creds, &mut deferred)
        .unwrap_err();
    assert_eq!(epipe, Errno::EPIPE);
    assert!(should_raise_sigpipe(epipe, MsgFlags::EMPTY));
    assert!(!should_raise_sigpipe(epipe, MsgFlags::NOSIGNAL));

    let acc_poll = table.poll_readiness(accepted).unwrap();
    assert!(acc_poll.contains(Readiness::IN | Readiness::RDHUP));
    let eof = table
        .recv(accepted, &mut part, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(eof.bytes, 0);

    // Closing a peer with unread data causes ECONNRESET on the other side!
    let (a, b) = table
        .socketpair(UnixSockType::Stream, server_creds)
        .unwrap();
    table
        .send(
            a,
            b"unread-bytes",
            MsgFlags::EMPTY,
            server_creds,
            &mut deferred,
        )
        .unwrap();
    // b closes without reading "unread-bytes".
    assert!(table.close(b, &mut deferred).unwrap());
    assert!(table.poll_readiness(a).unwrap().contains(Readiness::ERR));
    assert_eq!(
        table.recv(a, &mut part, MsgFlags::EMPTY, &mut deferred),
        Err(net_errno::ECONNRESET)
    );
    // Subsequent recv after ECONNRESET returns EOF (0).
    assert_eq!(
        table
            .recv(a, &mut part, MsgFlags::EMPTY, &mut deferred)
            .unwrap()
            .bytes,
        0
    );

    // Closing stale handle fails cleanly with EBADF even after slot reuse.
    assert_eq!(table.close(b, &mut deferred), Err(Errno::EBADF));
    let fresh = table.socket(UnixSockType::Stream, server_creds).unwrap();
    assert_eq!(fresh.index, b.index); // Reused free slot!
    assert_ne!(fresh.generation, b.generation); // Higher odd generation!
    assert_eq!(table.poll_readiness(b), Err(Errno::EBADF));

    table.close(fresh, &mut deferred).unwrap();
    table.close(a, &mut deferred).unwrap();
    table.close(accepted, &mut deferred).unwrap();
    table.close(client, &mut deferred).unwrap();
    table.close(listener, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn t3_unix_dgram_self_connect_trunc_and_vfs_path_hook() {
    let hook = Arc::new(MockVfsPathHook::default());
    let hook_dyn: Arc<dyn UnixPathHook> = Arc::clone(&hook) as Arc<dyn UnixPathHook>;
    let table = UnixTable::with_path_hook(hook_dyn);
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(7, 0, 0);

    let sock = table.socket(UnixSockType::Dgram, creds).unwrap();
    let path = UnixAddr::pathname(b"/var/run/dgram.sock").unwrap();
    table.bind(sock, path.clone()).unwrap();
    assert_eq!(hook.binds.load(Ordering::Relaxed), 1);

    // Self-connect (a == b) MUST NOT deadlock!
    table.connect(sock, &path, creds, &mut deferred).unwrap();
    assert_eq!(table.getpeername(sock).unwrap(), path);

    table
        .send(
            sock,
            b"hello-self-dgram",
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .send(sock, b"second", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();

    // MSG_PEEK + MSG_TRUNC reports full datagram length while copying into small buffer.
    let mut small = [0u8; 5];
    let peek_trunc = table
        .recv(
            sock,
            &mut small,
            MsgFlags::PEEK | MsgFlags::TRUNC,
            &mut deferred,
        )
        .unwrap();
    assert_eq!(peek_trunc.bytes, 16);
    assert_eq!(&small, b"hello");
    assert!(peek_trunc.flags.contains(MsgFlags::TRUNC));
    assert_eq!(peek_trunc.src_addr, path);

    // Non-peek read with small buffer truncates first datagram, leaving second intact.
    let r1 = table
        .recv(sock, &mut small, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(r1.bytes, 5);
    assert!(r1.flags.contains(MsgFlags::TRUNC));

    let mut buf = [0u8; 32];
    let r2 = table
        .recv(sock, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(r2.bytes, 6);
    assert_eq!(&buf[..6], b"second");
    assert!(!r2.flags.contains(MsgFlags::TRUNC));

    // Disconnect via AF_UNSPEC (Unbound) and verify EDESTADDRREQ on send without dest.
    table
        .connect(sock, &UnixAddr::Unbound, creds, &mut deferred)
        .unwrap();
    assert_eq!(
        table.send(sock, b"nope", MsgFlags::EMPTY, creds, &mut deferred),
        Err(net_errno::EDESTADDRREQ)
    );

    // Unconnected sendto still works through the VFS hook.
    table
        .sendmsg(
            sock,
            b"via-vfs",
            Some(&path),
            SendControl::default(),
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    let r3 = table
        .recv(sock, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r3.bytes], b"via-vfs");

    // Closing unbinds the VFS path hook.
    assert!(table.close(sock, &mut deferred).unwrap());
    assert_eq!(hook.unbinds.load(Ordering::Relaxed), 1);
}

#[test]
fn t3_unix_seqpacket_boundaries_eor_and_zero_len_packet() {
    let table = UnixTable::new();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(55, 1000, 1000);

    let srv = table.socket(UnixSockType::SeqPacket, creds).unwrap();
    let addr = UnixAddr::abstract_name(b"rvisor-seqpkt").unwrap();
    table.bind(srv, addr.clone()).unwrap();
    table.listen(srv, 8, creds).unwrap();

    let cli = table.socket(UnixSockType::SeqPacket, creds).unwrap();
    table.connect(cli, &addr, creds, &mut deferred).unwrap();
    let (acc, _) = table.accept(srv, &mut deferred).unwrap();

    // Send 3 discrete packets including a 0-byte packet!
    table
        .send(cli, b"pkt-one", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();
    table
        .send(cli, b"", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();
    table
        .send(cli, b"packet-three", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();

    let mut buf = [0u8; 64];
    let r1 = table
        .recv(acc, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"pkt-one");
    assert!(r1.flags.contains(MsgFlags::EOR));

    // Zero-length seqpacket carries MSG_EOR (distinguishable from EOF!).
    let r2 = table
        .recv(acc, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(r2.bytes, 0);
    assert!(r2.flags.contains(MsgFlags::EOR));

    // Truncated seqpacket sets MSG_TRUNC and clears MSG_EOR.
    let mut tiny = [0u8; 4];
    let r3 = table
        .recv(acc, &mut tiny, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(r3.bytes, 4);
    assert_eq!(&tiny, b"pack");
    assert!(r3.flags.contains(MsgFlags::TRUNC));
    assert!(!r3.flags.contains(MsgFlags::EOR));

    // Close client -> EOF has bytes=0 and NO MSG_EOR.
    table.close(cli, &mut deferred).unwrap();
    let eof = table
        .recv(acc, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(eof.bytes, 0);
    assert!(!eof.flags.contains(MsgFlags::EOR));

    table.close(acc, &mut deferred).unwrap();
    table.close(srv, &mut deferred).unwrap();
}

// ===========================================================================
// 2. SCM_RIGHTS, Cycle Collector, and Hazard O:D11.4
// ===========================================================================

#[test]
fn t3_scm_rights_cap_stream_boundary_and_ctrunc() {
    let table = UnixTable::new();
    let releaser = RecordingReleaser::default();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(10, 1000, 1000);

    let (a, b) = table.socketpair(UnixSockType::Stream, creds).unwrap();

    // Exceeding SCM_MAX_FD (253) returns EINVAL.
    let too_many: Vec<FdHandle> = (0..=SCM_MAX_FD)
        .map(|i| FdHandle::foreign(i as u32, 1))
        .collect();
    assert_eq!(
        table.sendmsg(
            a,
            b"x",
            None,
            SendControl {
                rights: too_many,
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        ),
        Err(Errno::EINVAL)
    );

    // Exactly SCM_MAX_FD (253) succeeds!
    let exact: Vec<FdHandle> = (0..SCM_MAX_FD)
        .map(|i| FdHandle::foreign(i as u32, 1))
        .collect();
    table
        .sendmsg(
            a,
            b"max",
            None,
            SendControl {
                rights: exact,
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();

    // Receive with max_rights = 3 -> gets 3 rights, sets MSG_CTRUNC, defers release of 250!
    let mut buf = [0u8; 32];
    let out = table
        .recvmsg(
            b,
            &mut buf,
            MsgFlags::EMPTY,
            RecvControlLimit { max_rights: 3 },
            &mut deferred,
        )
        .unwrap();
    assert_eq!(&buf[..out.bytes], b"max");
    assert_eq!(out.rights.len(), 3);
    assert!(out.flags.contains(MsgFlags::CTRUNC));
    deferred.execute(None, Some(&releaser));
    assert_eq!(releaser.take().len(), SCM_MAX_FD - 3);

    // SOCK_STREAM must NOT coalesce plain bytes with a subsequent SCM_RIGHTS chunk!
    let passed = table.socket(UnixSockType::Dgram, creds).unwrap();
    table
        .send(a, b"plain-", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();
    table
        .sendmsg(
            a,
            b"withfd",
            None,
            SendControl {
                rights: vec![FdHandle::unix(passed)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();

    let r1 = table
        .recv(b, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"plain-");
    assert!(r1.rights.is_empty());

    let r2 = table
        .recv(b, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r2.bytes], b"withfd");
    assert_eq!(r2.rights, vec![FdHandle::unix(passed)]);
    assert_eq!(table.ref_counts(passed).unwrap().fd_refs, 2);
    assert_eq!(table.ref_counts(passed).unwrap().inflight_refs, 0);

    // Close both references to `passed`.
    assert!(!table.close(passed, &mut deferred).unwrap());
    assert!(table.close(passed, &mut deferred).unwrap());
    table.close(a, &mut deferred).unwrap();
    table.close(b, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn t3_a_refused_received_right_is_dropped_and_the_others_are_taken() {
    let table = UnixTable::new();
    let releaser = RecordingReleaser::default();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(10, 1000, 1000);
    let (a, b) = table.socketpair(UnixSockType::Dgram, creds).unwrap();

    let x = table.socket(UnixSockType::Dgram, creds).unwrap();
    let y = table.socket(UnixSockType::Dgram, creds).unwrap();
    let z = table.socket(UnixSockType::Dgram, creds).unwrap();
    let foreign = FdHandle::foreign(41, 1);
    table
        .sendmsg(
            a,
            b"four",
            None,
            SendControl {
                rights: vec![
                    FdHandle::unix(x),
                    FdHandle::unix(y),
                    foreign,
                    FdHandle::unix(z),
                ],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    for id in [x, y, z] {
        assert!(!table.close(id, &mut deferred).unwrap());
    }

    // A refused peek leaves the message and its references as they were.
    let mut buf = [0u8; 8];
    let limit = RecvControlLimit { max_rights: 8 };
    let peeked = table
        .recvmsg_taking_rights(b, &mut buf, MsgFlags::PEEK, limit, &mut deferred, |_, _| {
            false
        })
        .unwrap();
    assert!(peeked.rights.is_empty());
    assert!(peeked.flags.contains(MsgFlags::CTRUNC));
    for id in [x, y, z] {
        let refs = table.ref_counts(id).unwrap();
        assert_eq!((refs.fd_refs, refs.inflight_refs), (0, 1));
    }
    assert!(deferred.released_fds.is_empty());

    // A receive that refuses the second and third right takes the other two, and drops
    // the message's reference to each refused one.
    let out = table
        .recvmsg_taking_rights(
            b,
            &mut buf,
            MsgFlags::EMPTY,
            limit,
            &mut deferred,
            |fd, peek| {
                assert!(!peek);
                fd != FdHandle::unix(y) && fd != foreign
            },
        )
        .unwrap();
    assert_eq!(&buf[..out.bytes], b"four");
    assert_eq!(out.rights, vec![FdHandle::unix(x), FdHandle::unix(z)]);
    assert!(out.flags.contains(MsgFlags::CTRUNC));
    for id in [x, z] {
        let refs = table.ref_counts(id).unwrap();
        assert_eq!((refs.fd_refs, refs.inflight_refs), (1, 0));
    }
    assert!(!table.is_live(y));
    deferred.execute(None, Some(&releaser));
    assert_eq!(releaser.take(), vec![foreign]);

    for id in [x, z, a, b] {
        table.close(id, &mut deferred).unwrap();
    }
    assert_eq!(table.live_count(), 0);
}

#[test]
fn t3_a_peeked_right_is_taken_before_another_receive_can_remove_the_message() {
    let table = UnixTable::new();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(10, 1000, 1000);
    let limit = RecvControlLimit { max_rights: 4 };

    for sock_type in [UnixSockType::Dgram, UnixSockType::Stream] {
        let (a, b) = table.socketpair(sock_type, creds).unwrap();
        let right = FdHandle::foreign(7, 3);
        table
            .sendmsg(
                a,
                b"pk",
                None,
                SendControl {
                    rights: vec![right],
                    creds: None,
                },
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut done_tx = Some(done_tx);
        let mut buf = [0u8; 8];
        thread::scope(|scope| {
            let table = &table;
            let done_rx = &done_rx;
            let peeked = table
                .recvmsg_taking_rights(
                    b,
                    &mut buf,
                    MsgFlags::PEEK,
                    limit,
                    &mut deferred,
                    |fd, peek| {
                        assert!(peek);
                        assert_eq!(fd, right);
                        // A receive with no room for the right would drop it; it cannot
                        // have the message while the peek is taking its reference.
                        let done_tx = done_tx.take().expect("one right");
                        scope.spawn(move || {
                            let mut other = DeferredActions::new();
                            let mut other_buf = [0u8; 8];
                            let out = table.recvmsg(
                                b,
                                &mut other_buf,
                                MsgFlags::EMPTY,
                                RecvControlLimit { max_rights: 0 },
                                &mut other,
                            );
                            done_tx
                                .send((out.map(|o| o.bytes), other.released_fds))
                                .unwrap();
                        });
                        assert!(
                            done_rx
                                .recv_timeout(std::time::Duration::from_millis(200))
                                .is_err()
                        );
                        true
                    },
                )
                .unwrap();
            assert_eq!(&buf[..peeked.bytes], b"pk");
            assert_eq!(peeked.rights, vec![right]);
            assert!(!peeked.flags.contains(MsgFlags::CTRUNC));
        });
        assert_eq!(done_rx.recv().unwrap(), (Ok(2), vec![right]));

        table.close(a, &mut deferred).unwrap();
        table.close(b, &mut deferred).unwrap();
    }
    assert_eq!(table.live_count(), 0);
}

#[test]
fn t3_cycle_collector_self_multi_hop_accept_queue_and_partial_rescue() {
    let table = UnixTable::new();
    let releaser = RecordingReleaser::default();
    let notifier = RecordingNotifier::default();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(1, 0, 0);

    // 1. Self-cycle (A -> A) carrying a foreign FD.
    let self_sock = table.socket(UnixSockType::Dgram, creds).unwrap();
    let self_addr = UnixAddr::abstract_name(b"self-cycle").unwrap();
    table.bind(self_sock, self_addr.clone()).unwrap();
    let foreign_fd = FdHandle::foreign(999, 7);
    table
        .sendmsg(
            self_sock,
            b"self",
            Some(&self_addr),
            SendControl {
                rights: vec![FdHandle::unix(self_sock), foreign_fd],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    // Close FD-table ref: socket stays alive via inflight_refs = 1.
    assert!(!table.close(self_sock, &mut deferred).unwrap());
    assert!(table.is_live(self_sock));

    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.collected, 1);
    assert_eq!(stats.released_foreign_fds, 1);
    assert!(!table.is_live(self_sock));
    deferred.execute(Some(&notifier), Some(&releaser));
    assert_eq!(releaser.take(), vec![foreign_fd]);

    // 2. 2-node cycle (A <-> B) via socketpair.
    let (a, b) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    table
        .sendmsg(
            a,
            b"1",
            None,
            SendControl {
                rights: vec![FdHandle::unix(a)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .sendmsg(
            b,
            b"2",
            None,
            SendControl {
                rights: vec![FdHandle::unix(b)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    assert!(!table.close(a, &mut deferred).unwrap());
    assert!(!table.close(b, &mut deferred).unwrap());
    assert_eq!(table.live_count(), 2);

    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.collected, 2);
    assert_eq!(table.live_count(), 0);

    // 3. 3-node cycle (C1 -> C2 -> C3 -> C1) PLUS a live socket referenced by C1
    //    (verifying surviving live socket's inflight_refs is accurately decremented!).
    let live_bystander = table.socket(UnixSockType::Dgram, creds).unwrap();
    let (c1, c1_p) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    let (c2, c2_p) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    let (c3, c3_p) = table.socketpair(UnixSockType::Stream, creds).unwrap();

    // Put c2 inside c1's recv queue (sent via c1_p), c3 inside c2's, c1 inside c3's.
    table
        .sendmsg(
            c1_p,
            b"a",
            None,
            SendControl {
                rights: vec![FdHandle::unix(c2), FdHandle::unix(live_bystander)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .sendmsg(
            c2_p,
            b"b",
            None,
            SendControl {
                rights: vec![FdHandle::unix(c3)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .sendmsg(
            c3_p,
            b"c",
            None,
            SendControl {
                rights: vec![FdHandle::unix(c1)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();

    // Close peers c1_p/c2_p/c3_p and cycle nodes c1/c2/c3.
    for id in [c1_p, c2_p, c3_p, c1, c2, c3] {
        table.close(id, &mut deferred).unwrap();
    }
    assert_eq!(table.ref_counts(live_bystander).unwrap().inflight_refs, 1);

    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.collected, 3);
    assert!(!table.is_live(c1));
    assert!(!table.is_live(c2));
    assert!(!table.is_live(c3));
    // Surviving bystander still live AND its inflight_refs was cleanly decremented back to 0!
    assert!(table.is_live(live_bystander));
    assert_eq!(table.ref_counts(live_bystander).unwrap().inflight_refs, 0);
    assert!(table.close(live_bystander, &mut deferred).unwrap());

    // 4. Partial cycle rescued by an external live root:
    //    `root` -> `x` -> `y` -> `x`. Neither `x` nor `y` may be collected!
    let (root_r, root_w) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    let (x, y) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    table
        .sendmsg(
            x,
            b"x",
            None,
            SendControl {
                rights: vec![FdHandle::unix(x)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .sendmsg(
            y,
            b"y",
            None,
            SendControl {
                rights: vec![FdHandle::unix(y)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .sendmsg(
            root_w,
            b"anchor",
            None,
            SendControl {
                rights: vec![FdHandle::unix(x)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table.close(x, &mut deferred).unwrap();
    table.close(y, &mut deferred).unwrap();

    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.candidates, 2);
    assert_eq!(stats.rescued, 2);
    assert_eq!(stats.collected, 0);
    assert!(table.is_live(x));
    assert!(table.is_live(y));

    // Closing `root_r` and `root_w` detaches the anchor; next GC collects x and y!
    table.close(root_r, &mut deferred).unwrap();
    table.close(root_w, &mut deferred).unwrap();
    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.collected, 2);
    assert_eq!(table.live_count(), 0);

    // 5. Cycle through a listening socket's unaccepted backlog (L -> U -> L).
    let listener = table.socket(UnixSockType::Stream, creds).unwrap();
    let laddr = UnixAddr::abstract_name(b"accept-cycle").unwrap();
    table.bind(listener, laddr.clone()).unwrap();
    table.listen(listener, 4, creds).unwrap();
    let client = table.socket(UnixSockType::Stream, creds).unwrap();
    table.connect(client, &laddr, creds, &mut deferred).unwrap();
    // Client sends `listener` into the unaccepted peer sitting in `listener.accept_queue`!
    table
        .sendmsg(
            client,
            b"trap",
            None,
            SendControl {
                rights: vec![FdHandle::unix(listener)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    // Close listener FD (now only referenced inside its own unaccepted child's recv queue!).
    assert!(!table.close(listener, &mut deferred).unwrap());
    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.collected, 2); // Both listener and unaccepted child collected!
    assert!(!table.is_live(listener));
    // Client (still live!) was notified with POLLHUP | POLLERR!
    deferred.execute(Some(&notifier), None);
    let wakes = notifier.take();
    assert!(
        wakes
            .iter()
            .any(|w| w.token == client.wait_token() && w.readiness.contains(Readiness::HUP))
    );
    table.close(client, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);

    // 6. Deep 500-node cycle (verifies iterative O(1)-stack collection, no recursion overflow).
    let mut ring = Vec::with_capacity(500);
    for i in 0..500usize {
        let s = table.socket(UnixSockType::Dgram, creds).unwrap();
        let a = UnixAddr::abstract_name(format!("ring-{i}").as_bytes()).unwrap();
        table.bind(s, a.clone()).unwrap();
        ring.push((s, a));
    }
    for i in 0..500usize {
        let next = (i + 1) % 500;
        table
            .sendmsg(
                ring[i].0,
                b"r",
                Some(&ring[next].1),
                SendControl {
                    rights: vec![FdHandle::unix(ring[i].0)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();
    }
    for (s, _) in &ring {
        assert!(!table.close(*s, &mut deferred).unwrap());
    }
    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(stats.collected, 500);
    assert_eq!(table.live_count(), 0);
}

#[test]
fn t3_hazard_o_d11_4_socket_pinned_only_by_blocked_recvmsg_survives_gc() {
    let table = Arc::new(UnixTable::new());
    let notifier = Arc::new(CondvarNotifier::default());
    let creds = PeerCredentials::new(77, 1000, 1000);

    // Create a connected pair (receiver, sender).
    let (receiver, sender) = table.socketpair(UnixSockType::Stream, creds).unwrap();

    // Thread 1 simulates a task blocked in `recvmsg(receiver)`:
    // It pins `receiver` (`blocker_pins = 1`) before sleeping on the notifier.
    let table_t = Arc::clone(&table);
    let notifier_t = Arc::clone(&notifier);
    let pinned_ready = Arc::new((Mutex::new(false), Condvar::new()));
    let pinned_ready_t = Arc::clone(&pinned_ready);

    let reader_thread = thread::spawn(move || {
        let pin = table_t.pin_blocker_guard(receiver).unwrap();

        // Enter blocked recvmsg; signal the main thread only AFTER observing EAGAIN
        // so the thread is guaranteed to be sleeping on `notifier_t` during GC.
        let mut buf = [0u8; 64];
        let mut local_deferred = DeferredActions::new();
        let mut signaled = false;
        let out = loop {
            let seen = notifier_t.wake_count();
            match table_t.recv(receiver, &mut buf, MsgFlags::EMPTY, &mut local_deferred) {
                Ok(o) => break o,
                Err(Errno::EAGAIN) => {
                    if !signaled {
                        signaled = true;
                        let (mu, cv) = &*pinned_ready_t;
                        *mu.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    let _ = notifier_t.wait_since(seen);
                }
                Err(e) => panic!("unexpected recvmsg error while pinned: {e:?}"),
            }
        };
        local_deferred.execute(Some(&*notifier_t), None);
        pin.release(&mut local_deferred).unwrap();
        (out, buf)
    });

    // Wait until Thread 1 has pinned `receiver` and entered blocked `recvmsg`.
    {
        let (mu, cv) = &*pinned_ready;
        let mut g = mu.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
    }

    let mut deferred = DeferredActions::new();
    // Send `receiver` itself into `receiver`'s queue (classic self-referential in-flight FD)
    // WITHOUT waking Thread 1 yet — first test the exact O:D11.4 state:
    //   fd_refs == 0, inflight_refs == 1, blocker_pins == 1!
    let mut dummy_deferred = DeferredActions::new();
    table
        .sendmsg(
            sender,
            b"survivor",
            None,
            SendControl {
                rights: vec![FdHandle::unix(receiver)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut dummy_deferred,
        )
        .unwrap();

    // Sibling closes the LAST FD-table entry to `receiver`!
    assert!(!table.close(receiver, &mut deferred).unwrap());
    let refs = table.ref_counts(receiver).unwrap();
    assert_eq!(refs.fd_refs, 0, "zero FD-table entries left");
    assert_eq!(refs.inflight_refs, 1, "one in-flight ref queued");
    assert_eq!(refs.blocker_pins, 1, "one active recvmsg blocker pin");

    // Run GC! Under Hazard O:D11.4, `receiver` MUST SURVIVE!
    let stats = table.collect_garbage(&mut deferred);
    assert_eq!(
        stats.collected, 0,
        "O:D11.4 violated: pinned socket was collected!"
    );
    assert!(table.is_live(receiver));

    // Now deliver the wake to Thread 1 so blocked `recvmsg` completes and receives `receiver` back!
    dummy_deferred.execute(Some(&*notifier), None);
    let (recv_out, recv_buf) = reader_thread.join().unwrap();
    assert_eq!(&recv_buf[..recv_out.bytes], b"survivor");
    assert_eq!(recv_out.rights, vec![FdHandle::unix(receiver)]);

    // Thread 1 now owns a fresh FD reference (`fd_refs == 1, inflight_refs == 0, blocker_pins == 0`).
    let refs_after = table.ref_counts(receiver).unwrap();
    assert_eq!(refs_after.fd_refs, 1);
    assert_eq!(refs_after.inflight_refs, 0);
    assert_eq!(refs_after.blocker_pins, 0);

    // Companion negative check: put `receiver` back in flight, close FD, with NO blocker pin -> GC collects!
    table
        .sendmsg(
            sender,
            b"now-garbage",
            None,
            SendControl {
                rights: vec![FdHandle::unix(receiver)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    assert!(!table.close(receiver, &mut deferred).unwrap());
    let stats2 = table.collect_garbage(&mut deferred);
    assert_eq!(stats2.collected, 1);
    assert!(!table.is_live(receiver));

    table.close(sender, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

// ===========================================================================
// 3. Multi-threaded Concurrent Connect / Send / Recv / Close / GC Stress Test
// ===========================================================================

#[test]
fn t3_multithreaded_concurrent_connect_send_recv_close_gc_stress() {
    let table = Arc::new(UnixTable::new());
    let creds = PeerCredentials::new(1000, 1000, 1000);
    let mut deferred = DeferredActions::new();

    // Shared abstract listeners and dgram endpoints contended by all worker threads.
    let stream_addr = UnixAddr::abstract_name(b"stress-stream").unwrap();
    let listener = table.socket(UnixSockType::Stream, creds).unwrap();
    table.bind(listener, stream_addr.clone()).unwrap();
    table.listen(listener, 128, creds).unwrap();

    let dgram_addr = UnixAddr::abstract_name(b"stress-dgram").unwrap();
    let dgram_srv = table.socket(UnixSockType::Dgram, creds).unwrap();
    table.bind(dgram_srv, dgram_addr.clone()).unwrap();

    let num_workers = 8usize;
    let iters_per_worker = 150usize;
    let total_accepted = Arc::new(AtomicUsize::new(0));
    let done_workers = Arc::new(AtomicUsize::new(0));

    // Dedicated acceptor thread racing against client connects, closes, and GC.
    let table_acc = Arc::clone(&table);
    let accepted_cnt = Arc::clone(&total_accepted);
    let done_acc = Arc::clone(&done_workers);
    let acceptor = thread::spawn(move || {
        let mut d = DeferredActions::new();
        let mut buf = [0u8; 64];
        let mut draining = false;
        loop {
            match table_acc.accept(listener, &mut d) {
                Ok((peer, _)) => {
                    accepted_cnt.fetch_add(1, Ordering::Relaxed);
                    let _ = table_acc.recv(peer, &mut buf, MsgFlags::DONTWAIT, &mut d);
                    let _ = table_acc.send(peer, b"ack", MsgFlags::DONTWAIT, creds, &mut d);
                    let _ = table_acc.close(peer, &mut d);
                    d.clear();
                }
                Err(Errno::EAGAIN) => {
                    if draining {
                        break;
                    }
                    if done_acc.load(Ordering::Acquire) == num_workers {
                        // All workers have finished (Release -> Acquire); drain every
                        // connection enqueued between our previous EAGAIN and their exit
                        // through the normal Ok arm so each accepted endpoint is closed.
                        draining = true;
                    } else {
                        thread::yield_now();
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Dedicated GC thread running concurrently with heavy socket traffic.
    let table_gc = Arc::clone(&table);
    let done_gc = Arc::clone(&done_workers);
    let gc_thread = thread::spawn(move || {
        let mut d = DeferredActions::new();
        let mut cycles = 0usize;
        loop {
            let _ = table_gc.collect_garbage(&mut d);
            d.clear();
            cycles += 1;
            if done_gc.load(Ordering::Acquire) >= num_workers {
                break;
            }
            thread::yield_now();
        }
        cycles
    });

    // Worker threads concurrently executing socketpair I/O, connect/send/recv/close,
    // self-connects, and cyclic SCM_RIGHTS drops.
    let mut handles = Vec::with_capacity(num_workers);
    for tid in 0..num_workers {
        let t = Arc::clone(&table);
        let sa = stream_addr.clone();
        let da = dgram_addr.clone();
        let done = Arc::clone(&done_workers);
        handles.push(thread::spawn(move || {
            let mut d = DeferredActions::new();
            let mut buf = [0u8; 64];
            for i in 0..iters_per_worker {
                // 1) Stream connect + bidirectional I/O + close.
                let c = t.socket(UnixSockType::Stream, creds).unwrap();
                if t.connect(c, &sa, creds, &mut d).is_ok() {
                    let _ = t.send(c, b"ping", MsgFlags::DONTWAIT, creds, &mut d);
                    let _ = t.recv(c, &mut buf, MsgFlags::DONTWAIT, &mut d);
                    let _ = t.shutdown(c, ShutdownHow::Both, &mut d);
                }
                let _ = t.close(c, &mut d);

                // 2) Socketpair bidirectional send/recv + occasional cycle.
                let (p1, p2) = t.socketpair(UnixSockType::Stream, creds).unwrap();
                if i % 7 == 0 {
                    let _ = t.sendmsg(
                        p1,
                        b"cyc",
                        None,
                        SendControl {
                            rights: vec![FdHandle::unix(p1)],
                            creds: None,
                        },
                        MsgFlags::DONTWAIT,
                        creds,
                        &mut d,
                    );
                    let _ = t.sendmsg(
                        p2,
                        b"cyc",
                        None,
                        SendControl {
                            rights: vec![FdHandle::unix(p2)],
                            creds: None,
                        },
                        MsgFlags::DONTWAIT,
                        creds,
                        &mut d,
                    );
                } else {
                    let _ = t.send(p1, b"hello", MsgFlags::DONTWAIT, creds, &mut d);
                    let _ = t.recv(p2, &mut buf, MsgFlags::DONTWAIT, &mut d);
                }
                let _ = t.close(p1, &mut d);
                let _ = t.close(p2, &mut d);

                // 3) Dgram self-connect and shared server send.
                let dg = t.socket(UnixSockType::Dgram, creds).unwrap();
                let my_addr = UnixAddr::abstract_name(format!("dg-{tid}-{i}").as_bytes()).unwrap();
                if t.bind(dg, my_addr.clone()).is_ok() {
                    let _ = t.connect(dg, &my_addr, creds, &mut d);
                    let _ = t.send(dg, b"self", MsgFlags::DONTWAIT, creds, &mut d);
                    let _ = t.recv(dg, &mut buf, MsgFlags::DONTWAIT, &mut d);
                }
                let _ = t.sendmsg(
                    dg,
                    b"to-srv",
                    Some(&da),
                    SendControl::default(),
                    MsgFlags::DONTWAIT,
                    creds,
                    &mut d,
                );
                let _ = t.close(dg, &mut d);
                d.clear();
            }
            done.fetch_add(1, Ordering::Release);
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    acceptor.join().unwrap();
    let gc_cycles = gc_thread.join().unwrap();
    assert!(gc_cycles > 0);
    assert!(total_accepted.load(Ordering::Relaxed) > 0);

    // Clean up shared endpoints and collect any remaining stress cycles.
    table.close(listener, &mut deferred).unwrap();
    table.close(dgram_srv, &mut deferred).unwrap();
    let _ = table.collect_garbage(&mut deferred);
    assert_eq!(table.live_count(), 0);
}

// ===========================================================================
// 4. Snapshot, Restore (Resume), and Clone Round-Trip (Unix + InterfaceTable)
// ===========================================================================

#[test]
fn t3_t4_snapshot_restore_and_clone_roundtrip() {
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(300, 1000, 1000);

    // --- UnixTable snapshot/restore/clone ---
    let unix = UnixTable::new();
    let (a, b) = unix.socketpair(UnixSockType::Stream, creds).unwrap();
    unix.setsockopt(
        b,
        SOL_SOCKET,
        16, /* SO_PASSCRED */
        &1i32.to_ne_bytes(),
    )
    .unwrap();
    let foreign = FdHandle::foreign(12, 3);
    unix.sendmsg(
        a,
        b"queued-across-snapshot",
        None,
        SendControl {
            rights: vec![foreign],
            creds: Some(creds),
        },
        MsgFlags::EMPTY,
        creds,
        &mut deferred,
    )
    .unwrap();

    let srv = unix.socket(UnixSockType::Stream, creds).unwrap();
    let srv_addr = UnixAddr::abstract_name(b"snap-srv").unwrap();
    unix.bind(srv, srv_addr.clone()).unwrap();
    unix.listen(srv, 8, creds).unwrap();

    let snap = unix.snapshot();
    let encoded = snap.encode();
    let decoded = UnixTableSnapshot::decode(&encoded).unwrap();
    assert_eq!(snap, decoded);

    // Resume preserves exact epoch, connected pair, queued bytes, rights, creds, listener!
    let resumed = UnixTable::restore_resume(&decoded);
    assert_eq!(resumed.sandbox_epoch(), SandboxEpoch::INITIAL);
    let mut buf = [0u8; 64];
    let r = resumed
        .recv(b, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r.bytes], b"queued-across-snapshot");
    assert_eq!(r.rights, vec![foreign]);
    assert_eq!(r.creds, Some(creds));
    // Connected pair continues exchanging data after Resume!
    resumed
        .send(
            b,
            b"reply-after-resume",
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    let r_back = resumed
        .recv(a, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r_back.bytes], b"reply-after-resume");

    // Clone ALSO preserves connected Unix socket pairs, queued data, and abstract bindings!
    let cloned_epoch = SandboxEpoch(42);
    let cloned = UnixTable::restore_clone(&decoded, cloned_epoch);
    assert_eq!(cloned.sandbox_epoch(), cloned_epoch);
    let rc = cloned
        .recv(b, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..rc.bytes], b"queued-across-snapshot");
    assert_eq!(rc.rights, vec![foreign]);
    let new_cli = cloned.socket(UnixSockType::Stream, creds).unwrap();
    cloned
        .connect(new_cli, &srv_addr, creds, &mut deferred)
        .unwrap();
    let (acc, _) = cloned.accept(srv, &mut deferred).unwrap();
    cloned
        .send(new_cli, b"clone-ok", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();
    let r_acc = cloned
        .recv(acc, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r_acc.bytes], b"clone-ok");

    // --- InterfaceTable snapshot/restore/clone with eth0 IPv6 + MAC renumbering ---
    let id1 = JobId::new(0x0012, 0x0000_0000_0000_abcd);
    let id2 = JobId::new(0x0099, 0x1234_5678_9abc_def0);
    let ident1 = SandboxNetworkIdentity::new_default(id1);
    let ifaces = InterfaceTable::new_sandbox_default(ident1, DEFAULT_ETH0_MTU);

    let if_snap = ifaces.snapshot();
    let if_bytes = if_snap.encode();
    let if_decoded = InterfaceTableSnapshot::decode(&if_bytes).unwrap();
    assert_eq!(if_snap, if_decoded);

    // Resume keeps identical IPv6, MAC, and epoch.
    let if_resumed = InterfaceTable::restore_resume(&if_decoded);
    assert_eq!(if_resumed.identity(), ident1);
    assert_eq!(
        if_resumed.get_by_index(ETH0_IFINDEX).unwrap().mac,
        ident1.mac
    );

    // Clone renumbers eth0 IPv6, control IPv6, MAC, and route prefsrc/dst while keeping IPv4 & lo!
    let if_cloned = InterfaceTable::restore_clone(&if_decoded, id2);
    assert_eq!(if_cloned.identity().job_id, id2);
    assert_eq!(if_cloned.identity().epoch, SandboxEpoch(1));
    assert_ne!(if_cloned.identity().ipv6_addr, ident1.ipv6_addr);
    assert_ne!(if_cloned.identity().mac, ident1.mac);
    assert_eq!(
        DEFAULT_PRIVATE_PREFIX.extract_job_id(if_cloned.identity().ipv6_addr),
        Some(id2)
    );

    let eth0_cloned = if_cloned.get_by_index(ETH0_IFINDEX).unwrap();
    assert_eq!(eth0_cloned.mac, id2.derive_mac());
    assert!(
        eth0_cloned
            .addrs
            .iter()
            .any(|a| a.addr == IpAddr::V6(if_cloned.identity().ipv6_addr))
    );
    assert!(
        !eth0_cloned
            .addrs
            .iter()
            .any(|a| a.addr == IpAddr::V6(ident1.ipv6_addr))
    );
    assert!(
        eth0_cloned
            .addrs
            .iter()
            .any(|a| a.addr == IpAddr::V4(DEFAULT_LOCAL_IPV4))
    );
    // All IPv6 routes updated away from old IPv6 address.
    assert!(
        if_cloned
            .routes()
            .iter()
            .all(|r| r.prefsrc != Some(IpAddr::V6(ident1.ipv6_addr))
                && r.dst != Some(IpAddr::V6(ident1.ipv6_addr)))
    );
    assert!(
        if_cloned
            .routes()
            .iter()
            .any(|r| r.prefsrc == Some(IpAddr::V6(if_cloned.identity().ipv6_addr)))
    );
}

// ===========================================================================
// 5. Package T4: Sandbox Addressing Bijection & Route Netlink Wire Format
// ===========================================================================

#[test]
fn t4_sandbox_ipv6_bijection_control_prefix_and_mac() {
    let custom_priv = Ipv6Prefix48::from_segments(0xfd12, 0x3456, 0x789a);
    let custom_ctrl = Ipv6Prefix48::from_segments(0xfd12, 0x3456, 0x789b);
    assert!(custom_priv.is_ula());
    assert!(DEFAULT_PRIVATE_PREFIX.is_ula());
    assert!(DEFAULT_CONTROL_PREFIX.is_ula());
    assert_ne!(DEFAULT_PRIVATE_PREFIX, DEFAULT_CONTROL_PREFIX);

    let ids = [
        JobId::new(0, 0),
        JobId::new(1, 1),
        JobId::new(0x1234, 0xdead_beef_cafe_babe),
        JobId::new(u16::MAX, u64::MAX),
    ];

    for id in ids {
        assert_eq!(JobId::from_be_bytes(id.to_be_bytes()), id);

        let v6 = custom_priv.derive_ipv6(id);
        let ctrl_v6 = custom_ctrl.derive_ipv6(id);
        assert_eq!(custom_priv.extract_job_id(v6), Some(id));
        assert_eq!(custom_ctrl.extract_job_id(ctrl_v6), Some(id));
        // Strictly disjoint namespaces!
        assert_eq!(custom_ctrl.extract_job_id(v6), None);
        assert_eq!(custom_priv.extract_job_id(ctrl_v6), None);

        let mac = id.derive_mac();
        assert_eq!(mac[0] & 0x01, 0, "MAC must be unicast");
        assert_eq!(mac[0] & 0x02, 0x02, "MAC must be locally administered");
    }

    assert_ne!(JobId::new(0, 1).derive_mac(), JobId::new(0, 2).derive_mac());
}

#[test]
fn t4_netlink_route_wire_format_getlink_getaddr_getroute_and_errors() {
    // Verify exact Linux ABI header lengths and alignment helper.
    assert_eq!(NlMsgHeader::LEN, 16);
    assert_eq!(NlMsgErr::LEN, 20);
    assert_eq!(IfInfoMsg::LEN, 16);
    assert_eq!(IfAddrMsg::LEN, 8);
    assert_eq!(RtMsg::LEN, 12);
    assert_eq!(RtAttrHeader::LEN, 4);
    assert_eq!(nla_align(5), 8);
    assert_eq!(nla_align(7), 8);
    assert_eq!(nla_align(8), 8);
    assert_eq!(nla_align(9), 12);
    assert_eq!(nlmsg_align(17), 20);

    let sid = JobId::new(0x0007, 0x0000_0000_0000_0042);
    let ident = SandboxNetworkIdentity::new_default(sid);
    let mut ifaces = InterfaceTable::new_sandbox_default(ident, DEFAULT_ETH0_MTU);
    // Add an explicit gateway route to verify RTA_GATEWAY encoding.
    ifaces
        .add_route(RouteEntry {
            family: AF_INET as u8,
            dst: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0))),
            dst_len: 8,
            gateway: Some(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))),
            prefsrc: Some(IpAddr::V4(DEFAULT_LOCAL_IPV4)),
            oif: ETH0_IFINDEX,
            table: RT_TABLE_MAIN,
            protocol: RTPROT_STATIC,
            scope: RT_SCOPE_UNIVERSE,
            route_type: RTN_UNICAST,
            priority: 100,
            flags: 0,
        })
        .unwrap();

    let mut ports = NetlinkPortTable::new();
    let mut sock = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(1)).unwrap();
    let bound = sock
        .bind(
            NetlinkAddr {
                port_id: 0,
                groups: 0,
            },
            &mut ports,
        )
        .unwrap();
    assert_ne!(bound.port_id, 0);
    assert_eq!(sock.getsockname(), bound);

    // Duplicate port_id bind must fail with EADDRINUSE.
    let mut sock2 = NetlinkSocket::new(SOCK_DGRAM, NETLINK_ROUTE, WaitToken(2)).unwrap();
    assert_eq!(
        sock2.bind(
            NetlinkAddr {
                port_id: bound.port_id,
                groups: 0,
            },
            &mut ports,
        ),
        Err(net_errno::EADDRINUSE)
    );

    let mut deferred = DeferredActions::new();
    let mut rx = vec![0u8; 32 * 1024];

    // --- 1. RTM_GETLINK dump (1-byte rtgenmsg like glibc/musl getifaddrs) ---
    let mut req = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 101, 0);
    req.push_payload(&[AF_UNSPEC as u8]);
    let wire_req = req.finish();
    sock.send(&wire_req, &mut ports, &ifaces, &mut deferred)
        .unwrap();
    assert!(sock.poll_readiness().contains(Readiness::IN));

    // Verify MSG_PEEK + MSG_TRUNC reports full message length.
    let mut tiny = [0u8; 8];
    let peek = sock
        .recv(&mut tiny, MsgFlags::PEEK | MsgFlags::TRUNC)
        .unwrap();
    assert!(peek.flags.contains(MsgFlags::TRUNC));
    assert!(peek.bytes > 64);

    let recvd = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    assert_eq!(recvd.bytes, peek.bytes);
    assert_eq!(recvd.src.port_id, 0);

    let msgs = parse_netlink_messages(&rx[..recvd.bytes]).unwrap();
    assert_eq!(msgs.len(), 2); // lo + eth0 (NLMSG_DONE follows in its own datagram)
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWLINK);
    assert_eq!(msgs[0].header.nlmsg_flags & NLM_F_MULTI, NLM_F_MULTI);
    assert_eq!(msgs[0].header.nlmsg_seq, 101);
    assert_eq!(msgs[0].header.nlmsg_pid, bound.port_id);

    // Decode `lo` ifinfomsg + rtattrs + verify exact 4-byte NLA_ALIGN padding on `"lo\0"`.
    let lo_info = IfInfoMsg::from_bytes(msgs[0].payload).unwrap();
    assert_eq!(lo_info.ifi_index, LO_IFINDEX as i32);
    assert_eq!(lo_info.ifi_type, ARPHRD_LOOPBACK);
    assert_eq!(lo_info.ifi_flags, IFF_UP | IFF_LOOPBACK | IFF_RUNNING);
    let lo_attrs = parse_rtattrs(&msgs[0].payload[IfInfoMsg::LEN..]).unwrap();
    let lo_name = lo_attrs.iter().find(|a| a.rta_type == IFLA_IFNAME).unwrap();
    assert_eq!(lo_name.value, b"lo\0");
    assert_eq!(lo_name.rta_len, 7); // 4 + 3 unaligned; padded to 8 on wire!
    let lo_mtu = lo_attrs.iter().find(|a| a.rta_type == IFLA_MTU).unwrap();
    assert_eq!(
        u32::from_ne_bytes(lo_mtu.value.try_into().unwrap()),
        DEFAULT_LO_MTU
    );

    // Decode `eth0` ifinfomsg + all required attributes.
    let eth0_info = IfInfoMsg::from_bytes(msgs[1].payload).unwrap();
    assert_eq!(eth0_info.ifi_index, ETH0_IFINDEX as i32);
    assert_eq!(eth0_info.ifi_type, ARPHRD_ETHER);
    assert_eq!(
        eth0_info.ifi_flags,
        IFF_UP | IFF_BROADCAST | IFF_RUNNING | IFF_MULTICAST
    );
    let eth0_attrs = parse_rtattrs(&msgs[1].payload[IfInfoMsg::LEN..]).unwrap();
    assert_eq!(
        eth0_attrs
            .iter()
            .find(|a| a.rta_type == IFLA_IFNAME)
            .unwrap()
            .value,
        b"eth0\0"
    );
    assert_eq!(
        u32::from_ne_bytes(
            eth0_attrs
                .iter()
                .find(|a| a.rta_type == IFLA_MTU)
                .unwrap()
                .value
                .try_into()
                .unwrap()
        ),
        DEFAULT_ETH0_MTU
    );
    assert_eq!(
        eth0_attrs
            .iter()
            .find(|a| a.rta_type == IFLA_ADDRESS)
            .unwrap()
            .value,
        &ident.mac
    );
    assert_eq!(
        eth0_attrs
            .iter()
            .find(|a| a.rta_type == IFLA_BROADCAST)
            .unwrap()
            .value,
        &[0xff; 6]
    );
    assert_eq!(
        eth0_attrs
            .iter()
            .find(|a| a.rta_type == IFLA_OPERSTATE)
            .unwrap()
            .value,
        &[IF_OPER_UP]
    );
    assert_eq!(
        u32::from_ne_bytes(
            eth0_attrs
                .iter()
                .find(|a| a.rta_type == IFLA_TXQLEN)
                .unwrap()
                .value
                .try_into()
                .unwrap()
        ),
        DEFAULT_TXQLEN
    );

    // Following datagram is NLMSG_DONE with matching seq and pid (Linux netlink_dump framing).
    let r_done = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let done_msgs = parse_netlink_messages(&rx[..r_done.bytes]).unwrap();
    assert_eq!(done_msgs.len(), 1);
    assert_eq!(done_msgs[0].header.nlmsg_type, NLMSG_DONE);
    assert_eq!(done_msgs[0].header.nlmsg_seq, 101);
    assert_eq!(done_msgs[0].header.nlmsg_pid, bound.port_id);

    // --- 2. Targeted RTM_GETLINK by IFLA_IFNAME with NLM_F_ACK ---
    let mut get_eth0 = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST | NLM_F_ACK, 102, 0);
    get_eth0.push_payload(&IfInfoMsg::default().to_bytes());
    get_eth0.push_attr_cstr(IFLA_IFNAME, "eth0");
    sock.send(&get_eth0.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r_link = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let link_msgs = parse_netlink_messages(&rx[..r_link.bytes]).unwrap();
    assert_eq!(link_msgs.len(), 1);
    assert_eq!(link_msgs[0].header.nlmsg_type, RTM_NEWLINK);
    assert_eq!(link_msgs[0].header.nlmsg_flags & NLM_F_MULTI, 0);
    assert_eq!(
        IfInfoMsg::from_bytes(link_msgs[0].payload)
            .unwrap()
            .ifi_index,
        ETH0_IFINDEX as i32
    );
    // Second queued datagram is the NLM_F_ACK (NLMSG_ERROR with error == 0).
    let r_ack = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let ack_msgs = parse_netlink_messages(&rx[..r_ack.bytes]).unwrap();
    assert_eq!(ack_msgs[0].header.nlmsg_type, NLMSG_ERROR);
    assert_eq!(NlMsgErr::from_bytes(ack_msgs[0].payload).unwrap().error, 0);

    // Targeted RTM_GETLINK for unknown index returns NLMSG_ERROR(-ENODEV).
    let mut bad_idx = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST, 103, 0);
    bad_idx.push_payload(
        &IfInfoMsg {
            ifi_index: 999,
            ..IfInfoMsg::default()
        }
        .to_bytes(),
    );
    sock.send(&bad_idx.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r_err = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let err_msgs = parse_netlink_messages(&rx[..r_err.bytes]).unwrap();
    assert_eq!(err_msgs[0].header.nlmsg_type, NLMSG_ERROR);
    assert_eq!(
        NlMsgErr::from_bytes(err_msgs[0].payload).unwrap().error,
        -Errno::ENODEV.raw()
    );

    // --- 3. RTM_GETADDR dump (IPv4 + IPv6) ---
    let mut req_addr = NetlinkMsgBuilder::new(RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, 201, 0);
    req_addr.push_payload(&[AF_UNSPEC as u8]);
    sock.send(&req_addr.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r_addr = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let addr_msgs = parse_netlink_messages(&rx[..r_addr.bytes]).unwrap();
    // 4 addresses (127.0.0.1, ::1, 100.64.0.2, sandbox_ipv6); NLMSG_DONE follows in its own datagram.
    assert_eq!(addr_msgs.len(), 4);

    let mut saw_lo_v4 = false;
    let mut saw_lo_v6 = false;
    let mut saw_eth0_v4 = false;
    let mut saw_eth0_v6 = false;
    for m in &addr_msgs {
        assert_eq!(m.header.nlmsg_type, RTM_NEWADDR);
        assert_eq!(m.header.nlmsg_seq, 201);
        let a = IfAddrMsg::from_bytes(m.payload).unwrap();
        let attrs = parse_rtattrs(&m.payload[IfAddrMsg::LEN..]).unwrap();
        let flags_attr = attrs.iter().find(|x| x.rta_type == IFA_FLAGS).unwrap();
        assert_eq!(
            u32::from_ne_bytes(flags_attr.value.try_into().unwrap()),
            IFA_F_PERMANENT
        );
        let addr_val = attrs
            .iter()
            .find(|x| x.rta_type == IFA_ADDRESS)
            .unwrap()
            .value;
        match (a.ifa_index, a.ifa_family as u16) {
            (LO_IFINDEX, AF_INET) => {
                assert_eq!(addr_val, &LOOPBACK_IPV4.octets());
                assert_eq!(
                    attrs
                        .iter()
                        .find(|x| x.rta_type == IFA_LOCAL)
                        .unwrap()
                        .value,
                    &LOOPBACK_IPV4.octets()
                );
                assert_eq!(
                    attrs
                        .iter()
                        .find(|x| x.rta_type == IFA_LABEL)
                        .unwrap()
                        .value,
                    b"lo\0"
                );
                saw_lo_v4 = true;
            }
            (LO_IFINDEX, AF_INET6) => {
                assert_eq!(addr_val, &LOOPBACK_IPV6.octets());
                saw_lo_v6 = true;
            }
            (ETH0_IFINDEX, AF_INET) => {
                assert_eq!(addr_val, &DEFAULT_LOCAL_IPV4.octets());
                assert_eq!(
                    attrs
                        .iter()
                        .find(|x| x.rta_type == IFA_LOCAL)
                        .unwrap()
                        .value,
                    &DEFAULT_LOCAL_IPV4.octets()
                );
                assert_eq!(
                    attrs
                        .iter()
                        .find(|x| x.rta_type == IFA_LABEL)
                        .unwrap()
                        .value,
                    b"eth0\0"
                );
                saw_eth0_v4 = true;
            }
            (ETH0_IFINDEX, AF_INET6) => {
                assert_eq!(addr_val, &ident.ipv6_addr.octets());
                saw_eth0_v6 = true;
            }
            other => panic!("unexpected address entry {other:?}"),
        }
    }
    assert!(saw_lo_v4 && saw_lo_v6 && saw_eth0_v4 && saw_eth0_v6);
    let r_addr_done = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let addr_done_msgs = parse_netlink_messages(&rx[..r_addr_done.bytes]).unwrap();
    assert_eq!(addr_done_msgs.len(), 1);
    assert_eq!(addr_done_msgs[0].header.nlmsg_type, NLMSG_DONE);

    // --- 4. RTM_GETROUTE dump (IPv4 + IPv6) ---
    let mut req_rt = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, 301, 0);
    req_rt.push_payload(&RtMsg::default().to_bytes());
    sock.send(&req_rt.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r_rt = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let rt_msgs = parse_netlink_messages(&rx[..r_rt.bytes]).unwrap();
    assert!(rt_msgs.len() >= 7);

    let mut saw_gateway_route = false;
    let mut saw_v6_default = false;
    for m in &rt_msgs {
        assert_eq!(m.header.nlmsg_type, RTM_NEWROUTE);
        assert_eq!(m.header.nlmsg_seq, 301);
        let rtm = RtMsg::from_bytes(m.payload).unwrap();
        let attrs = parse_rtattrs(&m.payload[RtMsg::LEN..]).unwrap();
        assert!(attrs.iter().any(|a| a.rta_type == RTA_TABLE));
        assert!(attrs.iter().any(|a| a.rta_type == RTA_OIF));

        if rtm.rtm_family == AF_INET as u8
            && rtm.rtm_dst_len == 8
            && rtm.rtm_table == RT_TABLE_MAIN as u8
        {
            let dst = attrs.iter().find(|a| a.rta_type == RTA_DST).unwrap().value;
            let gw = attrs
                .iter()
                .find(|a| a.rta_type == RTA_GATEWAY)
                .unwrap()
                .value;
            let src = attrs
                .iter()
                .find(|a| a.rta_type == RTA_PREFSRC)
                .unwrap()
                .value;
            assert_eq!(dst, &[10, 0, 0, 0]);
            assert_eq!(gw, &[100, 64, 0, 1]);
            assert_eq!(src, &DEFAULT_LOCAL_IPV4.octets());
            saw_gateway_route = true;
        }
        if rtm.rtm_family == AF_INET6 as u8 && rtm.rtm_dst_len == 0 {
            assert!(attrs.iter().all(|a| a.rta_type != RTA_DST));
            let prefsrc = attrs
                .iter()
                .find(|a| a.rta_type == RTA_PREFSRC)
                .unwrap()
                .value;
            assert_eq!(prefsrc, &ident.ipv6_addr.octets());
            saw_v6_default = true;
        }
    }
    assert!(saw_gateway_route && saw_v6_default);
    let r_rt_done = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let rt_done_msgs = parse_netlink_messages(&rx[..r_rt_done.bytes]).unwrap();
    assert_eq!(rt_done_msgs.len(), 1);
    assert_eq!(rt_done_msgs[0].header.nlmsg_type, NLMSG_DONE);

    // --- 5. Unknown request returns NLMSG_ERROR(-EOPNOTSUPP) echoing seq & header ---
    let unknown = NetlinkMsgBuilder::new(999, NLM_F_REQUEST, 404, 0).finish();
    sock.send(&unknown, &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r_unk = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let unk_msgs = parse_netlink_messages(&rx[..r_unk.bytes]).unwrap();
    assert_eq!(unk_msgs.len(), 1);
    assert_eq!(unk_msgs[0].header.nlmsg_type, NLMSG_ERROR);
    assert_eq!(unk_msgs[0].header.nlmsg_seq, 404);
    assert_eq!(unk_msgs[0].header.nlmsg_pid, bound.port_id);
    let nlerr = NlMsgErr::from_bytes(unk_msgs[0].payload).unwrap();
    assert_eq!(nlerr.error, -net_errno::EOPNOTSUPP.raw());
    assert_eq!(nlerr.msg.nlmsg_type, 999);
    assert_eq!(nlerr.msg.nlmsg_seq, 404);

    // --- 6. NLMSG_NOOP + NLM_F_ACK emits NLMSG_ERROR(0) ---
    let noop = NetlinkMsgBuilder::new(NLMSG_NOOP, NLM_F_REQUEST | NLM_F_ACK, 505, 0).finish();
    sock.send(&noop, &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r_noop = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let noop_msgs = parse_netlink_messages(&rx[..r_noop.bytes]).unwrap();
    assert_eq!(NlMsgErr::from_bytes(noop_msgs[0].payload).unwrap().error, 0);

    // Close releases port ID cleanly so sock2 can now bind it.
    sock.close(&mut ports);
    assert!(!ports.is_allocated(bound.port_id));
    sock2.bind(bound, &mut ports).unwrap();
    sock2.close(&mut ports);
}

// ===========================================================================
// 6. Repo Rule 6: Socket Options Dispatch + Build-Script Duplicate Rejection
// ===========================================================================

#[test]
fn sockopt_dispatch_covers_all_27_options_and_validation() {
    assert!(
        REGISTERED_SOCKOPTS.len() >= 29,
        "expected at least the 29 core socket options registered via build.rs (got {})",
        REGISTERED_SOCKOPTS.len()
    );

    let mut tcp = MockTcpSocket::new(AF_INET6 as i32);
    let mut out = [0u8; 128];

    // SOL_SOCKET boolean options: SO_REUSEADDR(2), SO_REUSEPORT(15), SO_KEEPALIVE(9),
    // SO_PASSCRED(16), SO_BROADCAST(6).
    for opt in [2, 15, 9, 16, 6] {
        sockopt::setsockopt(&mut tcp, SOL_SOCKET, opt, &1i32.to_ne_bytes()).unwrap();
        let n = sockopt::getsockopt(&mut tcp, SOL_SOCKET, opt, &mut out).unwrap();
        assert_eq!(n, 4);
        assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 1);
    }

    // SO_SNDBUF(7) & SO_RCVBUF(8) double & trigger hooks.
    sockopt::setsockopt(&mut tcp, SOL_SOCKET, 7, &8192i32.to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 7, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 16384);
    assert_eq!(tcp.sndbuf_callbacks, 1);

    sockopt::setsockopt(&mut tcp, SOL_SOCKET, 8, &4096i32.to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 8, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 8192);
    assert_eq!(tcp.rcvbuf_callbacks, 1);

    // SO_ERROR(4) clears on read and rejects set.
    tcp.options.last_error = net_errno::ECONNREFUSED.raw();
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 4, &mut out).unwrap();
    assert_eq!(
        i32::from_ne_bytes(out[..4].try_into().unwrap()),
        net_errno::ECONNREFUSED.raw()
    );
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 4, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 0);
    assert_eq!(
        sockopt::setsockopt(&mut tcp, SOL_SOCKET, 4, &0i32.to_ne_bytes()),
        Err(net_errno::ENOPROTOOPT)
    );

    // SO_TYPE(3), SO_ACCEPTCONN(30), SO_DOMAIN(39), SO_PROTOCOL(38), SO_PEERCRED(17).
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 3, &mut out).unwrap();
    assert_eq!(
        i32::from_ne_bytes(out[..4].try_into().unwrap()),
        SOCK_STREAM
    );
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 30, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 0);
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 39, &mut out).unwrap();
    assert_eq!(
        i32::from_ne_bytes(out[..4].try_into().unwrap()),
        AF_INET6 as i32
    );
    sockopt::getsockopt(&mut tcp, SOL_SOCKET, 38, &mut out).unwrap();
    assert_eq!(
        i32::from_ne_bytes(out[..4].try_into().unwrap()),
        IPPROTO_TCP
    );
    let n = sockopt::getsockopt(&mut tcp, SOL_SOCKET, 17, &mut out).unwrap();
    assert_eq!(n, 12);
    assert_eq!(
        PeerCredentials::from_le_bytes(&out).unwrap(),
        PeerCredentials::new(4242, 1000, 1000)
    );

    // SO_LINGER(13).
    let mut linger_bytes = [0u8; 8];
    linger_bytes[0..4].copy_from_slice(&1i32.to_ne_bytes());
    linger_bytes[4..8].copy_from_slice(&30i32.to_ne_bytes());
    sockopt::setsockopt(&mut tcp, SOL_SOCKET, 13, &linger_bytes).unwrap();
    let n = sockopt::getsockopt(&mut tcp, SOL_SOCKET, 13, &mut out).unwrap();
    assert_eq!(n, 8);
    assert_eq!(&out[..8], &linger_bytes);

    // SO_RCVTIMEO(20) & SO_SNDTIMEO(21) including EDOM check on invalid tv_usec.
    let mut tv = [0u8; 16];
    tv[0..8].copy_from_slice(&5i64.to_ne_bytes());
    tv[8..16].copy_from_slice(&250_000i64.to_ne_bytes());
    for opt in [20, 21] {
        sockopt::setsockopt(&mut tcp, SOL_SOCKET, opt, &tv).unwrap();
        let n = sockopt::getsockopt(&mut tcp, SOL_SOCKET, opt, &mut out).unwrap();
        assert_eq!(n, 16);
        assert_eq!(&out[..16], &tv);

        let mut bad_tv = [0u8; 16];
        bad_tv[8..16].copy_from_slice(&1_000_000i64.to_ne_bytes());
        assert_eq!(
            sockopt::setsockopt(&mut tcp, SOL_SOCKET, opt, &bad_tv),
            Err(EDOM)
        );
    }

    // IPPROTO_TCP options: TCP_NODELAY(1), TCP_MAXSEG(2), TCP_CORK(3),
    // TCP_KEEPIDLE(4), TCP_KEEPINTVL(5), TCP_KEEPCNT(6), TCP_INFO(11), TCP_USER_TIMEOUT(18).
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 1, &1i32.to_ne_bytes()).unwrap();
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 2, &1400i32.to_ne_bytes()).unwrap();
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 3, &1i32.to_ne_bytes()).unwrap();
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 4, &60i32.to_ne_bytes()).unwrap();
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 5, &10i32.to_ne_bytes()).unwrap();
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 6, &5i32.to_ne_bytes()).unwrap();
    sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 18, &15_000i32.to_ne_bytes()).unwrap();
    assert_eq!(
        sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 6, &0i32.to_ne_bytes()),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        sockopt::setsockopt(&mut tcp, IPPROTO_TCP, 18, &(-1i32).to_ne_bytes()),
        Err(Errno::EINVAL)
    );
    let n = sockopt::getsockopt(&mut tcp, IPPROTO_TCP, 11, &mut out).unwrap();
    assert_eq!(n, TcpInfo::WIRE_LEN);
    assert_eq!(out[0], 1); // TCP_ESTABLISHED
    // Truncated TCP_INFO buffer copies caller length cleanly.
    let mut short = [0u8; 16];
    assert_eq!(
        sockopt::getsockopt(&mut tcp, IPPROTO_TCP, 11, &mut short).unwrap(),
        16
    );

    // IPPROTO_IP: IP_TTL(2) & IP_RECVERR(11)
    sockopt::setsockopt(&mut tcp, IPPROTO_IP, 2, &128i32.to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, IPPROTO_IP, 2, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 128);
    sockopt::setsockopt(&mut tcp, IPPROTO_IP, 2, &(-1i32).to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, IPPROTO_IP, 2, &mut out).unwrap();
    assert_eq!(
        i32::from_ne_bytes(out[..4].try_into().unwrap()),
        DEFAULT_IP_TTL
    );
    assert_eq!(
        sockopt::setsockopt(&mut tcp, IPPROTO_IP, 2, &256i32.to_ne_bytes()),
        Err(Errno::EINVAL)
    );
    sockopt::setsockopt(&mut tcp, IPPROTO_IP, 11, &1i32.to_ne_bytes()).unwrap();
    let n = sockopt::getsockopt(&mut tcp, IPPROTO_IP, 11, &mut out).unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 1);

    // IPPROTO_IPV6: IPV6_V6ONLY(26), IPV6_UNICAST_HOPS(16), & IPV6_RECVERR(25)
    sockopt::setsockopt(&mut tcp, IPPROTO_IPV6, 26, &1i32.to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, IPPROTO_IPV6, 26, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 1);
    sockopt::setsockopt(&mut tcp, IPPROTO_IPV6, 25, &1i32.to_ne_bytes()).unwrap();
    let n = sockopt::getsockopt(&mut tcp, IPPROTO_IPV6, 25, &mut out).unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 1);

    sockopt::setsockopt(&mut tcp, IPPROTO_IPV6, 16, &42i32.to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, IPPROTO_IPV6, 16, &mut out).unwrap();
    assert_eq!(i32::from_ne_bytes(out[..4].try_into().unwrap()), 42);
    sockopt::setsockopt(&mut tcp, IPPROTO_IPV6, 16, &(-1i32).to_ne_bytes()).unwrap();
    sockopt::getsockopt(&mut tcp, IPPROTO_IPV6, 16, &mut out).unwrap();
    assert_eq!(
        i32::from_ne_bytes(out[..4].try_into().unwrap()),
        DEFAULT_IPV6_UNICAST_HOPS
    );

    // Unknown option returns ENOPROTOOPT.
    assert_eq!(
        sockopt::getsockopt(&mut tcp, SOL_SOCKET, 9999, &mut out),
        Err(net_errno::ENOPROTOOPT)
    );
    assert_eq!(
        sockopt::setsockopt(&mut tcp, SOL_SOCKET, 9999, &0i32.to_ne_bytes()),
        Err(net_errno::ENOPROTOOPT)
    );

    // Non-TCP socket (NetlinkSocket) rejects IPPROTO_TCP / IP_RECVERR / IPV6_RECVERR options with EOPNOTSUPP.
    let mut nl = NetlinkSocket::new(SOCK_DGRAM, NETLINK_ROUTE, WaitToken(9)).unwrap();
    assert_eq!(
        sockopt::setsockopt(&mut nl, IPPROTO_TCP, 1, &1i32.to_ne_bytes()),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sockopt::setsockopt(&mut nl, IPPROTO_IP, 11, &1i32.to_ne_bytes()),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sockopt::getsockopt(&mut nl, IPPROTO_IP, 11, &mut out),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sockopt::setsockopt(&mut nl, IPPROTO_IPV6, 25, &1i32.to_ne_bytes()),
        Err(net_errno::EOPNOTSUPP)
    );
    assert_eq!(
        sockopt::getsockopt(&mut nl, IPPROTO_IPV6, 25, &mut out),
        Err(net_errno::EOPNOTSUPP)
    );
}

#[test]
fn build_script_rejects_duplicate_sockopt_level_optname_at_compile_time() {
    let tmp = TempDir::new("rvisor-dup-sockopt");
    let manifest_dir = tmp.0.join("fake_crate");
    let sockopt_dir = manifest_dir.join("src").join("sockopt");
    let out_dir = tmp.0.join("out");
    fs::create_dir_all(&sockopt_dir).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    // Two distinct files claiming the exact same `(SOL_SOCKET = 1, SO_REUSEADDR = 2)`.
    let opt_src = r#"
pub const LEVEL: i32 = 1;
pub const OPTNAME: i32 = 2;
pub const NAME: &str = "DUP";
pub fn get(_t: &mut dyn crate::sockopt::SockoptTarget, _out: &mut [u8]) -> Result<usize, crate::rvisor_kernel_abi::errno::Errno> { Ok(0) }
pub fn set(_t: &mut dyn crate::sockopt::SockoptTarget, _val: &[u8]) -> Result<(), crate::rvisor_kernel_abi::errno::Errno> { Ok(()) }
"#;
    fs::write(sockopt_dir.join("dup_a.rs"), opt_src).unwrap();
    fs::write(sockopt_dir.join("dup_b.rs"), opt_src).unwrap();

    // Compile the REAL `crates/rvisor-kernel-net/build.rs` and run it on our temp crate.
    let real_build_rs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("build.rs");
    let build_bin = tmp.0.join("build_script_bin");
    let compile_build = Command::new("rustc")
        .arg("--edition=2024")
        .arg(&real_build_rs)
        .arg("-o")
        .arg(&build_bin)
        .output()
        .expect("compile real build.rs");
    assert!(
        compile_build.status.success(),
        "failed to compile real build.rs:\n{}",
        String::from_utf8_lossy(&compile_build.stderr)
    );

    let run_build = Command::new(&build_bin)
        .env("CARGO_MANIFEST_DIR", &manifest_dir)
        .env("OUT_DIR", &out_dir)
        .output()
        .expect("run compiled build.rs");
    assert!(
        run_build.status.success(),
        "build.rs execution failed:\n{}",
        String::from_utf8_lossy(&run_build.stderr)
    );

    let generated_file = out_dir.join("sockopt_generated.rs");
    assert!(generated_file.is_file());

    // Compile a minimal harness crate that `include!`s the generated dispatch file.
    let harness_rs = tmp.0.join("harness.rs");
    fs::write(
        &harness_rs,
        format!(
            r#"
#![forbid(unsafe_code)]
pub mod rvisor_kernel_abi {{
    pub mod errno {{
        #[derive(Copy, Clone, Debug, Eq, PartialEq)]
        pub struct Errno(pub i32);
    }}
}}
pub mod abi {{
    pub mod net_errno {{
        pub const ENOPROTOOPT: crate::rvisor_kernel_abi::errno::Errno = crate::rvisor_kernel_abi::errno::Errno(92);
    }}
}}
pub mod sockopt {{
    pub trait SockoptTarget {{}}
    pub type SockoptGetFn = fn(&mut dyn SockoptTarget, &mut [u8]) -> Result<usize, crate::rvisor_kernel_abi::errno::Errno>;
    pub type SockoptSetFn = fn(&mut dyn SockoptTarget, &[u8]) -> Result<(), crate::rvisor_kernel_abi::errno::Errno>;
    #[derive(Copy, Clone)]
    pub struct SockoptEntry {{
        pub level: i32,
        pub optname: i32,
        pub name: &'static str,
        pub get: SockoptGetFn,
        pub set: SockoptSetFn,
    }}
    pub mod generated {{
        use crate::rvisor_kernel_abi;
        include!({generated:?});
    }}
}}
"#,
            generated = generated_file.to_str().unwrap()
        ),
    )
    .unwrap();

    let harness_out = tmp.0.join("libharness.rlib");
    let rustc_out = Command::new("rustc")
        .arg("--crate-type=lib")
        .arg("--edition=2024")
        .arg(&harness_rs)
        .arg("-o")
        .arg(&harness_out)
        .output()
        .expect("invoke rustc on generated duplicate sockopt code");

    assert!(
        !rustc_out.status.success(),
        "expected duplicate (level, optname) to fail compilation!"
    );
    let stderr = String::from_utf8_lossy(&rustc_out.stderr);
    assert!(
        stderr.contains("duplicate (level, optname) socket option registered in src/sockopt/"),
        "expected duplicate sockopt compile error, got:\n{stderr}"
    );
}

// ===========================================================================
// 7. Built-in Performance Benchmarks (run with `--nocapture` for measured output)
// ===========================================================================

#[test]
fn bench_t3_t4_throughput_gc_pause_and_netlink_dump_latency() {
    let creds = PeerCredentials::new(1, 0, 0);
    let mut deferred = DeferredActions::new();

    // 1) Unix SOCK_STREAM throughput (32 MiB in 64 KiB chunks).
    let table = UnixTable::new();
    let (a, b) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    let chunk = vec![0x5Au8; 64 * 1024];
    let mut recv_buf = vec![0u8; 64 * 1024];
    let iterations = 512usize; // 32 MiB total
    let total_bytes = iterations * chunk.len();

    let t0 = Instant::now();
    for _ in 0..iterations {
        let s = table
            .send(a, &chunk, MsgFlags::EMPTY, creds, &mut deferred)
            .unwrap();
        assert_eq!(s, chunk.len());
        let r = table
            .recv(b, &mut recv_buf, MsgFlags::EMPTY, &mut deferred)
            .unwrap();
        assert_eq!(r.bytes, chunk.len());
        deferred.clear();
    }
    let stream_elapsed = t0.elapsed();
    let mib_per_sec =
        (total_bytes as f64 / (1024.0 * 1024.0)) / stream_elapsed.as_secs_f64().max(1e-9);
    table.close(a, &mut deferred).unwrap();
    table.close(b, &mut deferred).unwrap();

    // 2) 10,000-socket cycle collection pause (8,000 live + 2,000 sockets in 1,000 2-node cycles).
    let gc_table = UnixTable::new();
    let mut live_socks = Vec::with_capacity(8_000);
    for _ in 0..8_000 {
        live_socks.push(gc_table.socket(UnixSockType::Dgram, creds).unwrap());
    }
    for _ in 0..1_000 {
        let (x, y) = gc_table.socketpair(UnixSockType::Stream, creds).unwrap();
        gc_table
            .sendmsg(
                x,
                b"x",
                None,
                SendControl {
                    rights: vec![FdHandle::unix(x)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();
        gc_table
            .sendmsg(
                y,
                b"y",
                None,
                SendControl {
                    rights: vec![FdHandle::unix(y)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();
        gc_table.close(x, &mut deferred).unwrap();
        gc_table.close(y, &mut deferred).unwrap();
        deferred.clear();
    }
    assert_eq!(gc_table.live_count(), 10_000);

    let t_gc = Instant::now();
    let gc_stats = gc_table.collect_garbage(&mut deferred);
    let gc_elapsed = t_gc.elapsed();
    assert_eq!(gc_stats.scanned, 10_000);
    assert_eq!(gc_stats.candidates, 2_000);
    assert_eq!(gc_stats.collected, 2_000);
    assert_eq!(gc_table.live_count(), 8_000);
    for s in live_socks {
        gc_table.close(s, &mut deferred).unwrap();
    }

    // 3) Netlink dump latency (RTM_GETLINK + RTM_GETADDR + RTM_GETROUTE).
    let ident = SandboxNetworkIdentity::new_default(JobId::new(1, 100));
    let ifaces = InterfaceTable::new_sandbox_default(ident, DEFAULT_ETH0_MTU);
    let mut ports = NetlinkPortTable::new();
    let mut nl = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(1)).unwrap();
    nl.bind(NetlinkAddr::default(), &mut ports).unwrap();

    let mut req_link = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 1, 0);
    req_link.push_payload(&[AF_UNSPEC as u8]);
    let req_link = req_link.finish();

    let mut req_addr = NetlinkMsgBuilder::new(RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, 2, 0);
    req_addr.push_payload(&[AF_UNSPEC as u8]);
    let req_addr = req_addr.finish();

    let mut req_route = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, 3, 0);
    req_route.push_payload(&[AF_UNSPEC as u8]);
    let req_route = req_route.finish();

    let nl_iters = 2_000usize;
    let mut nl_rx = vec![0u8; 16 * 1024];
    let t_nl = Instant::now();
    for _ in 0..nl_iters {
        nl.send(&req_link, &mut ports, &ifaces, &mut deferred)
            .unwrap();
        let _ = nl.recv(&mut nl_rx, MsgFlags::EMPTY).unwrap();
        while nl.recv(&mut nl_rx, MsgFlags::EMPTY).is_ok() {}
        nl.send(&req_addr, &mut ports, &ifaces, &mut deferred)
            .unwrap();
        let _ = nl.recv(&mut nl_rx, MsgFlags::EMPTY).unwrap();
        while nl.recv(&mut nl_rx, MsgFlags::EMPTY).is_ok() {}
        nl.send(&req_route, &mut ports, &ifaces, &mut deferred)
            .unwrap();
        let _ = nl.recv(&mut nl_rx, MsgFlags::EMPTY).unwrap();
        while nl.recv(&mut nl_rx, MsgFlags::EMPTY).is_ok() {}
        deferred.clear();
    }
    let nl_elapsed = t_nl.elapsed();
    let nl_us_per_triple_dump = (nl_elapsed.as_secs_f64() * 1e6) / nl_iters as f64;
    let nl_us_per_dump = nl_us_per_triple_dump / 3.0;

    println!(
        "\n=== T3/T4 Measured Benchmarks ===\n\
         Unix SOCK_STREAM throughput (32 MiB, 64 KiB chunks): {:.1} MiB/s ({:.2} ms)\n\
         10,000-socket GC pause (8k live + 2k cycles):        {:.3} ms ({} us)\n\
         Netlink dump latency (avg per GETLINK/ADDR/ROUTE):   {:.2} us/dump ({:.2} us per 3-dump set)\n",
        mib_per_sec,
        stream_elapsed.as_secs_f64() * 1e3,
        gc_elapsed.as_secs_f64() * 1e3,
        gc_elapsed.as_micros(),
        nl_us_per_dump,
        nl_us_per_triple_dump,
    );
}
