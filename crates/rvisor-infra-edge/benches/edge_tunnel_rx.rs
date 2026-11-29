#![forbid(unsafe_code)]

//! Edge tunnel receive ceiling: workers blast RVTN v2 HMAC data frames, unpaced, at a real
//! `EdgeUdpNode`, which verifies each one and emits its inner packet to one internet peer.
//! Every variant of the tunnel reactor runs in the same invocation, trials interleaved.
//!
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench edge_tunnel_rx
//! ```
//! Optional: `RVISOR_EDGE_TRIALS` (3), `RVISOR_EDGE_SECS` (2), `RVISOR_EDGE_WORKERS` (8, one
//! UDP socket and one thread each), `RVISOR_EDGE_VARIANTS` (`1,32,32m,32t4,32ut2,32ut4`: the
//! `tunnel_rx_batch`, then `m` for `tunnel_tx_mmsg`, `u` for `tunnel_verify_unlocked`, and
//! `t<n>` last for `tunnel_rx_threads`).
//! Everything is on `127.0.0.1` with port 0.

use std::env;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::packet::build_ipv4_udp_packet;
use rvisor_infra_edge::router::{
    DEFAULT_UDP_SOCKET_BUF_BYTES, EdgeRouter, EdgeRouterConfig, EdgeUdpNode, InMemoryDirectory,
    configure_udp_socket_buffers,
};
use rvisor_infra_edge::tunnel::{TunnelFlags, TunnelHeader, encode_intra_region_frame_into};
use rvisor_protocol::{JobId, PlacementEpoch};

const KEY: [u8; 32] = [0x7A; 32];
// Same sizes as `multihost_tunnel`: 1,352 B payload, 1,380 B inner packet, 1,488 B on the wire.
const PAYLOAD: usize = 1352;

#[derive(Clone, Copy)]
struct Run {
    sent: u64,
    received: u64,
    span: Duration,
    rcvbuf_errors: Option<u64>,
}

impl Run {
    fn pps(&self) -> f64 {
        self.received as f64 / self.span.as_secs_f64().max(1e-9)
    }
    fn gbps(&self) -> f64 {
        self.pps() * (PAYLOAD * 8) as f64 / 1e9
    }
    fn loss(&self) -> f64 {
        100.0 * self.sent.saturating_sub(self.received) as f64 / self.sent.max(1) as f64
    }
}

fn env_num(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let trials = env_num("RVISOR_EDGE_TRIALS", 3) as usize;
    let secs = env_num("RVISOR_EDGE_SECS", 2);
    let workers = env_num("RVISOR_EDGE_WORKERS", 8) as usize;
    let variants: Vec<String> = env::var("RVISOR_EDGE_VARIANTS")
        .unwrap_or_else(|_| "1,32,32m,32t4,32ut2,32ut4".to_owned())
        .split(',')
        .map(|b| b.trim().to_owned())
        .collect();
    println!(
        "=== edge_tunnel_rx: worker -> EdgeUdpNode tunnel (RVTN v2 HMAC) -> internet peer ==="
    );
    println!(
        "trials={trials} secs={secs} workers={workers} variants={variants:?} payload={PAYLOAD}B cpus={}",
        thread::available_parallelism().map_or(0, |n| n.get())
    );
    let mut all = vec![Vec::new(); variants.len()];
    for t in 1..=trials {
        println!("--- trial {t}/{trials} ---");
        for (i, variant) in variants.iter().enumerate() {
            let r = run(variant, secs, workers);
            let errs = r.rcvbuf_errors.map_or("-".to_owned(), |e| e.to_string());
            println!(
                "  {variant:<6} {:9.0} datagrams/s  goodput={:6.3} Gbit/s  sent={}  received={}  loss={:5.2}%  host_rcvbuf_errors={errs}",
                r.pps(),
                r.gbps(),
                r.sent,
                r.received,
                r.loss()
            );
            all[i].push(r);
        }
    }
    println!("=== summary over {trials} trials: median [min-max] ===");
    for (i, variant) in variants.iter().enumerate() {
        let pps: Vec<f64> = all[i].iter().map(Run::pps).collect();
        let gbps: Vec<f64> = all[i].iter().map(Run::gbps).collect();
        let loss: Vec<f64> = all[i].iter().map(Run::loss).collect();
        println!(
            "  {variant:<6} datagrams/s {}  goodput {} Gbit/s  loss {} %",
            spread(&pps, 0),
            spread(&gbps, 3),
            spread(&loss, 2)
        );
    }
}

fn spread(v: &[f64], prec: usize) -> String {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    format!(
        "{:.prec$} [{:.prec$}-{:.prec$}]",
        s[s.len() / 2],
        s[0],
        s[s.len() - 1]
    )
}

fn udp() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    configure_udp_socket_buffers(
        &s,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
    );
    s
}

fn run(variant: &str, secs: u64, workers: usize) -> Run {
    let dir = std::sync::Arc::new(InMemoryDirectory::new(1024, 64));
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            intra_region_key: Some(KEY),
            tunnel_rx_batch: variant
                .split(['m', 't', 'u'])
                .next()
                .unwrap()
                .parse()
                .expect("batch"),
            tunnel_tx_mmsg: variant.contains('m'),
            tunnel_verify_unlocked: variant.contains('u'),
            tunnel_rx_threads: variant
                .split('t')
                .nth(1)
                .map_or(1, |t| t.parse().expect("threads")),
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    let peer = udp();
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("peer timeout");
    let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let edge = EdgeUdpNode::spawn(router, lo, lo, lo, Some(peer.local_addr().unwrap()))
        .expect("spawn EdgeUdpNode");
    let inner = build_ipv4_udp_packet(
        Ipv4Addr::new(198, 51, 100, 11),
        Ipv4Addr::new(203, 0, 113, 51),
        1024,
        4000,
        &[0xA5; PAYLOAD],
    );
    let hdr = TunnelHeader::data(
        JobId::new(1, 202),
        201,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::NONE,
        0,
    );
    let mut frame = Vec::new();
    encode_intra_region_frame_into(&hdr, &inner, Some(&KEY), &mut frame).expect("encode");
    let dst = edge.tunnel_addr();
    let errs_before = udp_rcvbuf_errors();

    let done = AtomicBool::new(false);
    let end = Instant::now() + Duration::from_secs(secs);
    let (sent, (received, span)) = thread::scope(|s| {
        let rx = s.spawn(|| {
            let mut buf = [0u8; 2048];
            let (mut n, mut first, mut last) = (0u64, None, Instant::now());
            loop {
                match peer.recv(&mut buf) {
                    Ok(m) if m == inner.len() => {
                        last = Instant::now();
                        first.get_or_insert(last);
                        n += 1;
                    }
                    Ok(_) => {}
                    Err(_) if done.load(Ordering::Acquire) => break,
                    Err(_) => {}
                }
            }
            (n, first.map_or(Duration::ZERO, |f| last - f))
        });
        let blasters: Vec<_> = (0..workers)
            .map(|_| {
                let tx = udp();
                let frame = &frame;
                s.spawn(move || {
                    let mut sent = 0u64;
                    while Instant::now() < end {
                        for _ in 0..64 {
                            if tx.send_to(frame, dst).is_ok() {
                                sent += 1;
                            }
                        }
                    }
                    sent
                })
            })
            .collect();
        let sent: u64 = blasters.into_iter().map(|h| h.join().unwrap()).sum();
        done.store(true, Ordering::Release);
        (sent, rx.join().unwrap())
    });
    let rcvbuf_errors = udp_rcvbuf_errors()
        .zip(errs_before)
        .map(|(a, b)| a.saturating_sub(b));
    drop(edge);
    Run {
        sent,
        received,
        span,
        rcvbuf_errors,
    }
}

/// Host-wide `Udp: RcvbufErrors` from `/proc/net/snmp` (Linux only; other processes count too).
fn udp_rcvbuf_errors() -> Option<u64> {
    let snmp = std::fs::read_to_string("/proc/net/snmp").ok()?;
    let mut udp = snmp.lines().filter(|l| l.starts_with("Udp: "));
    let names = udp.next()?.split_whitespace();
    let values = udp.next()?.split_whitespace();
    names
        .zip(values)
        .find(|(n, _)| *n == "RcvbufErrors")
        .and_then(|(_, v)| v.parse().ok())
}
