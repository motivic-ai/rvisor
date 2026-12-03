#![forbid(unsafe_code)]

//! Internet egress through the host-socket uplink, end to end on loopback: a sandbox-side
//! `NetStack` with an egress port block, its shared-memory NIC and pump, the `Switch` with its
//! policy and DNS proxy, the uplink, and real host-kernel sockets on the far side.
//!
//! The sandbox dials `198.51.100.10`; an uplink redirect sends that to `127.0.0.1`, which the
//! uplink refuses otherwise.

mod support;

use std::io::{self, ErrorKind, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Shutdown, SocketAddr as StdSocketAddr, TcpListener, TcpStream, UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET, SOL_SOCKET};
use rvisor_kernel_net::tcp::SocketAddr;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_protocol::JobId;
use rvisor_worker_switch::{
    DNS_CLASS_IN, DNS_TYPE_A, DnsMessage, DnsRecord, EgressPolicy, EgressReturn, EgressUplink,
    HostSocketUplink, HostUplinkConfig, IpCidr, MockUpstreamResolver, NicFrame, ReturnError,
    TransportMeta, UdpUpstreamResolver, build_ipv4_tcp_packet, build_tls_client_hello,
    parse_ip_packet, tcp_flags,
};
use support::{EAGAIN, REGION, WAIT, World, wait_until, wait_until_for};

/// What the sandbox dials to reach this host's loopback.
const DIALLED: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
const ECONNREFUSED: i32 = 111;

fn dialled(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddrBytes::from_v4(DIALLED), port)
}

fn pattern(i: usize) -> u8 {
    (i.wrapping_mul(131).wrapping_add(i >> 13) & 0xff) as u8
}

fn loopback_world() -> World {
    World::new(
        redirect_to_loopback(),
        Arc::new(MockUpstreamResolver::new()),
    )
}

fn redirect_to_loopback() -> HostUplinkConfig {
    HostUplinkConfig {
        redirects: vec![(IpAddr::V4(DIALLED), IpAddr::V4(Ipv4Addr::LOCALHOST))],
        ..HostUplinkConfig::default()
    }
}

fn allow_dialled() -> EgressPolicy {
    EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(198, 51, 100, 0), 24)])
}

fn host_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let mut conn = None;
    wait_until("the host listener's accept", || {
        conn = listener.accept().ok();
        conn.is_some()
    });
    let (conn, peer) = conn.unwrap();
    assert!(peer.ip().is_loopback(), "host sees a host-originated flow");
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    conn.set_write_timeout(Some(WAIT)).unwrap();
    conn
}

// ============================================================================
// TCP
// ============================================================================

#[test]
fn tcp_exchange_half_close_and_clean_close_with_a_host_listener() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let drops_before = world.switch.stats().egress_no_route_drops;
    let server = thread::spawn(move || {
        let mut conn = accept(&listener);
        let mut hello = [0u8; 5];
        conn.read_exact(&mut hello).unwrap();
        conn.write_all(b"welcome").unwrap();
        // The sandbox half-closes; everything it sent before must still arrive, then EOF.
        let mut rest = Vec::new();
        conn.read_to_end(&mut rest).unwrap();
        // The host's direction is still open after the sandbox's FIN.
        conn.write_all(b"after your fin").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        (hello, rest)
    });

    let sock = sandbox.connect(dialled(port));
    assert_eq!(sandbox.stack.tcp_getpeername(sock).unwrap(), dialled(port));
    sandbox.send_all(sock, b"hello");
    assert_eq!(sandbox.recv_exact(sock, 7), b"welcome");
    sandbox.send_all(sock, b"last words");
    sandbox.shutdown_write(sock);
    assert_eq!(sandbox.recv_to_end(sock), b"after your fin");
    sandbox.close(sock);

    let (hello, rest) = server.join().unwrap();
    assert_eq!(&hello, b"hello");
    assert_eq!(rest, b"last words");
    wait_until("the uplink to release the flow", || {
        world.stats().tcp_open == 0
    });
    let stats = world.stats();
    assert_eq!(stats.tcp_opened, 1);
    assert_eq!(stats.connect_failed, 0);
    assert!(world.switch.stats().egress_uplink_frames > 0);
    assert!(world.switch.stats().egress_return_frames > 0);
    assert_eq!(world.switch.stats().egress_no_route_drops, drops_before);
}

#[test]
fn a_host_close_reaches_the_sandbox_as_end_of_stream_and_a_reset_as_an_error() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    conn.write_all(b"bye").unwrap();
    drop(conn);
    assert_eq!(sandbox.recv_to_end(sock), b"bye");
    sandbox.close(sock);

    let sock = sandbox.connect(dialled(port));
    let conn = accept(&listener);
    socket2::SockRef::from(&conn)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(conn);
    let mut buf = [0u8; 16];
    let mut errno = 0;
    wait_until("the host's reset to reach the sandbox", || {
        match sandbox
            .stack
            .tcp_recv(sock, &mut buf, false, sandbox.now_us())
        {
            Err(e) if e.0 != EAGAIN => errno = e.0,
            _ => {}
        }
        errno != 0
    });
    assert_eq!(errno, 104, "ECONNRESET");
    wait_until("the uplink to release both flows", || {
        world.stats().tcp_open == 0
    });
}

#[test]
fn a_sandbox_reset_resets_the_host_connection() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    let mut linger = [0u8; 8];
    linger[..4].copy_from_slice(&1i32.to_ne_bytes());
    sandbox
        .stack
        .tcp_setsockopt(sock, SOL_SOCKET, 13, &linger, sandbox.now_us())
        .unwrap();
    sandbox.close(sock);

    let mut buf = [0u8; 16];
    let err = conn.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    wait_until("the uplink to release the flow", || {
        world.stats().tcp_open == 0
    });
}

#[test]
fn a_refused_port_is_a_reset_to_the_sandbox_not_an_accepted_connection() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();
    drop(listener);

    assert_eq!(sandbox.try_connect(dialled(port)), Err(ECONNREFUSED));
    let stats = world.stats();
    assert_eq!(stats.connect_failed, 1);
    assert_eq!(stats.tcp_open, 0);
}

#[test]
fn bulk_both_ways_holds_backpressure_against_a_slow_reader() {
    const TOTAL: usize = 32 << 20;
    // What may sit between a stalled reader and the writer: both stacks' windows, one chunk in
    // the gateway, and the host kernel's two socket buffers. Far below TOTAL, but the server's
    // autotuned buffers count too, so a host with raised `tcp_rmem`/`tcp_wmem` maxima can exceed it.
    const HELD_BOUND: usize = 24 << 20;
    // Of that, what the gateway itself may hold: its stack's 1 MiB window plus what the
    // sandbox's stack has queued but not yet had acknowledged.
    const GATEWAY_BOUND: u64 = 8 << 20;
    const STALL: Duration = Duration::from_millis(400);

    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    // Upload: the host does not read during the stall.
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let written = Arc::new(AtomicU64::new(0));
    let server_written = Arc::clone(&written);
    let server = thread::spawn(move || {
        let mut conn = accept(&listener);
        // A fixed send buffer, so what the server holds is known.
        socket2::SockRef::from(&conn)
            .set_send_buffer_size(64 << 10)
            .unwrap();
        let written = server_written;
        go_rx.recv().unwrap();
        let mut buf = vec![0u8; 256 << 10];
        let mut got = 0usize;
        while got < TOTAL {
            let n = conn.read(&mut buf).unwrap();
            assert!(n > 0, "end of stream after {got} bytes");
            for (i, &b) in buf[..n].iter().enumerate() {
                assert_eq!(b, pattern((got + i) % (1 << 20)), "upload byte {}", got + i);
            }
            got += n;
        }
        // Download: write everything; the sandbox stalls its reads.
        let chunk: Vec<u8> = (0..1 << 20).map(pattern).collect();
        let mut sent = 0usize;
        while sent < TOTAL {
            let off = sent % chunk.len();
            let n = conn.write(&chunk[off..]).unwrap();
            sent += n;
            written.store(sent as u64, Ordering::Relaxed);
        }
        conn.shutdown(Shutdown::Write).unwrap();
        let mut end = [0u8; 1];
        assert_eq!(conn.read(&mut end).unwrap(), 0);
    });

    let sock = sandbox.connect(dialled(port));
    let data: Vec<u8> = (0..1 << 20).map(pattern).collect();
    let mut sent = 0usize;
    let stall_end = Instant::now() + STALL;
    while Instant::now() < stall_end {
        let off = sent % data.len();
        let n = sandbox.send_some(sock, &data[off..]);
        sent += n;
        if n == 0 {
            thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(
        sent < HELD_BOUND,
        "accepted {sent} bytes from a writer whose reader is stalled"
    );
    let to_host = world.stats().bytes_to_host;
    assert!(
        sent as u64 - to_host < GATEWAY_BOUND,
        "the uplink holds {} bytes it could not write",
        sent as u64 - to_host
    );
    go_tx.send(()).unwrap();
    while sent < TOTAL {
        let off = sent % data.len();
        let end = data.len().min(off + TOTAL - sent);
        let n = sandbox.send_some(sock, &data[off..end]);
        sent += n;
        if n == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }

    // Download with the sandbox not reading: the uplink must stop reading the host socket.
    thread::sleep(STALL);
    let before = world.stats().bytes_to_sandbox;
    assert!(
        before < GATEWAY_BOUND,
        "the uplink pushed {before} bytes at a sandbox that reads nothing"
    );
    // What the server wrote and the gateway stack has not taken sits in the server's send
    // buffer, the uplink's host socket and at most one chunk in the uplink.
    // `bytes_to_sandbox` also counts the upload's one-byte answer.
    let held = (written.load(Ordering::Relaxed) + 1).saturating_sub(before);
    assert!(
        held < 1 << 20,
        "{held} bytes between the server and the gateway stack"
    );
    let mut buf = vec![0u8; 256 << 10];
    let mut got = 0usize;
    let mut eof = false;
    wait_until("the download", || {
        match sandbox.recv_some(sock, &mut buf) {
            Some(0) => eof = true,
            Some(n) => {
                for (i, &b) in buf[..n].iter().enumerate() {
                    assert_eq!(
                        b,
                        pattern((got + i) % (1 << 20)),
                        "download byte {}",
                        got + i
                    );
                }
                got += n;
            }
            None => {}
        }
        eof
    });
    assert_eq!(got, TOTAL);
    sandbox.close(sock);
    server.join().unwrap();

    let stats = world.stats();
    assert_eq!(stats.bytes_to_host, TOTAL as u64);
    assert_eq!(stats.bytes_to_sandbox, TOTAL as u64);
    assert_eq!(stats.inbox_drops, 0);
}

// ============================================================================
// The confused deputy
// ============================================================================

#[test]
fn destinations_the_switch_policy_allows_are_still_refused_by_the_uplink() {
    // No redirect and no allow list: only public unicast addresses are reachable.
    // After #535, no tenant policy can open metadata/link-local (169.254.169.254) without an
    // operator `SwitchConfig::special_egress_allow`; opening it at the switch here exercises
    // the uplink's own defense-in-depth refusal.
    let mut switch_cfg = rvisor_worker_switch::SwitchConfig::new(1, 1, [0x5a; 32], [0xc3; 32]);
    switch_cfg
        .special_egress_allow
        .push(IpCidr::v4(Ipv4Addr::new(169, 254, 169, 254), 32));
    let world = World::with_switch_config(
        switch_cfg,
        HostUplinkConfig::default(),
        Arc::new(MockUpstreamResolver::new()),
    );
    // A policy as wide as a tenant can write, with explicit overrides of the switch's own
    // metadata and link-local guard.
    let sandbox = world.sandbox(EgressPolicy::allow_cidrs([
        IpCidr::v4(Ipv4Addr::new(169, 254, 169, 254), 32),
        IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8),
        IpCidr::v4(Ipv4Addr::new(100, 64, 0, 0), 10),
        IpCidr::v4(Ipv4Addr::new(172, 16, 0, 0), 12),
        IpCidr::v4(Ipv4Addr::new(192, 168, 0, 0), 16),
        IpCidr::v4(Ipv4Addr::new(240, 0, 0, 0), 4),
    ]));
    let (_listener, port) = host_listener();

    let refused = [
        [169, 254, 169, 254],
        [10, 1, 2, 3],
        [100, 64, 9, 9],
        [172, 16, 0, 1],
        [192, 168, 1, 1],
        [240, 0, 0, 1],
    ];
    for (i, [a, b, c, d]) in refused.into_iter().enumerate() {
        let dst = SocketAddr::v4(a, b, c, d, port);
        assert_eq!(sandbox.try_connect(dst), Err(ECONNREFUSED), "{dst:?}");
        assert_eq!(world.stats().refused_destination, i as u64 + 1, "{dst:?}");
    }

    let udp = sandbox.udp_socket();
    sandbox.udp_send(udp, b"metadata?", SocketAddr::v4(169, 254, 169, 254, 80));
    wait_until("the uplink to refuse the datagram", || {
        world.stats().refused_destination == refused.len() as u64 + 1
    });
    let stats = world.stats();
    assert_eq!(stats.tcp_opened, 0);
    assert_eq!(stats.bytes_to_host, 0);
}

#[test]
fn an_allow_entry_admits_exactly_its_range() {
    let world = World::new(
        HostUplinkConfig {
            allow: vec![IpCidr::v4(Ipv4Addr::new(10, 77, 0, 0), 16)],
            ..HostUplinkConfig::default()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(EgressPolicy::allow_cidrs([IpCidr::v4(
        Ipv4Addr::new(10, 0, 0, 0),
        8,
    )]));

    // Admitted, so the uplink tries a host connect (which goes nowhere on this host).
    let udp = sandbox.udp_socket();
    sandbox.udp_send(udp, b"x", SocketAddr::v4(10, 77, 1, 1, 9));
    wait_until("the admitted datagram", || world.stats().udp_opened == 1);
    assert_eq!(world.stats().refused_destination, 0);

    assert_eq!(
        sandbox.try_connect(SocketAddr::v4(10, 78, 1, 1, 9)),
        Err(ECONNREFUSED)
    );
    assert_eq!(world.stats().refused_destination, 1);
}

#[test]
fn the_switch_policy_still_runs_first() {
    let world = loopback_world();
    let sandbox = world.sandbox(EgressPolicy::deny_all());
    let (_listener, port) = host_listener();

    let sock = sandbox.stack.tcp_socket(AF_INET).unwrap();
    let _ = sandbox
        .stack
        .tcp_connect(sock, dialled(port), sandbox.now_us());
    sandbox.pump.wake_tx();
    wait_until("the switch to drop the SYN", || {
        world.switch.stats().egress_policy_drops > 0
    });
    assert_eq!(world.switch.stats().egress_uplink_frames, 0);
    assert_eq!(world.stats().tcp_opened, 0);
}

// ============================================================================
// UDP
// ============================================================================

#[test]
fn udp_datagrams_both_ways_with_a_host_socket() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_read_timeout(Some(WAIT)).unwrap();
    let port = host.local_addr().unwrap().port();

    let sock = sandbox.udp_socket();
    let mut uplink_addr: Option<StdSocketAddr> = None;
    for round in 0..8u8 {
        let payload = vec![round; 100 + 150 * round as usize];
        sandbox.udp_send(sock, &payload, dialled(port));
        let mut buf = [0u8; 2048];
        let (n, from) = host.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &payload[..]);
        assert!(from.ip().is_loopback());
        assert_eq!(
            *uplink_addr.get_or_insert(from),
            from,
            "one host socket per source port"
        );

        let mut reply = payload.clone();
        reply.reverse();
        reply.push(0xee);
        host.send_to(&reply, from).unwrap();
        let (got, got_from) = sandbox.udp_recv(sock);
        assert_eq!(got, reply);
        assert_eq!(
            got_from,
            dialled(port),
            "the reply comes from the address dialled"
        );
    }

    // A datagram from an address the sandbox never sent to is not forwarded.
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger
        .send_to(b"unsolicited", uplink_addr.unwrap())
        .unwrap();
    host.send_to(b"marker", uplink_addr.unwrap()).unwrap();
    assert_eq!(sandbox.udp_recv(sock).0, b"marker");

    let stats = world.stats();
    assert_eq!(stats.udp_opened, 1);
    assert_eq!(stats.udp_open, 1);
}

#[test]
fn an_idle_udp_socket_is_closed() {
    let world = World::new(
        HostUplinkConfig {
            udp_idle_timeout: Duration::from_millis(50),
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(allow_dialled());
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = host.local_addr().unwrap().port();

    let sock = sandbox.udp_socket();
    sandbox.udp_send(sock, b"once", dialled(port));
    wait_until("the uplink's UDP socket", || world.stats().udp_open == 1);
    wait_until("the idle sweep", || world.stats().udp_open == 0);
    wait_until("the sandbox's stack to be dropped", || {
        world.stats().sandboxes == 0
    });
}

// ============================================================================
// Names
// ============================================================================

/// A resolver on loopback that answers A queries from a fixed table.
fn stub_resolver(records: &[(&str, Ipv4Addr)]) -> (StdSocketAddr, Arc<AtomicBool>) {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let addr = sock.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let records: Vec<(String, Ipv4Addr)> =
        records.iter().map(|&(n, ip)| (n.to_owned(), ip)).collect();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !stop_bg.load(Ordering::Acquire) {
            let Ok((n, from)) = sock.recv_from(&mut buf) else {
                continue;
            };
            let Ok(mut msg) = DnsMessage::parse(&buf[..n]) else {
                continue;
            };
            msg.flags = 0x8180;
            msg.additional.clear();
            let question = msg.questions[0].clone();
            msg.answers = records
                .iter()
                .filter(|(name, _)| *name == question.name && question.qtype == DNS_TYPE_A)
                .map(|(name, ip)| DnsRecord {
                    name: name.clone(),
                    rtype: DNS_TYPE_A,
                    rclass: DNS_CLASS_IN,
                    ttl: 60,
                    rdata: ip.octets().to_vec(),
                })
                .collect();
            let _ = sock.send_to(&msg.encode(), from);
        }
    });
    (addr, stop)
}

#[test]
fn a_name_resolved_through_the_dns_proxy_is_reachable_under_a_domain_only_policy() {
    const NAME: &str = "files.example.test";
    const PRIVATE_NAME: &str = "rebound.example.test";
    let (resolver, stop_resolver) = stub_resolver(&[
        (NAME, DIALLED),
        // A name the tenant may reach whose answer points into a private range.
        (PRIVATE_NAME, Ipv4Addr::new(10, 9, 9, 9)),
    ]);
    let world = World::new(
        redirect_to_loopback(),
        Arc::new(UdpUpstreamResolver::new(resolver, Duration::from_secs(5))),
    );
    let sandbox = world.sandbox(EgressPolicy::allow_domains([NAME, PRIVATE_NAME]));
    let (listener, port) = host_listener();

    // Before the name is resolved its address is not reachable.
    let sock = sandbox.stack.tcp_socket(AF_INET).unwrap();
    let _ = sandbox
        .stack
        .tcp_connect(sock, dialled(port), sandbox.now_us());
    sandbox.pump.wake_tx();
    wait_until("the switch to drop the unlearned destination", || {
        world.switch.stats().egress_policy_drops > 0
    });
    sandbox.close(sock);
    assert_eq!(world.stats().tcp_opened, 0);

    let addrs = sandbox.resolve(NAME);
    assert_eq!(addrs, [DIALLED]);
    let learned = SocketAddr::new(IpAddrBytes::from_v4(addrs[0]), port);

    let server = thread::spawn(move || {
        let mut conn = accept(&listener);
        let mut first = [0u8; 5];
        conn.read_exact(&mut first).unwrap();
        conn.write_all(b"server hello").unwrap();
        first
    });
    let hello = build_tls_client_hello(NAME, 0);
    let sock = sandbox.connect(learned);
    sandbox.send_all(sock, &hello);
    assert_eq!(sandbox.recv_exact(sock, 12), b"server hello");
    assert_eq!(server.join().unwrap(), hello[..5]);
    sandbox.close(sock);

    // The proxy hands the private answer to the sandbox and the policy learns it, but the
    // uplink judges the address it is asked to connect to.
    let addrs = sandbox.resolve(PRIVATE_NAME);
    assert_eq!(addrs, [Ipv4Addr::new(10, 9, 9, 9)]);
    let private = SocketAddr::new(IpAddrBytes::from_v4(addrs[0]), port);
    assert_eq!(sandbox.try_connect(private), Err(ECONNREFUSED));
    assert_eq!(world.stats().refused_destination, 1);
    assert_eq!(world.stats().tcp_opened, 1);
    stop_resolver.store(true, Ordering::Release);
}

// ============================================================================
// Bounds
// ============================================================================

#[test]
fn flows_are_capped_per_sandbox_and_released_when_the_sandbox_goes() {
    let world = World::new(
        HostUplinkConfig {
            max_flows_per_sandbox: 2,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(allow_dialled());
    let other = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let first = sandbox.connect(dialled(port));
    let _second = sandbox.connect(dialled(port));
    assert_eq!(sandbox.try_connect(dialled(port)), Err(ECONNREFUSED));
    assert_eq!(world.stats().refused_capacity, 1);

    // Another sandbox is not affected by this one's cap.
    let theirs = other.connect(dialled(port));
    assert_eq!(world.stats().tcp_open, 3);

    // Closing one makes room.
    sandbox.close(first);
    drop(accept(&listener));
    wait_until("the closed flow to be released", || {
        world.stats().tcp_open == 2
    });
    let _third = sandbox.connect(dialled(port));

    // Unregistering a sandbox resets what it still held on the host.
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(accept(&listener));
    }
    world.switch.unregister_sandbox(sandbox.job_id).unwrap();
    wait_until("the removed sandbox's flows to be released", || {
        world.stats().tcp_open == 1
    });
    let mut closed = 0;
    for conn in &mut held {
        conn.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut buf = [0u8; 1];
        match conn.read(&mut buf) {
            Ok(0) => closed += 1,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => closed += 1,
            _ => {}
        }
    }
    assert_eq!(
        closed, 2,
        "the removed sandbox's two host connections ended"
    );
    other.send_all(theirs, b"still here");
}

#[test]
fn sandboxes_with_the_same_port_block_keep_their_own_flows() {
    let world = loopback_world();
    // Both own PUBLIC_IP:1024..1088 and both stacks pick the same first port, so the two flows
    // have the same addresses and ports on the wire.
    let a = world.sandbox(allow_dialled());
    let b = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock_a = a.connect(dialled(port));
    let mut host_a = accept(&listener);
    let sock_b = b.connect(dialled(port));
    let mut host_b = accept(&listener);

    a.send_all(sock_a, b"from a");
    b.send_all(sock_b, b"from b");
    let mut buf = [0u8; 6];
    host_a.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"from a");
    host_b.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"from b");

    host_a.write_all(b"to a").unwrap();
    host_b.write_all(b"to b").unwrap();
    assert_eq!(a.recv_exact(sock_a, 4), b"to a");
    assert_eq!(b.recv_exact(sock_b, 4), b"to b");
}

#[test]
fn an_idle_uplink_does_not_wake() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    sandbox.send_all(sock, b"ping");
    let mut buf = [0u8; 4];
    conn.read_exact(&mut buf).unwrap();

    // An established connection with nothing to say: the loop waits on its sockets.
    thread::sleep(Duration::from_millis(300));
    let (before, switch_before) = (world.stats().loop_passes, world.switch.stats().loop_passes);
    thread::sleep(Duration::from_millis(1000));
    let passes = world.stats().loop_passes - before;
    assert!(passes <= 2, "{passes} uplink loop passes in an idle second");
    // The switch's own loop (`Switch::run`) sleeps as well, with an uplink attached.
    let switch_passes = world.switch.stats().loop_passes - switch_before;
    assert!(
        switch_passes <= 2,
        "{switch_passes} switch loop passes in an idle second"
    );
}

/// Unread bytes in the receive queue of the loopback TCP socket `local` -> `remote`, from
/// `/proc/net/tcp`.
fn loopback_rx_queue(local: u16, remote: u16) -> Option<usize> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let want = (
        format!("0100007F:{local:04X}"),
        format!("0100007F:{remote:04X}"),
    );
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (f.get(1) == Some(&want.0.as_str()) && f.get(2) == Some(&want.1.as_str()))
            .then(|| usize::from_str_radix(f[4].split(':').nth(1)?, 16).ok())
            .flatten()
    })
}

/// Host-side writer threads driven by a shared stop flag, joined on drop even if a test unwinds.
///
/// Declare after `World` (and any sandboxes) so `Drop` stops and joins all writers before the
/// uplink and its host sockets are torn down.
struct WriterGuard {
    stop: Arc<AtomicBool>,
    handles: Vec<thread::JoinHandle<io::Result<u64>>>,
}

impl WriterGuard {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            handles: Vec::new(),
        }
    }

    fn spawn(&mut self, mut conn: TcpStream) {
        let stop = Arc::clone(&self.stop);
        self.handles.push(thread::spawn(move || -> io::Result<u64> {
            let chunk = vec![0x5au8; 256 << 10];
            conn.set_write_timeout(Some(Duration::from_millis(200)))?;
            let mut written = 0u64;
            while !stop.load(Ordering::Acquire) {
                match conn.write(&chunk) {
                    Ok(0) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        return Err(io::Error::new(
                            ErrorKind::WriteZero,
                            "host writer wrote 0 bytes",
                        ));
                    }
                    Ok(n) => written += n as u64,
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) => {}
                    Err(e) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        return Err(e);
                    }
                }
            }
            Ok(written)
        }));
    }

    /// Signal all writers to stop, join every thread, and return their results in spawn order.
    fn stop_and_join(mut self) -> Vec<io::Result<u64>> {
        self.stop.store(true, Ordering::Release);
        let mut results = Vec::with_capacity(self.handles.len());
        let mut first_panic = None;
        for (i, handle) in self.handles.drain(..).enumerate() {
            match handle.join() {
                Ok(res) => results.push(res),
                Err(_) => {
                    if first_panic.is_none() {
                        first_panic = Some(i);
                    }
                }
            }
        }
        if let Some(i) = first_panic {
            panic!("writer {i} panicked");
        }
        results
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let mut first_panic = None;
        for (i, handle) in self.handles.drain(..).enumerate() {
            if handle.join().is_err() && first_panic.is_none() {
                first_panic = Some(i);
            }
        }
        if let Some(i) = first_panic
            && !thread::panicking()
        {
            panic!("writer {i} panicked");
        }
    }
}

#[test]
fn a_host_socket_buffers_a_bounded_amount_for_a_guest_that_stops_reading() {
    // A guest downloads fast, so the kernel would autotune the host socket's receive buffer
    // up, then stops reading. The uplink stops reading the host socket; what the kernel then
    // queues on it must stay within the fixed buffer (the kernel doubles `SO_RCVBUF`).
    const BOUND: usize = 640 << 10;
    const TARGET: usize = 16 << 20;
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let conn = accept(&listener);
    let uplink_port = conn.peer_addr().unwrap().port();
    let mut writers = WriterGuard::new();
    writers.spawn(conn);
    let mut buf = vec![0u8; 256 << 10];
    let mut got = 0usize;
    wait_until("the guest's first 16 MiB", || {
        while got < TARGET {
            match sandbox.recv_some(sock, &mut buf) {
                Some(0) => panic!("guest hit end of stream after {got} bytes"),
                Some(n) => got += n,
                None => break,
            }
        }
        got >= TARGET
    });
    thread::sleep(Duration::from_millis(1500));
    let queued = loopback_rx_queue(uplink_port, port).expect("the uplink's host socket");
    for (i, res) in writers.stop_and_join().into_iter().enumerate() {
        let written = res.unwrap_or_else(|e| panic!("flow {i} writer failed: {e}"));
        assert!(
            written >= TARGET as u64,
            "flow {i} writer wrote only {written} bytes (expected at least {TARGET})"
        );
    }
    assert!(
        queued > 0,
        "the uplink's host socket receive queue is empty"
    );
    assert!(
        queued <= BOUND,
        "{queued} bytes queued on the uplink's host socket"
    );
    sandbox.close(sock);
}

#[test]
fn one_tenant_with_many_sandboxes_cannot_take_the_flow_budget_from_another() {
    // The reviewer's grab, scaled down: 12 sandboxes of one tenant fill up, then 22 more of it
    // join one at a time, each holding idle connections. Another tenant still connects.
    const MAX: usize = 64;
    let world = World::new(
        HostUplinkConfig {
            max_flows: MAX,
            max_flows_per_sandbox: 8,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let (listener, port) = host_listener();
    let mut greedy = Vec::new();
    let mut held = Vec::new();
    for _ in 0..34 {
        let sb = world.sandbox_of(allow_dialled(), 64, 1);
        while let Ok(sock) = sb.try_connect(dialled(port)) {
            held.push(sock);
        }
        greedy.push(sb);
    }
    assert!(
        held.len() <= MAX / 2,
        "one tenant holds {} of {MAX} flows",
        held.len()
    );
    let other = world.sandbox_of(allow_dialled(), 64, 2);
    let mut theirs = 0;
    while other.try_connect(dialled(port)).is_ok() {
        theirs += 1;
    }
    assert_eq!(theirs, 8, "the other tenant gets its sandbox's whole cap");
    drop(listener);
}

#[test]
fn at_its_udp_cap_a_sandbox_reuses_its_idlest_socket() {
    let world = World::new(
        HostUplinkConfig {
            max_udp_per_sandbox: 4,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(allow_dialled());
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_read_timeout(Some(WAIT)).unwrap();
    let port = host.local_addr().unwrap().port();

    // A fresh source port per request, as a resolver or NTP client does.
    let mut buf = [0u8; 64];
    for i in 0..6u8 {
        let sock = sandbox.udp_socket();
        sandbox.udp_send(sock, &[i], dialled(port));
        let (n, from) = host.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[i]);
        host.send_to(&[i, i], from).unwrap();
        assert_eq!(sandbox.udp_recv(sock).0, [i, i]);
    }
    let s = world.stats();
    assert_eq!((s.udp_opened, s.udp_open, s.udp_evicted), (6, 4, 2));
    assert_eq!(s.refused_capacity, 0);
}

#[derive(Default)]
struct CaptureReturn(std::sync::Mutex<Vec<NicFrame>>);

impl EgressReturn for CaptureReturn {
    fn deliver(&self, _job: JobId, frame: NicFrame) -> Result<(), ReturnError> {
        self.0.lock().unwrap().push(frame);
        Ok(())
    }
}

fn returned_tcp_flags(ret: &CaptureReturn) -> Vec<u8> {
    ret.0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|f| match parse_ip_packet(&f.payload)?.transport {
            TransportMeta::Tcp { flags, .. } => Some(flags),
            _ => None,
        })
        .collect()
}

#[test]
fn a_syn_with_fin_or_rst_never_gets_a_handshake_from_a_refused_destination() {
    let ret = Arc::new(CaptureReturn::default());
    let weak = Arc::downgrade(&ret) as std::sync::Weak<dyn EgressReturn>;
    let uplink = HostSocketUplink::spawn(HostUplinkConfig::default(), weak).unwrap();
    let job = JobId::new(1, 1);
    let (src, dst) = (
        Ipv4Addr::new(203, 0, 113, 10),
        Ipv4Addr::new(169, 254, 169, 254),
    );
    let syn = |port: u16, flags: u8| {
        NicFrame::new_ip(build_ipv4_tcp_packet(
            src,
            dst,
            port,
            80,
            1000,
            0,
            flags,
            65535,
            &[],
        ))
    };
    uplink.send(job, 1, syn(1025, tcp_flags::SYN | tcp_flags::FIN));
    uplink.send(job, 1, syn(1026, tcp_flags::SYN | tcp_flags::RST));
    uplink.send(job, 1, syn(1027, tcp_flags::SYN));
    wait_until("the bare SYN's reset", || {
        !returned_tcp_flags(&ret).is_empty()
    });
    thread::sleep(Duration::from_millis(200));
    let flags = returned_tcp_flags(&ret);
    assert_eq!(
        flags,
        [tcp_flags::RST | tcp_flags::ACK],
        "only the bare SYN is answered"
    );
    let stats = uplink.stats();
    assert_eq!(stats.unsupported_frames, 2);
    assert_eq!(stats.refused_destination, 1);
    assert!(stats.running);
}

/// A loopback listener whose accept queue is full, so further SYNs are dropped: connects to it
/// neither succeed nor fail until they time out.
fn black_hole() -> (socket2::Socket, Vec<TcpStream>, u16) {
    use socket2::{Domain, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    sock.bind(&StdSocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
        .unwrap();
    sock.listen(0).unwrap();
    let port = sock.local_addr().unwrap().as_socket().unwrap().port();
    let mut filler = Vec::new();
    for _ in 0..4 {
        let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        s.set_nonblocking(true).unwrap();
        let _ = s.connect(&StdSocketAddr::from((Ipv4Addr::LOCALHOST, port)).into());
        filler.push(TcpStream::from(s));
    }
    thread::sleep(Duration::from_millis(100));
    (sock, filler, port)
}

#[test]
fn a_connect_that_times_out_reaches_the_guest_as_a_reset_after_the_timeout() {
    const TIMEOUT: Duration = Duration::from_millis(400);
    let world = World::new(
        HostUplinkConfig {
            connect_timeout: TIMEOUT,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let sandbox = world.sandbox(allow_dialled());
    let (_listener, _filler, port) = black_hole();

    let started = Instant::now();
    assert_eq!(sandbox.try_connect(dialled(port)), Err(ECONNREFUSED));
    assert!(started.elapsed() >= TIMEOUT, "{:?}", started.elapsed());
    let stats = world.stats();
    assert_eq!((stats.connect_failed, stats.tcp_open), (1, 0));
}

#[test]
fn a_guest_reset_after_its_fin_resets_a_silent_host() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    sandbox.shutdown_write(sock);
    let mut buf = [0u8; 16];
    assert_eq!(conn.read(&mut buf).unwrap(), 0, "the guest's FIN");
    // The host says nothing more; the guest aborts.
    let mut linger = [0u8; 8];
    linger[..4].copy_from_slice(&1i32.to_ne_bytes());
    sandbox
        .stack
        .tcp_setsockopt(sock, SOL_SOCKET, 13, &linger, sandbox.now_us())
        .unwrap();
    sandbox.close(sock);
    wait_until("the uplink to drop the flow", || {
        world.stats().tcp_open == 0
    });
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let err = conn
        .write_all(&[0u8; 1])
        .and_then(|_| conn.read(&mut buf).map(|_| ()));
    assert!(err.is_err(), "the host connection was reset");
}

#[test]
fn a_host_reset_after_its_fin_resets_a_silent_guest() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let sock = sandbox.connect(dialled(port));
    let conn = accept(&listener);
    conn.shutdown(Shutdown::Write).unwrap();
    assert_eq!(sandbox.recv_to_end(sock), b"");
    socket2::SockRef::from(&conn)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(conn);
    wait_until("the uplink to drop the flow", || {
        world.stats().tcp_open == 0
    });
    wait_until("the guest's connection to be reset", || {
        matches!(
            sandbox.stack.tcp_state(sock),
            None | Some(rvisor_kernel_net::tcp::TcpState::Closed)
        )
    });
}

#[test]
fn an_expired_lease_resets_the_sandboxs_host_connections() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let _sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    world
        .switch
        .update_lease_deadline(sandbox.job_id, 0)
        .unwrap();
    // Even with zero further bytes from the external peer, the idle host flow is promptly reset.
    conn.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut buf = [0u8; 1];
    let err = conn.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    wait_until("the uplink to drop the fenced sandbox", || {
        world.stats().tcp_open == 0
    });
}

#[test]
fn idle_host_flow_resets_promptly_on_natural_lease_expiry_without_peer_bytes() {
    let clock_start = Instant::now();
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();
    let udp_host = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_port = udp_host.local_addr().unwrap().port();

    let _sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    let udp = sandbox.udp_socket();
    sandbox.udp_send(udp, b"hi", dialled(udp_port));
    wait_until("both TCP and UDP flows open", || {
        let s = world.stats();
        s.tcp_open == 1 && s.udp_open == 1
    });

    // Install a future lease deadline ~80ms ahead; the external peer sends zero further bytes.
    let deadline_ms = clock_start.elapsed().as_millis() as u64 + 80;
    world
        .switch
        .update_lease_deadline(sandbox.job_id, deadline_ms)
        .unwrap();

    let started = Instant::now();
    conn.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut buf = [0u8; 1];
    let err = conn.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "idle flow reset took {:?}",
        started.elapsed()
    );
    wait_until("the uplink to drop both TCP and UDP flows", || {
        let s = world.stats();
        s.tcp_open == 0 && s.udp_open == 0
    });
}

#[test]
fn seven_saturated_tenants_cannot_starve_an_eighth_newcomer() {
    const MAX: usize = 64;
    let world = World::new(
        HostUplinkConfig {
            max_flows: MAX,
            max_flows_per_sandbox: MAX,
            max_flows_per_tenant: MAX,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let (listener, port) = host_listener();
    let mut tenants = Vec::new();
    let mut held = Vec::new();
    for tenant_id in 1..=7u64 {
        let sb = world.sandbox_of(allow_dialled(), 64, tenant_id);
        while let Ok(sock) = sb.try_connect(dialled(port)) {
            held.push(sock);
        }
        tenants.push(sb);
    }
    assert!(
        held.len() < MAX,
        "7 cooperating tenants saturated all {MAX} flows ({})",
        held.len()
    );
    // An 8th newcomer tenant must still be able to open a flow from the final 1/8 reserve.
    let newcomer = world.sandbox_of(allow_dialled(), 64, 8);
    let sock = newcomer
        .try_connect(dialled(port))
        .expect("8th newcomer tenant should not be starved");
    newcomer.close(sock);
    drop(listener);
}

#[test]
fn stopping_the_uplink_flips_running_and_switch_counts_down_drops() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    assert!(world.stats().running);
    assert!(world.uplink.is_running());

    // Normal traffic succeeds while running.
    let sock = sandbox.connect(dialled(port));
    let _conn = accept(&listener);
    sandbox.close(sock);
    wait_until("initial uplink frames counted", || {
        world.switch.stats().egress_uplink_frames > 0
    });
    assert_eq!(world.switch.stats().egress_uplink_down_drops, 0);

    // Stopping the uplink transitions `running` from true -> false.
    world.uplink.stop();
    assert!(!world.stats().running);
    assert!(!world.uplink.is_running());

    let frames_before = world.switch.stats().egress_uplink_frames;
    let udp = sandbox.udp_socket();
    sandbox.udp_send(udp, b"while-down", dialled(port));
    wait_until("switch drops egress frames while uplink is down", || {
        world.switch.stats().egress_uplink_down_drops > 0
    });
    assert_eq!(
        world.switch.stats().egress_uplink_frames,
        frames_before,
        "frames sent while uplink is down must not be counted as forwarded"
    );
}

#[test]
fn denied_or_over_quota_udp_at_cap_never_evicts_existing_socket() {
    // Part A: denied destination at per-sandbox UDP cap must not evict an existing valid socket.
    let world = World::new(
        HostUplinkConfig {
            max_udp_per_sandbox: 2,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    // Switch policy allows both DIALLED and 10.9.9.9, but the uplink refuses 10.9.9.9.
    let sandbox = world.sandbox(EgressPolicy::allow_cidrs([
        IpCidr::v4(DIALLED, 32),
        IpCidr::v4(Ipv4Addr::new(10, 9, 9, 9), 32),
    ]));
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.set_read_timeout(Some(WAIT)).unwrap();
    let port = host.local_addr().unwrap().port();

    let s1 = sandbox.udp_socket();
    let s2 = sandbox.udp_socket();
    let mut buf = [0u8; 64];
    sandbox.udp_send(s1, b"one", dialled(port));
    let (n, from1) = host.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"one");
    sandbox.udp_send(s2, b"two", dialled(port));
    let (n, from2) = host.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"two");
    assert_eq!((world.stats().udp_open, world.stats().udp_evicted), (2, 0));

    // Third source port sends to a destination refused by uplink admission.
    let s3 = sandbox.udp_socket();
    sandbox.udp_send(s3, b"denied", SocketAddr::v4(10, 9, 9, 9, 9999));
    wait_until("denied destination counted", || {
        world.stats().refused_destination == 1
    });
    assert_eq!(
        world.stats().udp_evicted,
        0,
        "denied UDP packet must not evict an existing socket"
    );
    assert_eq!(world.stats().udp_open, 2);

    // Both existing sockets still receive replies.
    host.send_to(b"reply1", from1).unwrap();
    host.send_to(b"reply2", from2).unwrap();
    assert_eq!(sandbox.udp_recv(s1).0, b"reply1");
    assert_eq!(sandbox.udp_recv(s2).0, b"reply2");

    // Part B: over-quota UDP packet at per-sandbox UDP cap must not evict an existing socket.
    let world_cap = World::new(
        HostUplinkConfig {
            max_flows: 8,
            max_flows_per_sandbox: 8,
            max_flows_per_tenant: 8,
            max_udp_per_sandbox: 2,
            ..redirect_to_loopback()
        },
        Arc::new(MockUpstreamResolver::new()),
    );
    let (listener, tcp_port) = host_listener();
    let host2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    host2.set_read_timeout(Some(WAIT)).unwrap();
    let udp_port2 = host2.local_addr().unwrap().port();

    // Tenant 1 opens 2 UDP sockets + 2 TCP sockets (= 4 flows = max_flows / 2).
    let t1 = world_cap.sandbox_of(allow_dialled(), 64, 1);
    let u1 = t1.udp_socket();
    let u2 = t1.udp_socket();
    t1.udp_send(u1, b"a", dialled(udp_port2));
    let (_, u1_from) = host2.recv_from(&mut buf).unwrap();
    t1.udp_send(u2, b"b", dialled(udp_port2));
    let (_, u2_from) = host2.recv_from(&mut buf).unwrap();
    let _c1 = t1.connect(dialled(tcp_port));
    let _c2 = t1.connect(dialled(tcp_port));

    // Tenant 2 and Tenant 3 fill to 7 flows (past 3/4 = 6 and 7/8 = 7); Tenant 1 holds 4 flows
    // so even after hypothetically evicting 1 UDP socket (total 6 >= 6, tenant 3 >= share 1),
    // admission must refuse without evicting.
    let t2 = world_cap.sandbox_of(allow_dialled(), 64, 2);
    let mut t2_conns = Vec::new();
    while let Ok(c) = t2.try_connect(dialled(tcp_port)) {
        t2_conns.push(c);
    }
    let t3 = world_cap.sandbox_of(allow_dialled(), 64, 3);
    let _t3_conn = t3.connect(dialled(tcp_port));
    assert!(world_cap.stats().tcp_open + world_cap.stats().udp_open >= 7);

    let refused_before = world_cap.stats().refused_capacity;
    let u3 = t1.udp_socket();
    t1.udp_send(u3, b"over-quota", dialled(udp_port2));
    wait_until("over-quota UDP refused", || {
        world_cap.stats().refused_capacity > refused_before
    });
    assert_eq!(
        world_cap.stats().udp_evicted,
        0,
        "over-quota UDP packet must not evict an existing socket"
    );
    // Both existing UDP sockets of tenant 1 remain intact.
    host2.send_to(b"still-a", u1_from).unwrap();
    host2.send_to(b"still-b", u2_from).unwrap();
    assert_eq!(t1.udp_recv(u1).0, b"still-a");
    assert_eq!(t1.udp_recv(u2).0, b"still-b");
    drop(listener);
}

#[test]
fn moving_a_sandbox_out_resets_its_host_connections() {
    let world = loopback_world();
    let sandbox = world.sandbox(allow_dialled());
    let (listener, port) = host_listener();

    let _sock = sandbox.connect(dialled(port));
    let mut conn = accept(&listener);
    let consumed = sandbox.pump.rx_consumer_idx();
    world
        .switch
        .begin_move_out(
            sandbox.job_id,
            consumed,
            2,
            "127.0.0.1:9".parse().unwrap(),
            REGION,
            rvisor_protocol::PlacementEpoch(2),
        )
        .unwrap();
    wait_until("the uplink to drop the moved sandbox", || {
        world.stats().tcp_open == 0
    });
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0u8; 1];
    let err = conn.read(&mut buf).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ConnectionReset);
}

#[test]
fn stalled_flows_pin_a_bounded_amount_of_host_socket_memory() {
    // Several guests download fast, so the kernel would autotune a host socket's receive
    // buffer upwards, then stop reading. The uplink's host sockets must stay within their fixed
    // buffers (the kernel doubles `SO_RCVBUF`), whatever autotuning would have done.
    const FLOWS: usize = 24;
    const TARGET: usize = 4 << 20;
    let world = loopback_world();
    let (listener, port) = host_listener();
    let mut flows = Vec::new();
    let mut writers = WriterGuard::new();
    for _ in 0..FLOWS {
        let sandbox = world.sandbox(allow_dialled());
        let sock = sandbox.connect(dialled(port));
        let conn = accept(&listener);
        let uplink_port = conn.peer_addr().unwrap().port();
        writers.spawn(conn);
        flows.push((sandbox, sock, uplink_port));
    }
    let mut buf = vec![0u8; 256 << 10];
    let mut got = [0usize; FLOWS];
    wait_until_for("all guests' first 4 MiB", Duration::from_secs(120), || {
        let mut all_done = true;
        for (i, (sandbox, sock, _)) in flows.iter().enumerate() {
            while got[i] < TARGET {
                match sandbox.recv_some(*sock, &mut buf) {
                    Some(0) => panic!("flow {i} hit end of stream after {} bytes", got[i]),
                    Some(n) => got[i] += n,
                    None => break,
                }
            }
            if got[i] < TARGET {
                all_done = false;
            }
        }
        all_done
    });
    thread::sleep(Duration::from_millis(1500));
    let cap = 2 * HostUplinkConfig::default().host_recv_buffer;
    let queued: Vec<usize> = flows
        .iter()
        .map(|(_, _, p)| loopback_rx_queue(*p, port).expect("the uplink's host socket"))
        .collect();
    for (i, res) in writers.stop_and_join().into_iter().enumerate() {
        let written = res.unwrap_or_else(|e| panic!("flow {i} writer failed: {e}"));
        assert!(
            written >= TARGET as u64,
            "flow {i} writer wrote only {written} bytes (expected at least {TARGET})"
        );
    }
    let least = *queued.iter().min().unwrap();
    let most = *queued.iter().max().unwrap();
    assert!(
        least > 0,
        "a host socket had an empty receive queue (min {least}): {queued:?}"
    );
    assert!(
        most <= cap,
        "a host socket queues {most} bytes (cap {cap}): {queued:?}"
    );
}
