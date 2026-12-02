#![forbid(unsafe_code)]

//! Same-run rotated 3-trial benchmark comparing 3-node `rvisor-infra-data` Raft
//! Plaintext vs Full mTLS 1.3 (client + Raft peer transport).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-data --bench raft_peer_mtls
//! ```

#[allow(dead_code)]
#[path = "../tests/support/raft_peer_mtls.rs"]
mod harness;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use harness::{ClusterMode, DataRaftCluster};
use rvisor_infra_data::{CreateOrOpenReq, ObjectKind};
use rvisor_infra_log::raft::{NodeId, WalDurability};

const BENCH_TRIALS: usize = 3;
const BENCH_WARMUP: Duration = Duration::from_millis(200);
const BENCH_MEASURE: Duration = Duration::from_secs(1);

struct BenchSample {
    rate: f64,
    p50_us: f64,
    p99_us: f64,
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_ns.len() - 1) as f64 * pct).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

fn median(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

fn min_max(vals: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in vals {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

fn bench_dict_put(cluster: &DataRaftCluster, leader_id: NodeId, clients: usize) -> BenchSample {
    let mut setup = cluster.connect(leader_id);
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-put"))
        .expect("create dict");
    drop(setup);

    let barrier = Arc::new(Barrier::new(clients));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(clients);
    let val = vec![b'p'; 64];

    for tid in 0..clients {
        let mut cli = cluster.connect(leader_id);
        let b = Arc::clone(&barrier);
        let s = Arc::clone(&stop);
        let v = val.clone();
        let dict_id = dict.object_id;
        handles.push(thread::spawn(move || {
            let key = format!("k-{tid:02}");
            let mut lats = Vec::with_capacity(32_768);
            b.wait();
            let warmup_end = Instant::now() + BENCH_WARMUP;
            while Instant::now() < warmup_end {
                cli.dict_put(dict_id, &[(key.as_str(), v.as_slice())], false)
                    .expect("warmup dict_put");
            }
            b.wait();
            let start = Instant::now();
            while !s.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                cli.dict_put(dict_id, &[(key.as_str(), v.as_slice())], false)
                    .expect("measure dict_put");
                lats.push(t0.elapsed().as_nanos() as u64);
                if start.elapsed() >= BENCH_MEASURE {
                    s.store(true, Ordering::Relaxed);
                }
            }
            (start.elapsed(), lats)
        }));
    }

    let mut all_lats = Vec::new();
    let mut max_dur = Duration::ZERO;
    for h in handles {
        let (dur, mut lats) = h.join().expect("worker panicked");
        if dur > max_dur {
            max_dur = dur;
        }
        all_lats.append(&mut lats);
    }
    all_lats.sort_unstable();
    let rate = all_lats.len() as f64 / max_dur.as_secs_f64();
    BenchSample {
        rate,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn bench_dict_get(cluster: &DataRaftCluster, leader_id: NodeId, clients: usize) -> BenchSample {
    let mut setup = cluster.connect(leader_id);
    let dict = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-get"))
        .expect("create dict");
    let val = vec![b'g'; 64];
    for i in 0..clients {
        let k = format!("g-{i:02}");
        setup
            .dict_put(dict.object_id, &[(k.as_str(), val.as_slice())], false)
            .expect("seed dict_get");
    }
    drop(setup);

    let barrier = Arc::new(Barrier::new(clients));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(clients);

    for tid in 0..clients {
        let mut cli = cluster.connect(leader_id);
        let b = Arc::clone(&barrier);
        let s = Arc::clone(&stop);
        let dict_id = dict.object_id;
        handles.push(thread::spawn(move || {
            let key = format!("g-{tid:02}");
            let mut lats = Vec::with_capacity(65_536);
            b.wait();
            let warmup_end = Instant::now() + BENCH_WARMUP;
            while Instant::now() < warmup_end {
                let got = cli
                    .dict_get(dict_id, &[key.as_str()], false)
                    .expect("warmup dict_get");
                assert!(got[0].is_some());
            }
            b.wait();
            let start = Instant::now();
            while !s.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let got = cli
                    .dict_get(dict_id, &[key.as_str()], false)
                    .expect("measure dict_get");
                debug_assert!(got[0].is_some());
                lats.push(t0.elapsed().as_nanos() as u64);
                if start.elapsed() >= BENCH_MEASURE {
                    s.store(true, Ordering::Relaxed);
                }
            }
            (start.elapsed(), lats)
        }));
    }

    let mut all_lats = Vec::new();
    let mut max_dur = Duration::ZERO;
    for h in handles {
        let (dur, mut lats) = h.join().expect("worker panicked");
        if dur > max_dur {
            max_dur = dur;
        }
        all_lats.append(&mut lats);
    }
    all_lats.sort_unstable();
    let rate = all_lats.len() as f64 / max_dur.as_secs_f64();
    BenchSample {
        rate,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn bench_ring_append(
    cluster: &DataRaftCluster,
    leader_id: NodeId,
    clients: usize,
    batch: usize,
) -> BenchSample {
    let mut setup = cluster.connect(leader_id);
    let ring = setup
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "bench", "r-app"))
        .expect("create ring");
    drop(setup);

    let barrier = Arc::new(Barrier::new(clients));
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::with_capacity(clients);

    for _ in 0..clients {
        let mut cli = cluster.connect(leader_id);
        let b = Arc::clone(&barrier);
        let s = Arc::clone(&stop);
        let ring_id = ring.object_id;
        handles.push(thread::spawn(move || {
            let item = vec![b'r'; 64];
            let items: Vec<&[u8]> = vec![item.as_slice(); batch];
            let mut lats = Vec::with_capacity(16_384);
            b.wait();
            let warmup_end = Instant::now() + BENCH_WARMUP;
            while Instant::now() < warmup_end {
                cli.ring_append_batch(ring_id, &items, false)
                    .expect("warmup ring_append");
            }
            b.wait();
            let start = Instant::now();
            while !s.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                cli.ring_append_batch(ring_id, &items, false)
                    .expect("measure ring_append");
                lats.push(t0.elapsed().as_nanos() as u64);
                if start.elapsed() >= BENCH_MEASURE {
                    s.store(true, Ordering::Relaxed);
                }
            }
            (start.elapsed(), lats)
        }));
    }

    let mut all_lats = Vec::new();
    let mut max_dur = Duration::ZERO;
    for h in handles {
        let (dur, mut lats) = h.join().expect("worker panicked");
        if dur > max_dur {
            max_dur = dur;
        }
        all_lats.append(&mut lats);
    }
    all_lats.sort_unstable();
    let total_msgs = (all_lats.len() * batch) as f64;
    let rate = total_msgs / max_dur.as_secs_f64();
    BenchSample {
        rate,
        p50_us: percentile_us(&all_lats, 0.50),
        p99_us: percentile_us(&all_lats, 0.99),
    }
}

fn bench_raft_3node_plaintext_vs_full_mtls() {
    let cases: [(&str, &str); 3] = [
        ("DictPut 64B 16c P=1", "ops/s"),
        ("DictGet 64B 16c P=1 (lease)", "ops/s"),
        ("RingAppend 64B B=64 16c", "msgs/s"),
    ];

    // [case_idx][mode_idx (0=Plain, 1=FullMtls)] -> Vec<BenchSample>
    let mut plain_samples: [Vec<BenchSample>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut mtls_samples: [Vec<BenchSample>; 3] = [Vec::new(), Vec::new(), Vec::new()];

    println!(
        "\n=== 3-Node rvisor-infra-data Raft: Plaintext vs Full mTLS 1.3 (WalDurability::InMemory, lease_reads=true, {BENCH_TRIALS} rotated trials) ==="
    );

    for trial in 0..BENCH_TRIALS {
        let order = if trial % 2 == 0 {
            [ClusterMode::Plain, ClusterMode::FullMtls]
        } else {
            [ClusterMode::FullMtls, ClusterMode::Plain]
        };

        for mode in order {
            let cluster = DataRaftCluster::start(
                &format!("bench-t{trial}-{}", mode.label()),
                mode,
                WalDurability::InMemory,
            );
            let leader_id = cluster
                .wait_for_leader(Duration::from_secs(15), None)
                .expect("bench leader elected");

            let s0 = bench_dict_put(&cluster, leader_id, 16);
            let s1 = bench_dict_get(&cluster, leader_id, 16);
            let s2 = bench_ring_append(&cluster, leader_id, 16, 64);

            for (idx, s) in [s0, s1, s2].into_iter().enumerate() {
                println!(
                    "trial={} mode={:<8} case={:<28} rate={:>10.0} {:<6} p50={:>7.1}us p99={:>8.1}us",
                    trial,
                    mode.label(),
                    cases[idx].0,
                    s.rate,
                    cases[idx].1,
                    s.p50_us,
                    s.p99_us
                );
                match mode {
                    ClusterMode::Plain => plain_samples[idx].push(s),
                    ClusterMode::FullMtls => mtls_samples[idx].push(s),
                }
            }
            drop(cluster);
        }
    }

    println!("\n--- Summary (median [min-max] across {BENCH_TRIALS} rotated trials) ---");
    println!(
        "{:<28} | {:<26} | {:<26} | {:>10} | {:>14} | {:>14}",
        "Workload",
        "Plain (rate)",
        "FullMtls (rate)",
        "mTLS/Plain",
        "p50 P / M (us)",
        "p99 P / M (us)"
    );
    println!("{}", "-".repeat(122));
    for idx in 0..cases.len() {
        let p_rates: Vec<f64> = plain_samples[idx].iter().map(|s| s.rate).collect();
        let m_rates: Vec<f64> = mtls_samples[idx].iter().map(|s| s.rate).collect();
        let p_med = median(&p_rates);
        let m_med = median(&m_rates);
        let (p_lo, p_hi) = min_max(&p_rates);
        let (m_lo, m_hi) = min_max(&m_rates);
        let ratio = if p_med > 0.0 { m_med / p_med } else { 0.0 };

        let p_p50 = median(
            &plain_samples[idx]
                .iter()
                .map(|s| s.p50_us)
                .collect::<Vec<_>>(),
        );
        let m_p50 = median(
            &mtls_samples[idx]
                .iter()
                .map(|s| s.p50_us)
                .collect::<Vec<_>>(),
        );
        let p_p99 = median(
            &plain_samples[idx]
                .iter()
                .map(|s| s.p99_us)
                .collect::<Vec<_>>(),
        );
        let m_p99 = median(
            &mtls_samples[idx]
                .iter()
                .map(|s| s.p99_us)
                .collect::<Vec<_>>(),
        );

        println!(
            "{:<28} | {:>8.0} [{:>7.0}-{:>7.0}] | {:>8.0} [{:>7.0}-{:>7.0}] | {:>9.3}x | {:>6.1} / {:<6.1} | {:>6.1} / {:<6.1}",
            cases[idx].0, p_med, p_lo, p_hi, m_med, m_lo, m_hi, ratio, p_p50, m_p50, p_p99, m_p99
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    match args.as_slice() {
        [] => bench_raft_3node_plaintext_vs_full_mtls(),
        [case] if case == "bench_raft_3node_plaintext_vs_full_mtls" => {
            bench_raft_3node_plaintext_vs_full_mtls();
        }
        _ => {
            eprintln!(
                "unknown raft_peer_mtls bench argument: {}\nvalid cases: bench_raft_3node_plaintext_vs_full_mtls",
                args.join(" ")
            );
            std::process::exit(1);
        }
    }
}
