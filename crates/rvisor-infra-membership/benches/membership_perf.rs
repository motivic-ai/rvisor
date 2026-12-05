#![forbid(unsafe_code)]

//! Committed reproducible release benchmark for `rvisor-infra-membership` (M5 Package C0).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-membership --bench membership_perf
//! ```
//!
//! Measures in `--release` on real 3-node TCP Raft `rvisor-infra-membership` clusters
//! (using ephemeral `127.0.0.1:0` sockets, unique PID+counter temp dirs cleaned on drop,
//! and RAII cluster shutdown guards):
//! 1. 1-RTT worker `join` latency (`N=200`, p50/p95/p99/mean, real `"RVMB"` TCP + 3-node
//!    Raft commit, `WalDurability::InMemory` vs `WalDurability::WriteOnly` in the same run).
//! 2. Worker `RenewLease` throughput & latency (`N=500`, ops/s + p50/p95/p99/mean, real
//!    `"RVMB"` TCP + 3-node Raft commit, `InMemory` vs `WriteOnly`).
//! 3. Atomic `mark_cloud_terminated_fenced` end-to-end latency from RPC initiation to
//!    `"RVMB"` TCP `EventHub` subscriber receipt of `MembershipEvent::WorkerDeparted`
//!    (`N=100`, p50/p95/p99/mean, `InMemory` vs `WriteOnly`).
//! 4. `EventHub` multi-subscriber fan-out (`S=16` concurrent subscribers receiving `N=200`
//!    `WorkerDeparted` broadcasts, both in-process `EventHub` and end-to-end 3-node Raft
//!    + `"RVMB"` TCP fan-out, p50/p95/p99/mean delivery latency).

use std::collections::HashMap;
use std::fs;
use std::hint::black_box;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, NodeId, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    DepartureReason, EventHub, Locality, MembershipClient, MembershipConfig, MembershipEvent,
    MembershipNode, MembershipServer, MembershipStateMachine, WorkerStatus,
};
use rvisor_protocol::{HostArch, HostProbe, JoinRequest, LeaseTerm, PROTOCOL_VERSION, WorkerId};

const JOIN_WARMUP: usize = 20;
const JOIN_SAMPLES: usize = 200;

const RENEW_WARMUP: usize = 20;
const RENEW_SAMPLES: usize = 500;

const FENCED_TERM_WARMUP: usize = 10;
const FENCED_TERM_SAMPLES: usize = 100;

const FANOUT_SUBSCRIBERS: usize = 16;
const FANOUT_WARMUP: usize = 20;
const FANOUT_BROADCASTS: usize = 200;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-membership-bench-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create bench temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct BenchCluster {
    servers: HashMap<NodeId, MembershipServer>,
    nodes: HashMap<NodeId, Arc<MembershipNode>>,
    _temp_dir: TempDirGuard,
}

impl BenchCluster {
    fn start_3node(label: &str, durability: WalDurability) -> Self {
        let temp_dir = TempDirGuard::new(label);
        let cfg = MembershipConfig {
            lease_duration_ms: 300_000,
            fence_margin_ms: 5_000,
            ..MembershipConfig::default()
        };
        let ids: [NodeId; 3] = [1, 2, 3];
        let mut bounds: Vec<BoundRaftNode<MembershipStateMachine>> = Vec::with_capacity(3);
        let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
        for &id in &ids {
            let b = MembershipNode::bind_ephemeral().expect("bind ephemeral raft peer");
            addrs.push((id, b.addr));
            bounds.push(b);
        }
        let cluster_cfg = ClusterConfig::voters_only(addrs);
        let mut nodes = HashMap::new();
        let mut servers = HashMap::new();
        for (id, b) in ids.into_iter().zip(bounds) {
            let state_dir = if durability == WalDurability::InMemory {
                None
            } else {
                Some(temp_dir.path().join(format!("node-{id}")))
            };
            let raft_cfg = RaftConfig::new(id, cluster_cfg.clone(), durability, state_dir);
            let node = Arc::new(
                MembershipNode::spawn(cfg.clone(), raft_cfg, Some(b))
                    .expect("spawn membership replica"),
            );
            let server =
                MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind membership rpc");
            nodes.insert(id, node);
            servers.insert(id, server);
        }

        let cluster = Self {
            servers,
            nodes,
            _temp_dir: temp_dir,
        };
        let leader = cluster.wait_for_leader(Duration::from_secs(5));
        // Confirm leadership + current-term noop apply before timing starts.
        let _ = leader
            .list_workers(false)
            .expect("confirm leader readiness");
        cluster
    }

    fn wait_for_leader(&self, timeout: Duration) -> Arc<MembershipNode> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let candidate = self
                .nodes
                .values()
                .filter(|n| n.is_leader())
                .max_by_key(|n| n.leader_term())
                .cloned();
            if let Some(l) = candidate {
                return l;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("3-node bench cluster did not elect a leader within {timeout:?}");
    }

    fn leader(&self) -> Arc<MembershipNode> {
        self.wait_for_leader(Duration::from_secs(5))
    }

    fn rpc_addr(&self, node_id: NodeId) -> SocketAddr {
        self.servers[&node_id].local_addr()
    }
}

impl Drop for BenchCluster {
    fn drop(&mut self) {
        for srv in self.servers.values() {
            srv.shutdown();
        }
        for node in self.nodes.values() {
            node.shutdown();
        }
    }
}

fn sample_join_request(identity: &str, port: u16, idx: usize) -> JoinRequest {
    let b = (idx & 0xFF) as u8;
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.to_owned(),
        listen_addr: format!("10.20.{}.{}:{}", (idx >> 8) & 0xFF, idx & 0xFF, port),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [b; 32],
            total_memory_mib: 65_536,
            total_cpu_millis: 16_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: idx.is_multiple_of(2),
            reclaim_notice_ms: if idx.is_multiple_of(2) { 120_000 } else { 0 },
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0xAB; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    }
}

struct LatencyStats {
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    mean_us: f64,
}

fn summarize_ns(samples_ns: &mut [u64]) -> LatencyStats {
    assert!(!samples_ns.is_empty(), "cannot summarize empty sample set");
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let pct = |p: f64| -> f64 {
        let idx = (((n - 1) as f64) * p).round() as usize;
        (samples_ns[idx.min(n - 1)] as f64) / 1_000.0
    };
    let sum: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
    let mean_us = (sum as f64) / (n as f64) / 1_000.0;
    LatencyStats {
        p50_us: pct(0.50),
        p95_us: pct(0.95),
        p99_us: pct(0.99),
        mean_us,
    }
}

fn durability_label(dur: WalDurability) -> &'static str {
    match dur {
        WalDurability::InMemory => "InMemory",
        WalDurability::WriteOnly => "WriteOnly",
        WalDurability::Fdatasync => "Fdatasync",
    }
}

fn bench_one_rtt_join(durability: WalDurability) {
    let label = durability_label(durability);
    let cluster = BenchCluster::start_3node(&format!("join-{label}"), durability);
    let leader = cluster.leader();
    let addr = cluster.rpc_addr(leader.node_id());
    let mut client = MembershipClient::connect(addr).expect("connect join client");
    let locality = Locality::new("us-east-1", "us-east-1a", "vpc-bench");

    let mut prev_wid = 0u64;
    let mut prev_lt = LeaseTerm(0);
    for i in 0..JOIN_WARMUP {
        let req = sample_join_request(&format!("warm-join-{i:04}"), 20_000 + i as u16, i);
        let out = client
            .join_with_locality(req, locality.clone())
            .expect("warmup join");
        assert!(out.response.worker_id > prev_wid);
        assert!(out.response.lease_term > prev_lt);
        prev_wid = out.response.worker_id;
        prev_lt = out.response.lease_term;
    }

    let mut samples_ns = Vec::with_capacity(JOIN_SAMPLES);
    let wall_start = Instant::now();
    for i in 0..JOIN_SAMPLES {
        let req = sample_join_request(&format!("bench-join-{i:04}"), 21_000 + i as u16, i);
        let t0 = Instant::now();
        let out = client
            .join_with_locality(req, locality.clone())
            .expect("timed join");
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        assert!(out.response.worker_id > prev_wid);
        assert!(out.response.lease_term > prev_lt);
        prev_wid = out.response.worker_id;
        prev_lt = out.response.lease_term;
        black_box(out.raft_index);
        samples_ns.push(elapsed_ns);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();
    let ops_per_s = (JOIN_SAMPLES as f64) / wall_secs;
    let st = summarize_ns(&mut samples_ns);

    println!(
        "  {label:<10} (N={JOIN_SAMPLES:>3}): p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us | {:>8.1} ops/s",
        st.p50_us, st.p95_us, st.p99_us, st.mean_us, ops_per_s
    );
}

fn bench_renew_lease(durability: WalDurability) {
    let label = durability_label(durability);
    let cluster = BenchCluster::start_3node(&format!("renew-{label}"), durability);
    let leader = cluster.leader();
    let addr = cluster.rpc_addr(leader.node_id());
    let mut client = MembershipClient::connect(addr).expect("connect renew client");

    let joined = client
        .join_with_locality(
            sample_join_request("bench-renew-worker", 22_000, 1),
            Locality::new("us-east-1", "us-east-1b", "vpc-bench"),
        )
        .expect("join renew worker");
    let wid = joined.response.worker_id;
    let lt = joined.response.lease_term;

    let mut expected_seq = 0u64;
    for _ in 0..RENEW_WARMUP {
        let out = client.renew_lease(wid, lt, false, 0).expect("warmup renew");
        expected_seq += 1;
        assert_eq!(out.lease_renewal_seq, expected_seq);
    }

    let mut samples_ns = Vec::with_capacity(RENEW_SAMPLES);
    let wall_start = Instant::now();
    for _ in 0..RENEW_SAMPLES {
        let t0 = Instant::now();
        let out = client.renew_lease(wid, lt, false, 0).expect("timed renew");
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        expected_seq += 1;
        assert_eq!(out.lease_renewal_seq, expected_seq);
        black_box(out.raft_index);
        samples_ns.push(elapsed_ns);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();
    let ops_per_s = (RENEW_SAMPLES as f64) / wall_secs;
    let st = summarize_ns(&mut samples_ns);

    println!(
        "  {label:<10} (N={RENEW_SAMPLES:>3}): {:>8.1} ops/s | p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us",
        ops_per_s, st.p50_us, st.p95_us, st.p99_us, st.mean_us
    );
}

fn bench_fenced_cloud_termination_e2e(durability: WalDurability) {
    let label = durability_label(durability);
    let cluster = BenchCluster::start_3node(&format!("fenced-term-{label}"), durability);
    let leader = cluster.leader();
    let addr = cluster.rpc_addr(leader.node_id());

    let total = FENCED_TERM_WARMUP + FENCED_TERM_SAMPLES;
    let locality = Locality::new("us-west-2", "us-west-2a", "vpc-bench");
    let batch: Vec<(JoinRequest, Locality)> = (0..total)
        .map(|i| {
            (
                sample_join_request(&format!("bench-term-{i:04}"), 23_000 + i as u16, i),
                locality.clone(),
            )
        })
        .collect();
    let outcomes = leader.join_batch(batch).expect("pre-join workers");
    assert_eq!(outcomes.len(), total);

    // Connect TCP EventHub subscriber AFTER pre-joins so the stream starts completely empty.
    let sub_client = MembershipClient::connect(addr).expect("connect sub");
    let mut sub_stream = sub_client
        .subscribe_events(false)
        .expect("subscribe events");

    let (ev_tx, ev_rx) = mpsc::channel::<(WorkerId, LeaseTerm, Instant)>();
    let sub_thread = thread::spawn(move || {
        for _ in 0..total {
            match sub_stream
                .recv_timeout(Duration::from_secs(5))
                .expect("receive WorkerDeparted")
            {
                MembershipEvent::WorkerDeparted {
                    worker_id,
                    lease_term,
                    reason: DepartureReason::CloudTerminated,
                } => {
                    let received_at = Instant::now();
                    ev_tx
                        .send((worker_id, lease_term, received_at))
                        .expect("send subscriber receipt");
                }
                other => panic!("unexpected event on fenced termination stream: {other:?}"),
            }
        }
        sub_stream.close();
    });

    let mut rpc_client = MembershipClient::connect(addr).expect("connect rpc");
    let mut rpc_ns = Vec::with_capacity(FENCED_TERM_SAMPLES);
    let mut e2e_ns = Vec::with_capacity(FENCED_TERM_SAMPLES);

    for (idx, out) in outcomes.iter().enumerate() {
        let wid = out.response.worker_id;
        let lt = out.response.lease_term;
        let t0 = Instant::now();
        let rec = rpc_client
            .mark_cloud_terminated_fenced(wid, lt)
            .expect("atomic fenced cloud termination");
        let call_ns = t0.elapsed().as_nanos() as u64;
        assert_eq!(
            rec.status,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated,
            }
        );
        let (ev_wid, ev_lt, recv_at) = ev_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wait subscriber receipt");
        assert_eq!(ev_wid, wid);
        assert_eq!(ev_lt, lt);
        let total_e2e_ns = recv_at.saturating_duration_since(t0).as_nanos() as u64;

        if idx >= FENCED_TERM_WARMUP {
            rpc_ns.push(call_ns);
            e2e_ns.push(total_e2e_ns);
        }
    }

    sub_thread.join().expect("join subscriber thread");

    let e2e = summarize_ns(&mut e2e_ns);
    let rpc = summarize_ns(&mut rpc_ns);
    println!(
        "  {label:<10} e2e (N={FENCED_TERM_SAMPLES:>3}): p50={:>7.2} us | p95={:>7.2} us | p99={:>7.2} us | mean={:>7.2} us  (rpc commit p50={:>7.2} us | p99={:>7.2} us)",
        e2e.p50_us, e2e.p95_us, e2e.p99_us, e2e.mean_us, rpc.p50_us, rpc.p99_us
    );
}

fn bench_eventhub_in_process_fanout() {
    let hub = Arc::new(EventHub::new());
    let total = FANOUT_WARMUP + FANOUT_BROADCASTS;
    let start_barrier = Arc::new(Barrier::new(FANOUT_SUBSCRIBERS + 1));
    let (tx, rx) = mpsc::channel::<(WorkerId, Instant)>();

    let mut threads = Vec::with_capacity(FANOUT_SUBSCRIBERS);
    for _ in 0..FANOUT_SUBSCRIBERS {
        let sub = hub.subscribe();
        let bar = Arc::clone(&start_barrier);
        let tx_c = tx.clone();
        threads.push(thread::spawn(move || {
            bar.wait();
            for _ in 0..total {
                match sub.recv().expect("EventHub event") {
                    MembershipEvent::WorkerDeparted {
                        worker_id,
                        reason: DepartureReason::CloudTerminated,
                        ..
                    } => {
                        let received_at = Instant::now();
                        tx_c.send((worker_id, received_at))
                            .expect("send in-proc receipt");
                    }
                    other => panic!("unexpected EventHub event: {other:?}"),
                }
            }
        }));
    }
    drop(tx);
    start_barrier.wait();

    let mut per_sub_ns = Vec::with_capacity(FANOUT_BROADCASTS * FANOUT_SUBSCRIBERS);
    let mut all_subs_ns = Vec::with_capacity(FANOUT_BROADCASTS);
    let mut publish_ns = Vec::with_capacity(FANOUT_BROADCASTS);

    for i in 0..total {
        let wid = (i as u64) + 1;
        let t0 = Instant::now();
        let seq = hub.publish(MembershipEvent::WorkerDeparted {
            worker_id: wid,
            lease_term: LeaseTerm(wid),
            reason: DepartureReason::CloudTerminated,
        });
        let pub_elapsed_ns = t0.elapsed().as_nanos() as u64;
        black_box(seq);

        let mut max_ns = 0u64;
        for _ in 0..FANOUT_SUBSCRIBERS {
            let (ev_wid, recv_at) = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("wait in-proc fanout receipt");
            assert_eq!(ev_wid, wid);
            let d_ns = recv_at.saturating_duration_since(t0).as_nanos() as u64;
            max_ns = max_ns.max(d_ns);
            if i >= FANOUT_WARMUP {
                per_sub_ns.push(d_ns);
            }
        }
        if i >= FANOUT_WARMUP {
            all_subs_ns.push(max_ns);
            publish_ns.push(pub_elapsed_ns);
        }
    }

    hub.close_all();
    for h in threads {
        h.join().expect("join in-proc subscriber");
    }

    let per_sub = summarize_ns(&mut per_sub_ns);
    let all_subs = summarize_ns(&mut all_subs_ns);
    let pub_st = summarize_ns(&mut publish_ns);
    println!(
        "  in-proc EventHub (S={FANOUT_SUBSCRIBERS}, N={FANOUT_BROADCASTS}): per-sub p50={:>6.2} us | p95={:>6.2} us | p99={:>6.2} us | mean={:>6.2} us",
        per_sub.p50_us, per_sub.p95_us, per_sub.p99_us, per_sub.mean_us
    );
    println!(
        "    full-16-sub fanout: p50={:>6.2} us | p95={:>6.2} us | p99={:>6.2} us | mean={:>6.2} us  (publish() p50={:>5.2} us | p99={:>5.2} us)",
        all_subs.p50_us,
        all_subs.p95_us,
        all_subs.p99_us,
        all_subs.mean_us,
        pub_st.p50_us,
        pub_st.p99_us
    );
}

fn bench_eventhub_tcp_cluster_fanout() {
    let cluster = BenchCluster::start_3node("tcp-fanout", WalDurability::WriteOnly);
    let leader = cluster.leader();
    let addr = cluster.rpc_addr(leader.node_id());

    let total = FANOUT_WARMUP + FANOUT_BROADCASTS;
    let locality = Locality::new("eu-west-1", "eu-west-1a", "vpc-bench");
    let batch: Vec<(JoinRequest, Locality)> = (0..total)
        .map(|i| {
            (
                sample_join_request(&format!("bench-fanout-{i:04}"), 24_000 + i as u16, i),
                locality.clone(),
            )
        })
        .collect();
    let outcomes = leader.join_batch(batch).expect("pre-join fanout workers");
    assert_eq!(outcomes.len(), total);

    // Connect all 16 TCP EventHub subscribers before starting broadcasts.
    let mut streams = Vec::with_capacity(FANOUT_SUBSCRIBERS);
    for _ in 0..FANOUT_SUBSCRIBERS {
        let c = MembershipClient::connect(addr).expect("connect tcp fanout sub");
        streams.push(c.subscribe_events(false).expect("subscribe tcp fanout"));
    }
    assert_eq!(leader.subscriber_count(), FANOUT_SUBSCRIBERS);

    let start_barrier = Arc::new(Barrier::new(FANOUT_SUBSCRIBERS + 1));
    let (tx, rx) = mpsc::channel::<(WorkerId, Instant)>();
    let mut threads = Vec::with_capacity(FANOUT_SUBSCRIBERS);
    for mut stream in streams {
        let bar = Arc::clone(&start_barrier);
        let tx_c = tx.clone();
        threads.push(thread::spawn(move || {
            bar.wait();
            for _ in 0..total {
                match stream
                    .recv_timeout(Duration::from_secs(5))
                    .expect("tcp fanout WorkerDeparted")
                {
                    MembershipEvent::WorkerDeparted {
                        worker_id,
                        reason: DepartureReason::CloudTerminated,
                        ..
                    } => {
                        let received_at = Instant::now();
                        tx_c.send((worker_id, received_at))
                            .expect("send tcp fanout receipt");
                    }
                    other => panic!("unexpected TCP fanout event: {other:?}"),
                }
            }
            stream.close();
        }));
    }
    drop(tx);
    start_barrier.wait();

    let mut rpc_client = MembershipClient::connect(addr).expect("connect fanout rpc");
    let mut per_sub_ns = Vec::with_capacity(FANOUT_BROADCASTS * FANOUT_SUBSCRIBERS);
    let mut all_subs_ns = Vec::with_capacity(FANOUT_BROADCASTS);

    for (idx, out) in outcomes.iter().enumerate() {
        let wid = out.response.worker_id;
        let lt = out.response.lease_term;
        let t0 = Instant::now();
        let rec = rpc_client
            .mark_cloud_terminated_fenced(wid, lt)
            .expect("fenced term for fanout");
        assert!(rec.status.is_departed());

        let mut max_ns = 0u64;
        for _ in 0..FANOUT_SUBSCRIBERS {
            let (ev_wid, recv_at) = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("wait tcp fanout receipt");
            assert_eq!(ev_wid, wid);
            let d_ns = recv_at.saturating_duration_since(t0).as_nanos() as u64;
            max_ns = max_ns.max(d_ns);
            if idx >= FANOUT_WARMUP {
                per_sub_ns.push(d_ns);
            }
        }
        if idx >= FANOUT_WARMUP {
            all_subs_ns.push(max_ns);
        }
    }

    for h in threads {
        h.join().expect("join tcp fanout subscriber");
    }

    let per_sub = summarize_ns(&mut per_sub_ns);
    let all_subs = summarize_ns(&mut all_subs_ns);
    println!(
        "  3-node Raft+TCP  (S={FANOUT_SUBSCRIBERS}, N={FANOUT_BROADCASTS}, WriteOnly): per-sub p50={:>6.2} us | p95={:>6.2} us | p99={:>6.2} us | mean={:>6.2} us",
        per_sub.p50_us, per_sub.p95_us, per_sub.p99_us, per_sub.mean_us
    );
    println!(
        "    full-16-sub fanout: p50={:>6.2} us | p95={:>6.2} us | p99={:>6.2} us | mean={:>6.2} us",
        all_subs.p50_us, all_subs.p95_us, all_subs.p99_us, all_subs.mean_us
    );
}

fn main() {
    println!("=== rvisor-infra-membership M5 C0 release performance benchmark ===");
    println!(
        "Topology: 3-node loopback TCP Raft cluster + RVMB TCP RPC/EventHub (ephemeral 127.0.0.1:0)"
    );

    println!(
        "\n[1] 1-RTT Worker join latency (RVMB TCP + 3-node Raft commit, warmup={JOIN_WARMUP})"
    );
    bench_one_rtt_join(WalDurability::InMemory);
    bench_one_rtt_join(WalDurability::WriteOnly);

    println!(
        "\n[2] Worker RenewLease throughput & latency (RVMB TCP + 3-node Raft commit, warmup={RENEW_WARMUP})"
    );
    bench_renew_lease(WalDurability::InMemory);
    bench_renew_lease(WalDurability::WriteOnly);

    println!(
        "\n[3] Atomic mark_cloud_terminated_fenced e2e latency to TCP EventHub subscriber (warmup={FENCED_TERM_WARMUP})"
    );
    bench_fenced_cloud_termination_e2e(WalDurability::InMemory);
    bench_fenced_cloud_termination_e2e(WalDurability::WriteOnly);

    println!(
        "\n[4] EventHub multi-subscriber departure fan-out (S={FANOUT_SUBSCRIBERS} subscribers, N={FANOUT_BROADCASTS} broadcasts, warmup={FANOUT_WARMUP})"
    );
    bench_eventhub_in_process_fanout();
    bench_eventhub_tcp_cluster_fanout();
}
