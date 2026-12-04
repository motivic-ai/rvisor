//! Reproducible performance and indexing-decision benchmarks for `rvisor-lease`.
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-lease --bench lease
//! cargo bench -p rvisor-lease --bench lease -- bench_1_uncontended_cycle_tps_and_latency
//! ```

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hint::black_box;
use std::time::{Duration, Instant};

use rvisor_lease::{
    AcquireOutcome, FencingToken, LeaseCommand, LeaseConfig, LeaseEngine, LeaseEvent, LeaseMode,
    decode_command, decode_snapshot, encode_command, encode_snapshot,
};

fn scale(release_n: usize, debug_n: usize) -> usize {
    if cfg!(debug_assertions) {
        debug_n
    } else {
        release_n
    }
}

fn ops_per_sec(ops: usize, dur: Duration) -> f64 {
    (ops as f64) / dur.as_secs_f64()
}

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn make_resources(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("tenant-01/lock-{i:06}")).collect()
}

// ---------------------------------------------------------------------------
// Reference baseline engines for in-run indexing comparison (Benchmark 4)
// ---------------------------------------------------------------------------

struct RefLease {
    token: u64,
    expires_at_ms: u64,
}

struct RefResourceBTree {
    last_token: u64,
    last_holder: String,
    active: BTreeMap<String, RefLease>,
}

/// Baseline A: pure `BTreeMap` for resource + holder lookup and eager `BTreeSet` expiry index.
struct BTreeBaselineEngine {
    resources: BTreeMap<String, RefResourceBTree>,
    expiries: BTreeSet<(u64, String, String)>,
}

impl BTreeBaselineEngine {
    fn new() -> Self {
        Self {
            resources: BTreeMap::new(),
            expiries: BTreeSet::new(),
        }
    }

    fn acquire(&mut self, resource: &str, holder: &str, ttl_ms: u64, now_ms: u64) -> u64 {
        let res = if let Some(r) = self.resources.get_mut(resource) {
            r
        } else {
            self.resources.insert(
                resource.to_owned(),
                RefResourceBTree {
                    last_token: 0,
                    last_holder: String::new(),
                    active: BTreeMap::new(),
                },
            );
            self.resources.get_mut(resource).expect("inserted")
        };
        res.last_token += 1;
        let tok = res.last_token;
        res.last_holder.clear();
        res.last_holder.push_str(holder);
        let exp = now_ms.saturating_add(ttl_ms);
        res.active.insert(
            holder.to_owned(),
            RefLease {
                token: tok,
                expires_at_ms: exp,
            },
        );
        self.expiries
            .insert((exp, resource.to_owned(), holder.to_owned()));
        tok
    }

    fn check(&self, resource: &str, holder: &str, token: u64, now_ms: u64) -> bool {
        self.resources
            .get(resource)
            .and_then(|r| r.active.get(holder))
            .is_some_and(|l| l.token == token && now_ms < l.expires_at_ms)
    }

    fn renew(
        &mut self,
        resource: &str,
        holder: &str,
        token: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> bool {
        let Some(res) = self.resources.get_mut(resource) else {
            return false;
        };
        let Some(lease) = res.active.get_mut(holder) else {
            return false;
        };
        if lease.token != token || now_ms >= lease.expires_at_ms {
            return false;
        }
        let old_exp = lease.expires_at_ms;
        let new_exp = now_ms.saturating_add(ttl_ms);
        lease.expires_at_ms = new_exp;
        self.expiries
            .remove(&(old_exp, resource.to_owned(), holder.to_owned()));
        self.expiries
            .insert((new_exp, resource.to_owned(), holder.to_owned()));
        true
    }

    fn release(&mut self, resource: &str, holder: &str, token: u64) -> bool {
        let Some(res) = self.resources.get_mut(resource) else {
            return false;
        };
        if res.active.get(holder).is_none_or(|l| l.token != token) {
            return false;
        }
        let lease = res.active.remove(holder).expect("present");
        self.expiries
            .remove(&(lease.expires_at_ms, resource.to_owned(), holder.to_owned()));
        true
    }

    fn tick(&mut self, now_ms: u64) -> usize {
        let mut count = 0usize;
        while let Some((exp, _, _)) = self.expiries.first() {
            if *exp > now_ms {
                break;
            }
            let (_, res_name, holder) = self.expiries.pop_first().expect("non-empty");
            if let Some(res) = self.resources.get_mut(&res_name)
                && res.active.remove(&holder).is_some()
            {
                count += 1;
            }
        }
        count
    }
}

struct RefResourceHash {
    last_token: u64,
    last_holder: String,
    active: HashMap<String, RefLease>,
}

/// Baseline B: std `HashMap` (SipHash-1-3) for resource + holder lookup and eager `BTreeSet` expiry index.
struct StdHashBTreeSetEngine {
    resources: HashMap<String, RefResourceHash>,
    expiries: BTreeSet<(u64, String, String)>,
}

impl StdHashBTreeSetEngine {
    fn new() -> Self {
        Self {
            resources: HashMap::new(),
            expiries: BTreeSet::new(),
        }
    }

    fn acquire(&mut self, resource: &str, holder: &str, ttl_ms: u64, now_ms: u64) -> u64 {
        let res = if let Some(r) = self.resources.get_mut(resource) {
            r
        } else {
            self.resources.insert(
                resource.to_owned(),
                RefResourceHash {
                    last_token: 0,
                    last_holder: String::new(),
                    active: HashMap::new(),
                },
            );
            self.resources.get_mut(resource).expect("inserted")
        };
        res.last_token += 1;
        let tok = res.last_token;
        res.last_holder.clear();
        res.last_holder.push_str(holder);
        let exp = now_ms.saturating_add(ttl_ms);
        res.active.insert(
            holder.to_owned(),
            RefLease {
                token: tok,
                expires_at_ms: exp,
            },
        );
        self.expiries
            .insert((exp, resource.to_owned(), holder.to_owned()));
        tok
    }

    fn check(&self, resource: &str, holder: &str, token: u64, now_ms: u64) -> bool {
        self.resources
            .get(resource)
            .and_then(|r| r.active.get(holder))
            .is_some_and(|l| l.token == token && now_ms < l.expires_at_ms)
    }

    fn renew(
        &mut self,
        resource: &str,
        holder: &str,
        token: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> bool {
        let Some(res) = self.resources.get_mut(resource) else {
            return false;
        };
        let Some(lease) = res.active.get_mut(holder) else {
            return false;
        };
        if lease.token != token || now_ms >= lease.expires_at_ms {
            return false;
        }
        let old_exp = lease.expires_at_ms;
        let new_exp = now_ms.saturating_add(ttl_ms);
        lease.expires_at_ms = new_exp;
        self.expiries
            .remove(&(old_exp, resource.to_owned(), holder.to_owned()));
        self.expiries
            .insert((new_exp, resource.to_owned(), holder.to_owned()));
        true
    }

    fn release(&mut self, resource: &str, holder: &str, token: u64) -> bool {
        let Some(res) = self.resources.get_mut(resource) else {
            return false;
        };
        if res.active.get(holder).is_none_or(|l| l.token != token) {
            return false;
        }
        let lease = res.active.remove(holder).expect("present");
        self.expiries
            .remove(&(lease.expires_at_ms, resource.to_owned(), holder.to_owned()));
        true
    }

    fn tick(&mut self, now_ms: u64) -> usize {
        let mut count = 0usize;
        while let Some((exp, _, _)) = self.expiries.first() {
            if *exp > now_ms {
                break;
            }
            let (_, res_name, holder) = self.expiries.pop_first().expect("non-empty");
            if let Some(res) = self.resources.get_mut(&res_name)
                && res.active.remove(&holder).is_some()
            {
                count += 1;
            }
        }
        count
    }
}

// ---------------------------------------------------------------------------
// 1. Uncontended acquire + check + renew + release across 1, 100, 10,000 resources
// ---------------------------------------------------------------------------

fn bench_1_uncontended_cycle_tps_and_latency() {
    let rounds = scale(3, 1);
    let cycles = scale(200_000, 2_000);
    let lat_samples = scale(20_000, 500);

    println!("\n=== 1. UNCONTENDED CYCLE: acquire + check + renew + release (LeaseEngine) ===");
    println!(
        "{:>10} | {:>14} | {:>14} | {:>9} | {:>9} | {:>9}",
        "resources", "cycles/sec", "ops/sec (4x)", "p50 (ns)", "p95 (ns)", "p99 (ns)"
    );

    for &n_res in &[1usize, 100, 10_000] {
        let resources = make_resources(n_res);
        let holder = "sandbox-0001";
        let mut tps_runs = Vec::with_capacity(rounds);
        let mut p50s = Vec::with_capacity(rounds);
        let mut p95s = Vec::with_capacity(rounds);
        let mut p99s = Vec::with_capacity(rounds);

        for _ in 0..rounds {
            let mut eng = LeaseEngine::new(LeaseConfig::default());
            // Warm up resource entries.
            for r in &resources {
                if let AcquireOutcome::Granted(g) = eng
                    .acquire(r, holder, LeaseMode::Exclusive, 30_000, 1_000)
                    .unwrap()
                {
                    eng.release(r, holder, g.fencing_token, 1_000).unwrap();
                }
            }

            // Throughput run (tight loop without per-iter timer overhead).
            let mut now = 2_000u64;
            let t0 = Instant::now();
            for i in 0..cycles {
                let r = &resources[i % n_res];
                now += 1;
                let AcquireOutcome::Granted(g) = eng
                    .acquire(r, holder, LeaseMode::Exclusive, 30_000, now)
                    .unwrap()
                else {
                    unreachable!();
                };
                let ck = eng.check(r, holder, g.fencing_token, now).unwrap();
                let rn = eng.renew(r, holder, g.fencing_token, 30_000, now).unwrap();
                let rel = eng.release(r, holder, g.fencing_token, now).unwrap();
                black_box((ck, rn, rel));
            }
            let elapsed = t0.elapsed();
            tps_runs.push(ops_per_sec(cycles, elapsed));

            // Per-cycle latency percentiles.
            let mut latencies = Vec::with_capacity(lat_samples);
            for i in 0..lat_samples {
                let r = &resources[i % n_res];
                now += 1;
                let s0 = Instant::now();
                let AcquireOutcome::Granted(g) = eng
                    .acquire(r, holder, LeaseMode::Exclusive, 30_000, now)
                    .unwrap()
                else {
                    unreachable!();
                };
                let ck = eng.check(r, holder, g.fencing_token, now).unwrap();
                let rn = eng.renew(r, holder, g.fencing_token, 30_000, now).unwrap();
                let rel = eng.release(r, holder, g.fencing_token, now).unwrap();
                black_box((ck, rn, rel));
                latencies.push(s0.elapsed().as_nanos() as u64);
            }
            latencies.sort_unstable();
            p50s.push(percentile_ns(&latencies, 0.50));
            p95s.push(percentile_ns(&latencies, 0.95));
            p99s.push(percentile_ns(&latencies, 0.99));
        }

        tps_runs.sort_by(|a, b| a.total_cmp(b));
        p50s.sort_unstable();
        p95s.sort_unstable();
        p99s.sort_unstable();
        let med_tps = tps_runs[rounds / 2];
        let min_tps = tps_runs[0];
        let max_tps = tps_runs[rounds - 1];
        println!(
            "{:>10} | {:>11.2} M/s | {:>11.2} M/s | {:>6} ns | {:>6} ns | {:>6} ns  (spread: {:.2}..{:.2} M/s)",
            n_res,
            med_tps / 1e6,
            (med_tps * 4.0) / 1e6,
            p50s[rounds / 2],
            p95s[rounds / 2],
            p99s[rounds / 2],
            min_tps / 1e6,
            max_tps / 1e6,
        );
    }
}

// ---------------------------------------------------------------------------
// 2. RLock nested acquire/release + RWLock 16 concurrent readers
// ---------------------------------------------------------------------------

fn bench_2_rlock_nested_and_rwlock_shared_readers() {
    let rounds = scale(3, 1);
    let rlock_cycles = scale(100_000, 1_000);
    let depth = 8usize;
    let rw_cycles = scale(25_000, 500);
    let n_readers = 16usize;

    println!("\n=== 2. RLOCK NESTED (depth=8) & RWLOCK SHARED-READ (16 concurrent readers) ===");

    // 2a. RLock depth=8 acquire+release cycles
    let mut rlock_ops_runs = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let mut eng = LeaseEngine::new(LeaseConfig::default());
        let mut now = 1_000u64;
        let t0 = Instant::now();
        for _ in 0..rlock_cycles {
            now += 1;
            let mut token = FencingToken::ZERO;
            for _ in 0..depth {
                let AcquireOutcome::Granted(g) = eng
                    .acquire("rlock-hot", "holder-a", LeaseMode::Reentrant, 30_000, now)
                    .unwrap()
                else {
                    unreachable!();
                };
                token = g.fencing_token;
            }
            for _ in 0..depth {
                let out = eng.release("rlock-hot", "holder-a", token, now).unwrap();
                black_box(out);
            }
        }
        let elapsed = t0.elapsed();
        rlock_ops_runs.push(ops_per_sec(rlock_cycles * depth * 2, elapsed));
    }
    rlock_ops_runs.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  RLock nested (depth={depth}):       {:.2} M ops/sec (median of {rounds}; spread {:.2}..{:.2} M/s)",
        rlock_ops_runs[rounds / 2] / 1e6,
        rlock_ops_runs[0] / 1e6,
        rlock_ops_runs[rounds - 1] / 1e6,
    );

    // 2b. RWLock 16 concurrent readers: all 16 acquire Shared, all 16 check + renew, all 16 release
    let readers: Vec<String> = (0..n_readers).map(|i| format!("reader-{i:02}")).collect();
    let mut rw_ops_runs = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let mut eng = LeaseEngine::new(LeaseConfig::default());
        let mut tokens = [FencingToken::ZERO; 16];
        let mut now = 1_000u64;
        let t0 = Instant::now();
        for _ in 0..rw_cycles {
            now += 1;
            for (idx, r) in readers.iter().enumerate() {
                let AcquireOutcome::Granted(g) = eng
                    .acquire("rw-hot", r, LeaseMode::Shared, 30_000, now)
                    .unwrap()
                else {
                    unreachable!();
                };
                tokens[idx] = g.fencing_token;
            }
            for (idx, r) in readers.iter().enumerate() {
                let ck = eng.check("rw-hot", r, tokens[idx], now).unwrap();
                let rn = eng.renew("rw-hot", r, tokens[idx], 30_000, now).unwrap();
                black_box((ck, rn));
            }
            for (idx, r) in readers.iter().enumerate() {
                let rel = eng.release("rw-hot", r, tokens[idx], now).unwrap();
                black_box(rel);
            }
        }
        let elapsed = t0.elapsed();
        // 4 operations per reader (acquire + check + renew + release)
        rw_ops_runs.push(ops_per_sec(rw_cycles * n_readers * 4, elapsed));
    }
    rw_ops_runs.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  RWLock 16 concurrent readers:  {:.2} M ops/sec (median of {rounds}; spread {:.2}..{:.2} M/s)",
        rw_ops_runs[rounds / 2] / 1e6,
        rw_ops_runs[0] / 1e6,
        rw_ops_runs[rounds - 1] / 1e6,
    );
}

// ---------------------------------------------------------------------------
// 3. Codec + apply WAL round-trip & 10,000-lease snapshot encode/decode
// ---------------------------------------------------------------------------

fn bench_3_codec_wal_apply_and_snapshot_10k() {
    let rounds = scale(3, 1);
    let wal_cycles = scale(100_000, 1_000);
    let snap_leases = scale(10_000, 500);

    println!("\n=== 3. CODEC (encode+decode+apply) & SNAPSHOT AT {snap_leases} ACTIVE LEASES ===");

    // 3a. Full WAL command round-trip: encode_command -> decode_command -> apply
    //     for acquire + renew + release (3 WAL commands per cycle).
    let mut wal_cmd_tps = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let mut eng = LeaseEngine::new(LeaseConfig::default());
        let t0 = Instant::now();
        for step in 0..wal_cycles {
            let now = 1_001u64 + step as u64;
            let acq_cmd = LeaseCommand::Acquire {
                resource: "tenant-01/wal-lock".into(),
                holder: "sandbox-01".into(),
                mode: LeaseMode::Exclusive,
                ttl_ms: 30_000,
                now_ms: now,
            };
            let acq_bytes = encode_command(&acq_cmd).unwrap();
            let LeaseEvent::Acquire(Ok(AcquireOutcome::Granted(g))) =
                eng.apply(decode_command(&acq_bytes).unwrap())
            else {
                unreachable!();
            };

            let rn_cmd = LeaseCommand::Renew {
                resource: "tenant-01/wal-lock".into(),
                holder: "sandbox-01".into(),
                fencing_token: g.fencing_token,
                ttl_ms: 30_000,
                now_ms: now,
            };
            let rn_bytes = encode_command(&rn_cmd).unwrap();
            let ev_rn = eng.apply(decode_command(&rn_bytes).unwrap());

            let rel_cmd = LeaseCommand::Release {
                resource: "tenant-01/wal-lock".into(),
                holder: "sandbox-01".into(),
                fencing_token: g.fencing_token,
                now_ms: now,
            };
            let rel_bytes = encode_command(&rel_cmd).unwrap();
            let ev_rel = eng.apply(decode_command(&rel_bytes).unwrap());
            black_box((ev_rn, ev_rel));
        }
        let elapsed = t0.elapsed();
        wal_cmd_tps.push(ops_per_sec(wal_cycles * 3, elapsed));
    }
    wal_cmd_tps.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  WAL encode+decode+apply:       {:.2} M cmds/sec (median of {rounds}; spread {:.2}..{:.2} M/s)",
        wal_cmd_tps[rounds / 2] / 1e6,
        wal_cmd_tps[0] / 1e6,
        wal_cmd_tps[rounds - 1] / 1e6,
    );

    // 3b. Snapshot encode & decode at 10,000 active leases (with mixed recalls & pauses).
    let mut eng = LeaseEngine::new(LeaseConfig::default());
    for i in 0..snap_leases {
        let res = format!("tenant-01/lock-{i:06}");
        let holder = format!("sandbox-{:05}", i % 2_000);
        eng.acquire(
            &res,
            &holder,
            LeaseMode::Exclusive,
            60_000 + (i as u64),
            1_000,
        )
        .unwrap();
        if i % 10 == 0 {
            let _ = eng.request_recall(&res, 1, 1_500);
        }
    }
    for j in 0..200 {
        eng.announce_pause(&format!("sandbox-{j:05}"), 90_000, 1_500);
    }

    let mut enc_us = Vec::with_capacity(rounds);
    let mut dec_us = Vec::with_capacity(rounds);
    let mut snap_len = 0usize;

    for _ in 0..rounds {
        let t0 = Instant::now();
        let bytes = encode_snapshot(&eng).unwrap();
        let d_enc = t0.elapsed();
        snap_len = bytes.len();

        let t1 = Instant::now();
        let restored = decode_snapshot(&bytes).unwrap();
        let d_dec = t1.elapsed();
        assert_eq!(restored.active_lease_count(), snap_leases);
        black_box(restored);

        enc_us.push(d_enc.as_secs_f64() * 1_000.0);
        dec_us.push(d_dec.as_secs_f64() * 1_000.0);
    }
    enc_us.sort_by(|a, b| a.total_cmp(b));
    dec_us.sort_by(|a, b| a.total_cmp(b));
    println!(
        "  Snapshot ({snap_leases} leases, {:.1} KiB): encode = {:.2} ms ({:.2}..{:.2} ms), decode = {:.2} ms ({:.2}..{:.2} ms)",
        snap_len as f64 / 1024.0,
        enc_us[rounds / 2],
        enc_us[0],
        enc_us[rounds - 1],
        dec_us[rounds / 2],
        dec_us[0],
        dec_us[rounds - 1],
    );
}

// ---------------------------------------------------------------------------
// 4. Same-run Indexing Design Comparison:
//    LeaseEngine (FastMap + Single/Multi + Lazy BinaryHeap)
//      vs StdHashMap (SipHash) + Eager BTreeSet
//      vs BTreeMap + Eager BTreeSet
// ---------------------------------------------------------------------------

fn bench_4_indexing_comparison_fastmap_heap_vs_stdhash_vs_btreemap() {
    let rounds = scale(3, 1);
    let cycles = scale(150_000, 1_500);
    let tick_leases = scale(10_000, 500);

    println!("\n=== 4. INDEXING COMPARISON (same run, median of {rounds} rounds) ===");
    println!(
        "{:>10} | {:>21} | {:>21} | {:>21} | {:>13}",
        "resources",
        "FastMap+Heap (cyc/s)",
        "StdHash+BT (cyc/s)",
        "BTreeMap+BT (cyc/s)",
        "vs BT / StdH"
    );

    for &n_res in &[1usize, 100, 10_000] {
        let resources = make_resources(n_res);
        let holder = "sandbox-0001";

        let mut fast_tps = Vec::with_capacity(rounds);
        let mut std_tps = Vec::with_capacity(rounds);
        let mut btree_tps = Vec::with_capacity(rounds);

        for _ in 0..rounds {
            // 1) Production LeaseEngine (FastMap + Single/Multi + Lazy BinaryHeap)
            {
                let mut eng = LeaseEngine::new(LeaseConfig::default());
                for r in &resources {
                    if let AcquireOutcome::Granted(g) = eng
                        .acquire(r, holder, LeaseMode::Exclusive, 30_000, 1_000)
                        .unwrap()
                    {
                        eng.release(r, holder, g.fencing_token, 1_000).unwrap();
                    }
                }
                let mut now = 2_000u64;
                let t0 = Instant::now();
                for i in 0..cycles {
                    let r = &resources[i % n_res];
                    now += 1;
                    let AcquireOutcome::Granted(g) = eng
                        .acquire(r, holder, LeaseMode::Exclusive, 30_000, now)
                        .unwrap()
                    else {
                        unreachable!();
                    };
                    let ck = eng.check(r, holder, g.fencing_token, now).unwrap();
                    let rn = eng.renew(r, holder, g.fencing_token, 30_000, now).unwrap();
                    let rel = eng.release(r, holder, g.fencing_token, now).unwrap();
                    black_box((ck, rn, rel));
                }
                fast_tps.push(ops_per_sec(cycles, t0.elapsed()));
            }

            // 2) StdHashMap (SipHash) + Eager BTreeSet
            {
                let mut eng = StdHashBTreeSetEngine::new();
                for r in &resources {
                    let tok = eng.acquire(r, holder, 30_000, 1_000);
                    eng.release(r, holder, tok);
                }
                let mut now = 2_000u64;
                let t0 = Instant::now();
                for i in 0..cycles {
                    let r = &resources[i % n_res];
                    now += 1;
                    let tok = eng.acquire(r, holder, 30_000, now);
                    let ck = eng.check(r, holder, tok, now);
                    let rn = eng.renew(r, holder, tok, 30_000, now);
                    let rel = eng.release(r, holder, tok);
                    black_box((ck, rn, rel));
                }
                std_tps.push(ops_per_sec(cycles, t0.elapsed()));
            }

            // 3) BTreeMap + Eager BTreeSet
            {
                let mut eng = BTreeBaselineEngine::new();
                for r in &resources {
                    let tok = eng.acquire(r, holder, 30_000, 1_000);
                    eng.release(r, holder, tok);
                }
                let mut now = 2_000u64;
                let t0 = Instant::now();
                for i in 0..cycles {
                    let r = &resources[i % n_res];
                    now += 1;
                    let tok = eng.acquire(r, holder, 30_000, now);
                    let ck = eng.check(r, holder, tok, now);
                    let rn = eng.renew(r, holder, tok, 30_000, now);
                    let rel = eng.release(r, holder, tok);
                    black_box((ck, rn, rel));
                }
                btree_tps.push(ops_per_sec(cycles, t0.elapsed()));
            }
        }

        fast_tps.sort_by(|a, b| a.total_cmp(b));
        std_tps.sort_by(|a, b| a.total_cmp(b));
        btree_tps.sort_by(|a, b| a.total_cmp(b));
        let f = fast_tps[rounds / 2];
        let s = std_tps[rounds / 2];
        let b = btree_tps[rounds / 2];
        println!(
            "{:>10} | {:>5.2} ({:.2}..{:.2}) M | {:>5.2} ({:.2}..{:.2}) M | {:>5.2} ({:.2}..{:.2}) M | {:>5.2}x / {:>4.2}x",
            n_res,
            f / 1e6,
            fast_tps[0] / 1e6,
            fast_tps[rounds - 1] / 1e6,
            s / 1e6,
            std_tps[0] / 1e6,
            std_tps[rounds - 1] / 1e6,
            b / 1e6,
            btree_tps[0] / 1e6,
            btree_tps[rounds - 1] / 1e6,
            f / b,
            f / s,
        );
    }

    // Also compare bulk tick() reaping of 10,000 expired leases.
    let res_tick = make_resources(tick_leases);
    let mut fast_tick_ms = Vec::with_capacity(rounds);
    let mut std_tick_ms = Vec::with_capacity(rounds);
    let mut btree_tick_ms = Vec::with_capacity(rounds);

    for _ in 0..rounds {
        {
            let mut eng = LeaseEngine::new(LeaseConfig::default());
            for (i, r) in res_tick.iter().enumerate() {
                eng.acquire(r, "holder-0", LeaseMode::Exclusive, 1_000 + (i as u64), 0)
                    .unwrap();
            }
            let t0 = Instant::now();
            let rev = eng.tick(100_000);
            fast_tick_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(rev.len(), tick_leases);
        }
        {
            let mut eng = StdHashBTreeSetEngine::new();
            for (i, r) in res_tick.iter().enumerate() {
                eng.acquire(r, "holder-0", 1_000 + (i as u64), 0);
            }
            let t0 = Instant::now();
            let rev = eng.tick(100_000);
            std_tick_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(rev, tick_leases);
        }
        {
            let mut eng = BTreeBaselineEngine::new();
            for (i, r) in res_tick.iter().enumerate() {
                eng.acquire(r, "holder-0", 1_000 + (i as u64), 0);
            }
            let t0 = Instant::now();
            let rev = eng.tick(100_000);
            btree_tick_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(rev, tick_leases);
        }
    }
    fast_tick_ms.sort_by(|a, b| a.total_cmp(b));
    std_tick_ms.sort_by(|a, b| a.total_cmp(b));
    btree_tick_ms.sort_by(|a, b| a.total_cmp(b));
    println!(
        "\n  Bulk tick() reap ({tick_leases} leases):\n    FastMap+Heap     = {:.2} ms (spread {:.2}..{:.2} ms)\n    StdHash+BTreeSet = {:.2} ms (spread {:.2}..{:.2} ms)\n    BTreeMap+BTreeSet= {:.2} ms (spread {:.2}..{:.2} ms)",
        fast_tick_ms[rounds / 2],
        fast_tick_ms[0],
        fast_tick_ms[rounds - 1],
        std_tick_ms[rounds / 2],
        std_tick_ms[0],
        std_tick_ms[rounds - 1],
        btree_tick_ms[rounds / 2],
        btree_tick_ms[0],
        btree_tick_ms[rounds - 1],
    );
}

fn main() {
    let cases: &[(&str, fn())] = &[
        (
            "bench_1_uncontended_cycle_tps_and_latency",
            bench_1_uncontended_cycle_tps_and_latency,
        ),
        (
            "bench_2_rlock_nested_and_rwlock_shared_readers",
            bench_2_rlock_nested_and_rwlock_shared_readers,
        ),
        (
            "bench_3_codec_wal_apply_and_snapshot_10k",
            bench_3_codec_wal_apply_and_snapshot_10k,
        ),
        (
            "bench_4_indexing_comparison_fastmap_heap_vs_stdhash_vs_btreemap",
            bench_4_indexing_comparison_fastmap_heap_vs_stdhash_vs_btreemap,
        ),
    ];

    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();

    let mut ran = 0usize;
    for &(name, func) in cases {
        if filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())) {
            func();
            ran += 1;
        }
    }
    if ran == 0 {
        let valid: Vec<&str> = cases.iter().map(|(n, _)| *n).collect();
        eprintln!(
            "no rvisor-lease bench matched filters {:?}\nvalid cases: {}",
            filters,
            valid.join(", ")
        );
        std::process::exit(1);
    }
}
