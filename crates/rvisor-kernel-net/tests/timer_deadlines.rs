#![forbid(unsafe_code)]

//! Regression tests and busy-path benchmark for deadline-driven TCP/reassembly timer scheduling
//! (`next_timer_deadline_us`, `park_timers`, `unpark_timers`, `TCP_USER_TIMEOUT`, `TCP_CORK`,
//! IPv4 fragment reassembly expiry, and state-gated keepalive/TLP deadlines).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET, AF_INET6, IPPROTO_TCP, SOL_SOCKET};
use rvisor_kernel_net::addr::SandboxId;
use rvisor_kernel_net::stack::{NetStack, TEST_PEER_IPV4, TestNet};
use rvisor_kernel_net::tcp::shard::DEFAULT_CORK_TIMEOUT_US;
use rvisor_kernel_net::tcp::{SocketAddr, TcpState};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::{DEFAULT_FRAG_TIMEOUT_US, IpAddrBytes};
use rvisor_kernel_net::wire::nic::{NicFrameMeta, VecTxSink};
use rvisor_kernel_net::wire::tcp::{TCP_ACK, TCP_FIN, TcpOptions};

const SO_KEEPALIVE: i32 = 9;
const TCP_CORK: i32 = 3;
const TCP_KEEPIDLE: i32 = 4;
const TCP_KEEPINTVL: i32 = 5;
const TCP_KEEPCNT: i32 = 6;
const TCP_USER_TIMEOUT: i32 = 18;

fn set_i32(
    stack: &NetStack,
    sock: rvisor_kernel_net::tcp::TcpSocketId,
    level: i32,
    opt: i32,
    v: i32,
    now_us: u64,
) {
    stack
        .tcp_setsockopt(sock, level, opt, &v.to_le_bytes(), now_us)
        .unwrap();
}

/// Invariant: after `poll_timers(now)`, `next_timer_deadline_us()` must be `None` or strictly
/// greater than `now` — never `<= now` (which would cause a deadline-driven timer thread to
/// busy-loop). Checked across FIN_WAIT_1, FIN_WAIT_2, CLOSING, LAST_ACK, and TIME_WAIT with
/// `SO_KEEPALIVE` enabled and with TLP armed.
#[test]
fn next_timer_deadline_never_lags_behind_now_after_poll_timers() {
    let assert_no_past_deadline = |net: &mut TestNet, label: &str| {
        let now = net.now_us;
        let _ = net.stack.poll_timers(now);
        if let Some(d) = net.stack.next_timer_deadline_us() {
            assert!(
                d > now,
                "{label}: next_timer_deadline_us()={d} <= now={now} after poll_timers"
            );
        }
    };

    // 1. FIN_WAIT_1 -> FIN_WAIT_2 with SO_KEEPALIVE (keepidle=1s) and TLP armed.
    {
        let mut net = TestNet::new_default();
        let (sock, peer) = net.create_active_established_v4(9100, 0x1000, TcpOptions::default());
        set_i32(&net.stack, sock, SOL_SOCKET, SO_KEEPALIVE, 1, net.now_us);
        set_i32(&net.stack, sock, IPPROTO_TCP, TCP_KEEPIDLE, 1, net.now_us);
        set_i32(&net.stack, sock, IPPROTO_TCP, TCP_KEEPINTVL, 1, net.now_us);
        set_i32(&net.stack, sock, IPPROTO_TCP, TCP_KEEPCNT, 2, net.now_us);

        // Send a segment so TLP + RTO are armed, then shutdown(SHUT_WR) -> FIN_WAIT_1.
        net.stack.tcp_send(sock, b"hello", net.now_us).unwrap();
        let tx = net.pop_tx_tcp().expect("data").1;
        net.stack
            .tcp_shutdown(sock, false, true, net.now_us)
            .unwrap();
        let fin = net.pop_tx_tcp().expect("FIN").1;
        assert_eq!(net.stack.tcp_state(sock), Some(TcpState::FinWait1));
        net.now_us += 2_000_000;
        assert_no_past_deadline(&mut net, "FIN_WAIT_1 past keepidle");

        // Peer ACKs data + FIN -> FIN_WAIT_2 (keepalive was re-armed on ACK in the old code).
        let ack_seq = fin.seq.wrapping_add(1);
        assert_eq!(ack_seq, tx.seq.wrapping_add(6));
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq,
            ack_seq,
            TCP_ACK,
            65_535,
            &TcpOptions::default(),
            &[],
        );
        assert_eq!(net.stack.tcp_state(sock), Some(TcpState::FinWait2));
        net.now_us += 5_000_000;
        assert_no_past_deadline(&mut net, "FIN_WAIT_2 past keepidle");
        // In FIN_WAIT_2 with no pending data and keepalive inapplicable, no timer remains armed.
        assert_eq!(net.stack.next_timer_deadline_us(), None);

        // Peer FIN -> TIME_WAIT.
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq,
            ack_seq,
            TCP_FIN | TCP_ACK,
            65_535,
            &TcpOptions::default(),
            &[],
        );
        assert_eq!(net.stack.tcp_state(sock), Some(TcpState::TimeWait));
        net.now_us += 5_000_000;
        assert_no_past_deadline(&mut net, "TIME_WAIT before 2MSL");
        net.now_us += 70_000_000;
        assert_no_past_deadline(&mut net, "TIME_WAIT after 2MSL");
        assert_eq!(net.stack.next_timer_deadline_us(), None);
    }

    // 2. CLOSING with SO_KEEPALIVE + TLP armed.
    {
        let mut net = TestNet::new_default();
        let (sock, peer) = net.create_active_established_v4(9101, 0x2000, TcpOptions::default());
        set_i32(&net.stack, sock, SOL_SOCKET, SO_KEEPALIVE, 1, net.now_us);
        set_i32(&net.stack, sock, IPPROTO_TCP, TCP_KEEPIDLE, 1, net.now_us);
        net.stack.tcp_send(sock, b"x", net.now_us).unwrap();
        let _ = net.pop_tx_tcp();
        net.stack
            .tcp_shutdown(sock, false, true, net.now_us)
            .unwrap();
        let _ = net.pop_tx_tcp();
        // Simultaneous FIN from peer (not ACKing our FIN) -> CLOSING.
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq,
            peer.peer_ack,
            TCP_FIN | TCP_ACK,
            65_535,
            &TcpOptions::default(),
            &[],
        );
        assert_eq!(net.stack.tcp_state(sock), Some(TcpState::Closing));
        net.now_us += 2_000_000;
        assert_no_past_deadline(&mut net, "CLOSING past keepidle");
    }

    // 3. LAST_ACK with SO_KEEPALIVE + TLP armed.
    {
        let mut net = TestNet::new_default();
        let (sock, peer) = net.create_active_established_v4(9102, 0x3000, TcpOptions::default());
        set_i32(&net.stack, sock, SOL_SOCKET, SO_KEEPALIVE, 1, net.now_us);
        set_i32(&net.stack, sock, IPPROTO_TCP, TCP_KEEPIDLE, 1, net.now_us);
        net.inject_tcp(
            &peer.peer_ip,
            &peer.local_ip,
            peer.peer_port,
            peer.local_port,
            peer.peer_seq,
            peer.peer_ack,
            TCP_FIN | TCP_ACK,
            65_535,
            &TcpOptions::default(),
            &[],
        );
        assert_eq!(net.stack.tcp_state(sock), Some(TcpState::CloseWait));
        net.stack.tcp_send(sock, b"y", net.now_us).unwrap();
        let _ = net.pop_tx_tcp();
        net.stack
            .tcp_shutdown(sock, false, true, net.now_us)
            .unwrap();
        let _ = net.pop_tx_tcp();
        assert_eq!(net.stack.tcp_state(sock), Some(TcpState::LastAck));
        net.now_us += 2_000_000;
        assert_no_past_deadline(&mut net, "LAST_ACK past keepidle");
    }
}

/// Finding 2: `TCP_USER_TIMEOUT` must be reported by `next_timer_deadline_us()` so a
/// deadline-driven timer thread aborts at the user timeout rather than waiting for the next
/// RTO backoff step.
#[test]
fn user_timeout_aborts_at_deadline_without_rto_overshoot() {
    for timeout_ms in [5_000i32, 30_000i32] {
        let mut net = TestNet::new_default();
        let (sock, _peer) = net.create_active_established_v4(9200, 0x4000, TcpOptions::default());
        set_i32(
            &net.stack,
            sock,
            IPPROTO_TCP,
            TCP_USER_TIMEOUT,
            timeout_ms,
            net.now_us,
        );
        let t0 = net.now_us;
        net.stack.tcp_send(sock, b"unacked", t0).unwrap();
        net.drain_all_tx();

        let mut steps = 0usize;
        while net.stack.tcp_state(sock) != Some(TcpState::Closed) {
            let d = net
                .stack
                .next_timer_deadline_us()
                .expect("user_timeout must keep a deadline armed");
            assert!(d >= net.now_us, "deadline moved backwards");
            net.now_us = d;
            let _ = net.stack.poll_timers(net.now_us);
            net.drain_all_tx();
            steps += 1;
            assert!(
                steps < 64,
                "too many timer polls for TCP_USER_TIMEOUT={timeout_ms}ms"
            );
        }
        let elapsed_ms = (net.now_us - t0) / 1_000;
        assert_eq!(
            elapsed_ms, timeout_ms as u64,
            "TCP_USER_TIMEOUT={timeout_ms}ms aborted at {elapsed_ms}ms instead of {timeout_ms}ms"
        );
    }
}

/// Finding 3: When a timer thread is parked until a long deadline (e.g. 200 ms RTO or 60 s
/// keepalive), socket operations and ACKs that only arm later deadlines must not wake it,
/// while arming a strictly earlier deadline (e.g. 40 ms delayed ACK) wakes it immediately.
#[test]
fn parked_timer_thread_ignores_later_deadlines_and_wakes_on_earlier() {
    let net = NetSubsystem::new_default(SandboxId::new(1, 534));
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let c_cb = Arc::clone(&clock);
    net.set_clock(Some(Arc::new(move || c_cb.load(Ordering::Acquire))));

    let wakes = Arc::new(AtomicUsize::new(0));
    let w_cb = Arc::clone(&wakes);
    net.set_timer_waker(Some(Arc::new(move || {
        w_cb.fetch_add(1, Ordering::AcqRel);
    })));

    // Establish a loopback TCP connection so we have live sockets in `net.stack()`.
    let srv = net.stack().tcp_socket(AF_INET).unwrap();
    net.stack()
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9300))
        .unwrap();
    net.stack().tcp_listen(srv, 8).unwrap();
    let cli = net.stack().tcp_socket(AF_INET).unwrap();
    let now = clock.load(Ordering::Acquire);
    let _ = net
        .stack()
        .tcp_connect(cli, SocketAddr::v4(127, 0, 0, 1, 9300), now)
        .unwrap();
    let (acc, _) = net.stack().tcp_accept(srv).unwrap();

    // Arm a long keepalive (60 s) and park the timer thread until that deadline.
    set_i32(net.stack(), cli, SOL_SOCKET, SO_KEEPALIVE, 1, now);
    set_i32(net.stack(), cli, IPPROTO_TCP, TCP_KEEPIDLE, 60, now);
    let parked_d = net.park_timers().expect("keepalive deadline");
    assert_eq!(parked_d, now + 60_000_000);
    assert_eq!(wakes.load(Ordering::Acquire), 0);

    // Send on an external connection (or advance clock slightly and re-arm keepalive later):
    // re-arming keepalive at `now + 1ms + 60s` is strictly LATER than `parked_d`, so no wake!
    clock.store(now + 1_000, Ordering::Release);
    set_i32(
        net.stack(),
        cli,
        IPPROTO_TCP,
        TCP_KEEPIDLE,
        120,
        now + 1_000,
    );
    net.process_nic_rx(&[]);
    assert_eq!(
        wakes.load(Ordering::Acquire),
        0,
        "arming a later deadline must not wake a timer thread parked on an earlier deadline"
    );

    // Sending 1 byte over loopback arms a 40 ms delayed ACK on `acc` (much earlier than +60 s),
    // which must wake the parked timer thread once.
    let _ = net.stack().tcp_send(cli, b"a", now + 2_000).unwrap();
    net.process_nic_rx(&[]);
    assert_eq!(
        wakes.load(Ordering::Acquire),
        1,
        "arming an earlier deadline (40 ms delack < 60 s keepalive) must wake the timer thread"
    );

    let _ = net.stack().tcp_close(acc, now + 2_000);
    let _ = net.stack().tcp_close(cli, now + 2_000);
    let _ = net.stack().tcp_close(srv, now + 2_000);
}

/// Finding 4a: A partial IPv4 fragment arms `next_timer_deadline_us()` for the 30 s reassembly
/// timeout and is evicted cleanly when `poll_timers` runs at that deadline.
#[test]
fn ipv4_fragment_reassembly_reports_expiry_deadline() {
    let mut net = TestNet::new_default();
    let local_ip = net.local_v4();
    let t0 = net.now_us;

    // Construct a minimal IPv4 first fragment (MF=1, offset=0, 8-byte payload).
    let mut frag = vec![0u8; 28];
    frag[0] = 0x45;
    frag[2..4].copy_from_slice(&28u16.to_be_bytes());
    frag[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
    frag[6..8].copy_from_slice(&0x2000u16.to_be_bytes()); // MF=1, off=0
    frag[8] = 64;
    frag[9] = 17; // UDP
    frag[12..16].copy_from_slice(&TEST_PEER_IPV4.v4_octets());
    frag[16..20].copy_from_slice(&local_ip.v4_octets());
    // Compute IPv4 header checksum.
    let mut sum = 0u32;
    for &[a, b] in frag[..20].as_chunks::<2>().0 {
        sum += u32::from(u16::from_be_bytes([a, b]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let csum = !(sum as u16);
    frag[10..12].copy_from_slice(&csum.to_be_bytes());

    assert_eq!(net.stack.next_timer_deadline_us(), None);
    let _ = net
        .stack
        .process_rx_batch(&[(NicFrameMeta::default(), frag.as_slice())], t0);
    let d = net
        .stack
        .next_timer_deadline_us()
        .expect("partial IPv4 fragment must arm reassembly expiry deadline");
    assert_eq!(d, t0 + DEFAULT_FRAG_TIMEOUT_US);

    net.now_us = d;
    let _ = net.stack.poll_timers(net.now_us);
    assert_eq!(
        net.stack.next_timer_deadline_us(),
        None,
        "expired IPv4 fragment must be evicted at its deadline"
    );
}

/// Finding 4c: `TCP_CORK` arms a 200 ms flush deadline and emits the corked segment on time.
#[test]
fn tcp_cork_reports_200ms_flush_deadline() {
    let mut net = TestNet::new_default();
    let (sock, _peer) = net.create_active_established_v4(9400, 0x5000, TcpOptions::default());
    set_i32(&net.stack, sock, IPPROTO_TCP, TCP_CORK, 1, net.now_us);
    let t0 = net.now_us;

    // Sending fewer than MSS bytes under TCP_CORK holds the data and arms the 200 ms timer.
    net.stack.tcp_send(sock, b"corked!", t0).unwrap();
    assert!(
        net.pop_tx_tcp().is_none(),
        "sub-MSS send under TCP_CORK should be held until cork timeout"
    );
    let d = net
        .stack
        .next_timer_deadline_us()
        .expect("TCP_CORK must report a 200 ms flush deadline");
    assert_eq!(d, t0 + DEFAULT_CORK_TIMEOUT_US);

    net.now_us = d;
    let _ = net.stack.poll_timers(net.now_us);
    let (_, seg) = net
        .pop_tx_tcp()
        .expect("TCP_CORK must flush buffered data at 200 ms deadline");
    assert_eq!(seg.payload.len(), 7);
}

fn read_voluntary_switches(tid: i64) -> u64 {
    let Ok(s) = std::fs::read_to_string(format!("/proc/self/task/{tid}/status")) else {
        return 0;
    };
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            return rest.trim().parse().unwrap_or(0);
        }
    }
    0
}

/// Finding 3 committed busy-path benchmark: compares a deadline-driven timer thread (with
/// `park_timers` / `earliest_timer_armed < parked_until_us` wake suppression) against a
/// fixed 5 ms tick timer thread over 5,000 send-100B + ACK rounds on an active TCP connection
/// with an armed RTO (interleaved in one invocation).
#[test]
#[ignore = "benchmark: busy send/ACK timer-thread wakeups (deadline-driven vs 5 ms tick)"]
fn bench_busy_send_ack_timer_wakeups() {
    const ROUNDS: usize = 5_000;
    const TRIALS: usize = 5;

    let run_one = |deadline_mode: bool| -> (f64, u64) {
        let net = NetSubsystem::new_default(SandboxId::new(1, 700));
        let peer = NetSubsystem::new_default(SandboxId::new(1, 701));
        let start = Instant::now();
        let clock = Arc::new(move || 1_000_000 + start.elapsed().as_micros() as u64);
        net.set_clock(Some(
            Arc::clone(&clock) as Arc<dyn Fn() -> u64 + Send + Sync>
        ));
        peer.set_clock(Some(
            Arc::clone(&clock) as Arc<dyn Fn() -> u64 + Send + Sync>
        ));

        let srv = peer.stack().tcp_socket(AF_INET6).unwrap();
        peer.stack()
            .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V6, 9500))
            .unwrap();
        peer.stack().tcp_listen(srv, 8).unwrap();
        let cli = net.stack().tcp_socket(AF_INET6).unwrap();
        let peer_ip = peer.stack().identity().ipv6_addr;
        let _ = net
            .stack()
            .tcp_connect(
                cli,
                SocketAddr::new(IpAddrBytes::from_v6(peer_ip), 9500),
                net.now_us(),
            )
            .unwrap();
        let pump = |a: &NetSubsystem, b: &NetSubsystem| {
            let mut tx = VecTxSink::new();
            if a.drain_nic_tx(&mut tx) > 0 {
                let batch: Vec<_> = tx
                    .frames
                    .iter()
                    .map(|f| (f.meta, f.bytes.as_slice()))
                    .collect();
                b.process_nic_rx(&batch);
            }
        };
        for _ in 0..8 {
            pump(&net, &peer);
            pump(&peer, &net);
        }
        let (acc, _) = peer.stack().tcp_accept(srv).unwrap();

        let wake = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let tid_slot = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let switches_delta = Arc::new(std::sync::atomic::AtomicU64::new(0));

        if deadline_mode {
            let w_cb = Arc::clone(&wake);
            net.set_timer_waker(Some(Arc::new(move || {
                let (lock, cv) = &*w_cb;
                lock.lock().unwrap().1 = true;
                cv.notify_one();
            })));
        }

        let net_bg = Arc::clone(&net);
        let wake_bg = Arc::clone(&wake);
        let stop_bg = Arc::clone(&stop);
        let tid_bg = Arc::clone(&tid_slot);
        let sw_bg = Arc::clone(&switches_delta);
        let timer_thread = thread::spawn(move || {
            // Read Linux TID from /proc/thread-self/stat (field 0) without unsafe.
            let tid: i64 = std::fs::read_to_string("/proc/thread-self/stat")
                .ok()
                .and_then(|s| s.split_whitespace().next()?.parse().ok())
                .unwrap_or(0);
            tid_bg.store(tid, Ordering::Release);
            let sw0 = read_voluntary_switches(tid);
            let (lock, cv) = &*wake_bg;
            while !stop_bg.load(Ordering::Acquire) {
                if deadline_mode {
                    let now = net_bg.now_us();
                    let soon = now + 5_000;
                    let deadline = match net_bg.next_timer_deadline_us() {
                        Some(d) if d <= soon => Some(d),
                        _ => net_bg.park_timers(),
                    };
                    let mut w = lock.lock().unwrap();
                    if !w.0 && !w.1 {
                        w = match deadline {
                            Some(d) => {
                                let wait = Duration::from_micros(d.saturating_sub(now));
                                cv.wait_timeout(w, wait).unwrap().0
                            }
                            None => cv.wait(w).unwrap(),
                        };
                    }
                    if w.0 {
                        break;
                    }
                    w.1 = false;
                    drop(w);
                    net_bg.unpark_timers();
                    net_bg.poll_timers();
                } else {
                    let w = lock.lock().unwrap();
                    if w.0 {
                        break;
                    }
                    let _ = cv.wait_timeout(w, Duration::from_millis(5)).unwrap();
                    net_bg.poll_timers();
                }
            }
            let sw1 = read_voluntary_switches(tid);
            sw_bg.store(sw1.saturating_sub(sw0), Ordering::Release);
        });

        while tid_slot.load(Ordering::Acquire) == 0 {
            thread::yield_now();
        }
        // Let the timer thread park once before starting timed rounds.
        thread::sleep(Duration::from_millis(10));

        let payload = [0xABu8; 100];
        let mut rbuf = [0u8; 256];
        let t0 = Instant::now();
        for _ in 0..ROUNDS {
            let _ = net.stack().tcp_send(cli, &payload, net.now_us()).unwrap();
            net.process_nic_rx(&[]);
            pump(&net, &peer);
            let _ = peer.stack().tcp_recv(acc, &mut rbuf, false, peer.now_us());
            // Force immediate ACK back so every round completes synchronously.
            let _ = peer.stack().tcp_send(acc, b"k", peer.now_us());
            pump(&peer, &net);
            let _ = net.stack().tcp_recv(cli, &mut rbuf, false, net.now_us());
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;

        stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*wake;
            lock.lock().unwrap().0 = true;
            cv.notify_all();
        }
        timer_thread.join().unwrap();
        let _ = net.stack().tcp_close(cli, net.now_us());
        let _ = peer.stack().tcp_close(acc, peer.now_us());
        let _ = peer.stack().tcp_close(srv, peer.now_us());
        (elapsed_ms, switches_delta.load(Ordering::Acquire))
    };

    for trial in 1..=TRIALS {
        let (d_ms, d_sw) = run_one(true);
        let (t_ms, t_sw) = run_one(false);
        println!(
            "trial {trial}: deadline-driven={d_ms:.2} ms (timer_switches={d_sw}) | 5ms-tick={t_ms:.2} ms (timer_switches={t_sw})"
        );
    }
}
