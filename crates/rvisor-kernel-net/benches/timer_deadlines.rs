#![forbid(unsafe_code)]

//! Busy-path benchmark comparing a deadline-driven timer thread (with
//! `park_timers` / `earliest_timer_armed < parked_until_us` wake suppression)
//! against a fixed 5 ms tick timer thread over 5,000 send-100B + ACK rounds on
//! an active TCP connection with an armed RTO (interleaved in one invocation).
//!
//! Run with:
//!   `cargo bench -p rvisor-kernel-net --bench timer_deadlines`

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::AF_INET6;
use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::tcp::SocketAddr;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::VecTxSink;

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

fn main() {
    const ROUNDS: usize = 5_000;
    const TRIALS: usize = 5;

    let run_one = |deadline_mode: bool| -> (f64, u64) {
        let net = NetSubsystem::new_default(JobId::new(1, 700));
        let peer = NetSubsystem::new_default(JobId::new(1, 701));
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
