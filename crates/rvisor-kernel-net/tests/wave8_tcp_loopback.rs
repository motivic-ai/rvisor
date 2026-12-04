#![forbid(unsafe_code)]

//! Regression tests for Wave 8a TCP loopback conformance improvements:
//! 1. `close()` and `shutdown(SHUT_RD | SHUT_RDWR)` on a listening TCP socket send `RST` to
//!    queued, not-yet-accepted connections while leaving already-accepted connections intact.
//! 2. Live sockets in `FIN_WAIT2` and `TIME_WAIT` (including orphaned sockets after `close()`)
//!    reserve their local port against conflicting `bind()` and ephemeral port allocation, while
//!    `SO_REUSEADDR` allows binding over `TIME_WAIT` per Linux semantics, and cleanup on peer
//!    `RST` or timer expiry releases both slot and port cleanly.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{AF_INET, SOL_SOCKET, net_errno};
use rvisor_kernel_net::stack::{TEST_PEER_IPV4, TestNet};
use rvisor_kernel_net::tcp::{SocketAddr, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::tcp::{TCP_ACK, TCP_RST, TCP_SYN, TcpOptions};

const SO_REUSEADDR: i32 = 2;
const SO_ERROR: i32 = 4;
const SO_LINGER: i32 = 13;

fn set_i32(net: &TestNet, sock: TcpSocketId, level: i32, optname: i32, val: i32) {
    net.stack
        .tcp_setsockopt(sock, level, optname, &val.to_ne_bytes(), net.now_us)
        .unwrap();
}

fn get_i32(net: &TestNet, sock: TcpSocketId, level: i32, optname: i32) -> i32 {
    let mut buf = [0u8; 4];
    let n = net
        .stack
        .tcp_getsockopt(sock, level, optname, &mut buf, net.now_us)
        .unwrap();
    assert_eq!(n, 4);
    i32::from_ne_bytes(buf)
}

fn set_linger_zero(net: &TestNet, sock: TcpSocketId) {
    let mut val = [0u8; 8];
    val[0..4].copy_from_slice(&1i32.to_ne_bytes());
    val[4..8].copy_from_slice(&0i32.to_ne_bytes());
    net.stack
        .tcp_setsockopt(sock, SOL_SOCKET, SO_LINGER, &val, net.now_us)
        .unwrap();
}

#[test]
fn listener_close_sends_rst_to_queued_unaccepted_and_preserves_accepted() {
    let net = TestNet::new_default();
    let stack = &net.stack;
    let now = net.now_us;

    let srv = stack.tcp_socket(AF_INET).unwrap();
    let srv_addr = stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    stack.tcp_listen(srv, 8).unwrap();

    // 1. One connection that IS accepted before listener close.
    let cli_accepted = stack.tcp_socket(AF_INET).unwrap();
    stack.tcp_connect(cli_accepted, srv_addr, now).unwrap();
    let (srv_accepted, _) = stack.tcp_accept(srv).unwrap();
    assert_eq!(stack.tcp_state(cli_accepted), Some(TcpState::Established));
    assert_eq!(stack.tcp_state(srv_accepted), Some(TcpState::Established));

    // 2. Three connections that complete 3WHS on loopback and sit queued in the accept queue.
    let mut unaccepted_clients = Vec::new();
    for _ in 0..3 {
        let cli = stack.tcp_socket(AF_INET).unwrap();
        stack.tcp_connect(cli, srv_addr, now).unwrap();
        assert_eq!(stack.tcp_state(cli), Some(TcpState::Established));
        unaccepted_clients.push(cli);
    }
    // 2 ends of accepted + 3 * 2 ends of queued unaccepted = 8 live shard slots.
    assert_eq!(stack.tcp_engine().total_live_connections(), 8);

    // Close the listener: all 3 queued unaccepted children must be aborted with RST and freed.
    stack.tcp_close(srv, now).unwrap();

    // Each unaccepted client must have received RST -> Closed + ECONNRESET (never clean EOF!).
    for &cli in &unaccepted_clients {
        assert_eq!(
            stack.tcp_state(cli),
            Some(TcpState::Closed),
            "unaccepted client must be reset on listener close"
        );
        let mut buf = [0u8; 16];
        assert_eq!(
            stack.tcp_recv(cli, &mut buf, false, now).map(|(n, _)| n),
            Err(net_errno::ECONNRESET),
            "unaccepted client recv must see ECONNRESET, not EOF"
        );
        stack.tcp_close(cli, now).unwrap();
    }

    // Only the 2 ends of the already-accepted connection remain live!
    assert_eq!(stack.tcp_engine().total_live_connections(), 2);

    // Already-accepted connection stays completely healthy in both directions.
    assert_eq!(stack.tcp_state(cli_accepted), Some(TcpState::Established));
    assert_eq!(stack.tcp_state(srv_accepted), Some(TcpState::Established));
    stack.tcp_send(cli_accepted, b"hello-srv", now).unwrap();
    let mut rbuf = [0u8; 32];
    let (n, _) = stack.tcp_recv(srv_accepted, &mut rbuf, false, now).unwrap();
    assert_eq!(&rbuf[..n], b"hello-srv");

    stack.tcp_send(srv_accepted, b"hello-cli", now).unwrap();
    let (n, _) = stack.tcp_recv(cli_accepted, &mut rbuf, false, now).unwrap();
    assert_eq!(&rbuf[..n], b"hello-cli");
}

#[test]
fn listener_close_emits_wire_rst_segment_to_unaccepted_child() {
    let mut net = TestNet::new_default();
    let l = net.stack.tcp_socket(AF_INET).unwrap();
    net.stack
        .tcp_bind(l, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9601))
        .unwrap();
    net.stack.tcp_listen(l, 8).unwrap();

    let local_ip = net.local_v4();
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        52601,
        9601,
        2000,
        0,
        TCP_SYN,
        32768,
        &TcpOptions::default(),
        &[],
    );
    let (_, sa) = net.pop_tx_tcp().expect("SYN-ACK");
    net.inject_tcp(
        &TEST_PEER_IPV4,
        &local_ip,
        52601,
        9601,
        2001,
        sa.seq.wrapping_add(1),
        TCP_ACK,
        32768,
        &TcpOptions::default(),
        &[],
    );
    assert_eq!(net.stack.tcp_engine().total_live_connections(), 1);

    net.stack.tcp_close(l, net.now_us).unwrap();
    let (_, rst) = net
        .pop_tx_tcp()
        .expect("closing listener must emit RST for queued unaccepted child");
    assert_ne!(
        rst.flags & TCP_RST,
        0,
        "segment to unaccepted child must be RST, got flags={:#x}",
        rst.flags
    );
    assert_eq!(net.stack.tcp_engine().total_live_connections(), 0);
}

#[test]
fn listener_shutdown_rd_and_rdwr_send_rst_to_queued_unaccepted() {
    for (shut_rd, shut_wr) in [(true, false), (true, true)] {
        let net = TestNet::new_default();
        let stack = &net.stack;
        let now = net.now_us;

        let srv = stack.tcp_socket(AF_INET).unwrap();
        let srv_addr = stack
            .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
            .unwrap();
        stack.tcp_listen(srv, 8).unwrap();

        // One already-accepted connection.
        let cli_accepted = stack.tcp_socket(AF_INET).unwrap();
        stack.tcp_connect(cli_accepted, srv_addr, now).unwrap();
        let (srv_accepted, _) = stack.tcp_accept(srv).unwrap();

        // Two queued unaccepted connections.
        let cli_q1 = stack.tcp_socket(AF_INET).unwrap();
        stack.tcp_connect(cli_q1, srv_addr, now).unwrap();
        let cli_q2 = stack.tcp_socket(AF_INET).unwrap();
        stack.tcp_connect(cli_q2, srv_addr, now).unwrap();

        // SHUT_WR alone on a listener must NOT disturb queued unaccepted connections.
        stack.tcp_shutdown(srv, false, true, now).unwrap();
        assert_eq!(stack.tcp_state(cli_q1), Some(TcpState::Established));
        assert_eq!(stack.tcp_state(cli_q2), Some(TcpState::Established));

        // Now shutdown(SHUT_RD) or shutdown(SHUT_RDWR): queued unaccepted connections get RST!
        stack.tcp_shutdown(srv, shut_rd, shut_wr, now).unwrap();
        assert_eq!(stack.tcp_accept(srv), Err(Errno::EINVAL));

        for cli in [cli_q1, cli_q2] {
            assert_eq!(
                stack.tcp_state(cli),
                Some(TcpState::Closed),
                "queued client must receive RST on listener shutdown(rd={shut_rd}, wr={shut_wr})"
            );
            assert_eq!(
                get_i32(&net, cli, SOL_SOCKET, SO_ERROR),
                net_errno::ECONNRESET.0
            );
            stack.tcp_close(cli, now).unwrap();
        }

        // Accepted connection remains healthy and transfers data both ways.
        assert_eq!(stack.tcp_state(cli_accepted), Some(TcpState::Established));
        assert_eq!(stack.tcp_state(srv_accepted), Some(TcpState::Established));
        stack.tcp_send(cli_accepted, b"ping", now).unwrap();
        let mut rbuf = [0u8; 16];
        let (n, _) = stack.tcp_recv(srv_accepted, &mut rbuf, false, now).unwrap();
        assert_eq!(&rbuf[..n], b"ping");
        stack.tcp_send(srv_accepted, b"pong", now).unwrap();
        let (n, _) = stack.tcp_recv(cli_accepted, &mut rbuf, false, now).unwrap();
        assert_eq!(&rbuf[..n], b"pong");

        // Closing the already-shut-down listener is clean and does not affect accepted conn.
        stack.tcp_close(srv, now).unwrap();
        assert_eq!(stack.tcp_engine().total_live_connections(), 2);
    }
}

#[test]
fn fin_wait2_and_time_wait_reserve_ports_and_reuseaddr_over_time_wait() {
    let mut net = TestNet::new_default();
    // Constrain ephemeral range to 2 ports so ephemeral-skipping is 100% deterministic.
    net.stack.tcp_engine().set_local_port_range(45_000, 45_001);

    let srv = net.stack.tcp_socket(AF_INET).unwrap();
    let srv_addr = net
        .stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 44_000))
        .unwrap();
    net.stack.tcp_listen(srv, 8).unwrap();

    // Active client binds explicit port 45000 WITHOUT SO_REUSEADDR and connects.
    let cli = net.stack.tcp_socket(AF_INET).unwrap();
    let cli_addr = SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 45_000);
    net.stack.tcp_bind(cli, cli_addr).unwrap();
    net.stack.tcp_connect(cli, srv_addr, net.now_us).unwrap();
    let (acc, _) = net.stack.tcp_accept(srv).unwrap();

    // Active closer calls close() -> FIN -> peer ACKs -> active side is now orphaned FIN_WAIT2.
    net.stack.tcp_close(cli, net.now_us).unwrap();
    assert_eq!(net.stack.tcp_state(acc), Some(TcpState::CloseWait));
    // Listener is still open; shard has 2 live connections (orphaned FIN_WAIT2 + acc CLOSE_WAIT).
    assert_eq!(net.stack.tcp_engine().total_live_connections(), 2);

    // While active side is in FIN_WAIT2:
    // 1. Explicit bind on 127.0.0.1:45000 without SO_REUSEADDR -> EADDRINUSE.
    let probe1 = net.stack.tcp_socket(AF_INET).unwrap();
    assert_eq!(
        net.stack.tcp_bind(probe1, cli_addr),
        Err(net_errno::EADDRINUSE),
        "bind without SO_REUSEADDR must fail while FIN_WAIT2 holds port"
    );
    net.stack.tcp_close(probe1, net.now_us).unwrap();

    // 2. Wildcard bind on 0.0.0.0:45000 without SO_REUSEADDR -> EADDRINUSE.
    let probe_any = net.stack.tcp_socket(AF_INET).unwrap();
    assert_eq!(
        net.stack
            .tcp_bind(probe_any, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 45_000)),
        Err(net_errno::EADDRINUSE),
        "wildcard bind without SO_REUSEADDR must conflict with FIN_WAIT2 port"
    );
    net.stack.tcp_close(probe_any, net.now_us).unwrap();

    // 3. Explicit bind on 127.0.0.1:45000 WITH SO_REUSEADDR still conflicts with FIN_WAIT2
    //    because the original socket did NOT set SO_REUSEADDR.
    let probe_reuse_fw2 = net.stack.tcp_socket(AF_INET).unwrap();
    set_i32(&net, probe_reuse_fw2, SOL_SOCKET, SO_REUSEADDR, 1);
    assert_eq!(
        net.stack.tcp_bind(probe_reuse_fw2, cli_addr),
        Err(net_errno::EADDRINUSE),
        "bind with SO_REUSEADDR must not override non-reuseaddr FIN_WAIT2 socket"
    );
    net.stack.tcp_close(probe_reuse_fw2, net.now_us).unwrap();

    // 4. Ephemeral port allocation MUST skip 45000 and pick 45001.
    let eph1 = net.stack.tcp_socket(AF_INET).unwrap();
    let eph1_addr = net
        .stack
        .tcp_bind(eph1, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    assert_eq!(eph1_addr.port, 45_001);
    net.stack.tcp_close(eph1, net.now_us).unwrap();

    // Now server closes accepted socket -> FIN -> active orphaned side enters TIME_WAIT!
    // Server's LAST_ACK gets ACKed immediately on loopback and cleans up its orphaned slot.
    net.stack.tcp_close(acc, net.now_us).unwrap();
    assert_eq!(
        net.stack.tcp_engine().total_live_connections(),
        1,
        "only the TIME_WAIT socket should remain live"
    );

    // While active side is in TIME_WAIT:
    // 1. Explicit bind on 127.0.0.1:45000 WITHOUT SO_REUSEADDR -> STILL EADDRINUSE.
    let probe_tw = net.stack.tcp_socket(AF_INET).unwrap();
    assert_eq!(
        net.stack.tcp_bind(probe_tw, cli_addr),
        Err(net_errno::EADDRINUSE),
        "bind without SO_REUSEADDR must fail while TIME_WAIT holds port"
    );
    net.stack.tcp_close(probe_tw, net.now_us).unwrap();

    // 2. Ephemeral port allocation MUST still skip 45000 and pick 45001.
    let eph2 = net.stack.tcp_socket(AF_INET).unwrap();
    let eph2_addr = net
        .stack
        .tcp_bind(eph2, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    assert_eq!(eph2_addr.port, 45_001);
    net.stack.tcp_close(eph2, net.now_us).unwrap();

    // 3. Explicit bind on 127.0.0.1:45000 WITH SO_REUSEADDR over TIME_WAIT -> SUCCEEDS!
    let probe_tw_reuse = net.stack.tcp_socket(AF_INET).unwrap();
    set_i32(&net, probe_tw_reuse, SOL_SOCKET, SO_REUSEADDR, 1);
    assert_eq!(
        net.stack.tcp_bind(probe_tw_reuse, cli_addr),
        Ok(cli_addr),
        "bind WITH SO_REUSEADDR must succeed over TIME_WAIT"
    );
    net.stack.tcp_close(probe_tw_reuse, net.now_us).unwrap();

    // Advance past 2MSL TIME_WAIT (60s) and poll timers -> TIME_WAIT expires and frees slot/port.
    net.now_us += 61_000_000;
    let _ = net.stack.poll_timers(net.now_us);
    assert_eq!(
        net.stack.tcp_engine().total_live_connections(),
        0,
        "TIME_WAIT slot must be reclaimed after 2MSL"
    );

    // Now explicit bind WITHOUT SO_REUSEADDR MUST SUCCEED!
    let probe_after = net.stack.tcp_socket(AF_INET).unwrap();
    assert_eq!(net.stack.tcp_bind(probe_after, cli_addr), Ok(cli_addr));
    net.stack.tcp_close(probe_after, net.now_us).unwrap();
    net.stack.tcp_close(srv, net.now_us).unwrap();
}

#[test]
fn non_orphaned_time_wait_allows_reuseaddr_bind() {
    let net = TestNet::new_default();
    let srv = net.stack.tcp_socket(AF_INET).unwrap();
    let srv_addr = net
        .stack
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
        .unwrap();
    net.stack.tcp_listen(srv, 4).unwrap();

    let cli = net.stack.tcp_socket(AF_INET).unwrap();
    let cli_addr = SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 45_100);
    net.stack.tcp_bind(cli, cli_addr).unwrap();
    net.stack.tcp_connect(cli, srv_addr, net.now_us).unwrap();
    let (acc, _) = net.stack.tcp_accept(srv).unwrap();

    // Active side half-closes via shutdown(SHUT_WR) (fd stays open in ControlTable!)
    // and peer closes -> cli enters TIME_WAIT while still open.
    net.stack
        .tcp_shutdown(cli, false, true, net.now_us)
        .unwrap();
    net.stack.tcp_close(acc, net.now_us).unwrap();
    assert_eq!(net.stack.tcp_state(cli), Some(TcpState::TimeWait));

    // Without SO_REUSEADDR -> EADDRINUSE.
    let s1 = net.stack.tcp_socket(AF_INET).unwrap();
    assert_eq!(net.stack.tcp_bind(s1, cli_addr), Err(net_errno::EADDRINUSE));
    net.stack.tcp_close(s1, net.now_us).unwrap();

    // With SO_REUSEADDR -> SUCCEEDS even though `cli` has not been closed yet!
    let s2 = net.stack.tcp_socket(AF_INET).unwrap();
    set_i32(&net, s2, SOL_SOCKET, SO_REUSEADDR, 1);
    assert_eq!(net.stack.tcp_bind(s2, cli_addr), Ok(cli_addr));
    net.stack.tcp_close(s2, net.now_us).unwrap();
    net.stack.tcp_close(cli, net.now_us).unwrap();
    net.stack.tcp_close(srv, net.now_us).unwrap();
}

#[test]
fn orphaned_fin_wait2_cleans_up_on_peer_rst_and_timer_expiry() {
    // Subtest A: Peer sends RST while active closer is in orphaned FIN_WAIT2 -> immediate cleanup.
    {
        let net = TestNet::new_default();
        let srv = net.stack.tcp_socket(AF_INET).unwrap();
        let srv_addr = net
            .stack
            .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
            .unwrap();
        net.stack.tcp_listen(srv, 4).unwrap();

        let cli = net.stack.tcp_socket(AF_INET).unwrap();
        let cli_addr = SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 45_200);
        net.stack.tcp_bind(cli, cli_addr).unwrap();
        net.stack.tcp_connect(cli, srv_addr, net.now_us).unwrap();
        let (acc, _) = net.stack.tcp_accept(srv).unwrap();

        // Active closer enters orphaned FIN_WAIT2.
        net.stack.tcp_close(cli, net.now_us).unwrap();
        assert_eq!(net.stack.tcp_engine().total_live_connections(), 2);

        // Peer aborts with SO_LINGER(on, 0) -> sends RST to orphaned FIN_WAIT2!
        set_linger_zero(&net, acc);
        net.stack.tcp_close(acc, net.now_us).unwrap();

        // Both slots must be freed immediately (zero slot leak!) and port 45200 released.
        assert_eq!(
            net.stack.tcp_engine().total_live_connections(),
            0,
            "orphaned FIN_WAIT2 slot must be freed on peer RST"
        );
        let rebind = net.stack.tcp_socket(AF_INET).unwrap();
        assert_eq!(net.stack.tcp_bind(rebind, cli_addr), Ok(cli_addr));
        net.stack.tcp_close(rebind, net.now_us).unwrap();
        net.stack.tcp_close(srv, net.now_us).unwrap();
    }

    // Subtest B: Orphaned FIN_WAIT2 (via direct close()) expires via tcp_fin_timeout when peer is silent.
    {
        let mut net = TestNet::new_default();
        let srv = net.stack.tcp_socket(AF_INET).unwrap();
        let srv_addr = net
            .stack
            .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
            .unwrap();
        net.stack.tcp_listen(srv, 4).unwrap();

        let cli = net.stack.tcp_socket(AF_INET).unwrap();
        let cli_addr = SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 45_201);
        net.stack.tcp_bind(cli, cli_addr).unwrap();
        net.stack.tcp_connect(cli, srv_addr, net.now_us).unwrap();
        let (acc, _) = net.stack.tcp_accept(srv).unwrap();

        net.stack.tcp_close(cli, net.now_us).unwrap();
        assert_eq!(net.stack.tcp_engine().total_live_connections(), 2);

        // Before timer expiry, port is still reserved.
        let p1 = net.stack.tcp_socket(AF_INET).unwrap();
        assert_eq!(net.stack.tcp_bind(p1, cli_addr), Err(net_errno::EADDRINUSE));
        net.stack.tcp_close(p1, net.now_us).unwrap();

        // Advance past tcp_fin_timeout (60s) and poll timers.
        net.now_us += 61_000_000;
        let _ = net.stack.poll_timers(net.now_us);
        assert_eq!(
            net.stack.tcp_engine().total_live_connections(),
            1,
            "orphaned FIN_WAIT2 slot must expire and leave only peer's CLOSE_WAIT slot"
        );

        // Port 45201 is now free for binding without SO_REUSEADDR.
        let p2 = net.stack.tcp_socket(AF_INET).unwrap();
        assert_eq!(net.stack.tcp_bind(p2, cli_addr), Ok(cli_addr));
        net.stack.tcp_close(p2, net.now_us).unwrap();
        set_linger_zero(&net, acc);
        net.stack.tcp_close(acc, net.now_us).unwrap();
        net.stack.tcp_close(srv, net.now_us).unwrap();
    }

    // Subtest C: shutdown(SHUT_WR) -> FIN_WAIT2 -> then close() arms orphan timer and cleans up.
    {
        let mut net = TestNet::new_default();
        let srv = net.stack.tcp_socket(AF_INET).unwrap();
        let srv_addr = net
            .stack
            .tcp_bind(srv, SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 0))
            .unwrap();
        net.stack.tcp_listen(srv, 4).unwrap();

        let cli = net.stack.tcp_socket(AF_INET).unwrap();
        let cli_addr = SocketAddr::new(IpAddrBytes::LOOPBACK_V4, 45_202);
        net.stack.tcp_bind(cli, cli_addr).unwrap();
        net.stack.tcp_connect(cli, srv_addr, net.now_us).unwrap();
        let (acc, _) = net.stack.tcp_accept(srv).unwrap();

        net.stack
            .tcp_shutdown(cli, false, true, net.now_us)
            .unwrap();
        assert_eq!(net.stack.tcp_state(cli), Some(TcpState::FinWait2));
        net.stack.tcp_close(cli, net.now_us).unwrap();
        assert_eq!(net.stack.tcp_engine().total_live_connections(), 2);

        net.now_us += 61_000_000;
        let _ = net.stack.poll_timers(net.now_us);
        assert_eq!(
            net.stack.tcp_engine().total_live_connections(),
            1,
            "closed-in-FIN_WAIT2 orphan must expire via timer"
        );

        let p = net.stack.tcp_socket(AF_INET).unwrap();
        assert_eq!(net.stack.tcp_bind(p, cli_addr), Ok(cli_addr));
        net.stack.tcp_close(p, net.now_us).unwrap();
        set_linger_zero(&net, acc);
        net.stack.tcp_close(acc, net.now_us).unwrap();
        net.stack.tcp_close(srv, net.now_us).unwrap();
    }
}
