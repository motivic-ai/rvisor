#![forbid(unsafe_code)]

//! Benchmark for `Opcode::DictDebit` (`0x030B`) through the real `DataServer` over loopback TCP
//! measuring single-node durable (`fdatasync`, `buffered`) and in-memory batched throughput
//! (RPCs/s, tenant-debits/s, p50/p99 latency) at batch sizes `B = 1, 16, 64` across `1` and `8`
//! concurrent clients.
//!
//! Run optimised:
//! ```sh
//! cargo bench -p rvisor-infra-data --bench quota_debit
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING, DataClient,
    DataServer, DataService, DataServiceConfig, DictDebitItem, DurabilityMode, ListenEndpoint,
    LocalWalDataLog, ObjectKind, SystemClock,
};

const NUM_TENANTS: usize = 1024;
const BATCH_SIZES: [usize; 3] = [1, 16, 64];
const CLIENT_COUNTS: [usize; 2] = [1, 8];
const DEFAULT_CELL_MS: u64 = 150;

#[derive(Copy, Clone)]
enum BenchMode {
    InMemory,
    WalBuffered,
    WalFdatasync,
}

impl BenchMode {
    const fn label(self) -> &'static str {
        match self {
            Self::InMemory => "in-memory",
            Self::WalBuffered => "wal-buffered",
            Self::WalFdatasync => "wal-fdatasync",
        }
    }

    const fn durable(self) -> bool {
        !matches!(self, Self::InMemory)
    }
}

fn percentile_us(sorted: &[u64], num: usize, den: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * num) / den;
    sorted[idx]
}

fn run_cell(mode: BenchMode, clients: usize, batch_size: usize, duration: Duration) {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-bench-quota-debit-")
        .tempdir()
        .expect("create temp dir");

    let svc = match mode {
        BenchMode::InMemory => Arc::new(DataService::in_memory()),
        BenchMode::WalBuffered => {
            let wal = Arc::new(
                LocalWalDataLog::open(dir.path(), DurabilityMode::WalBuffered)
                    .expect("open buffered WAL"),
            );
            let s = Arc::new(
                DataService::open(
                    DataServiceConfig::default(),
                    wal,
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("open DataService"),
            );
            s.start_serving().expect("start_serving");
            s
        }
        BenchMode::WalFdatasync => {
            let wal = Arc::new(
                LocalWalDataLog::open(dir.path(), DurabilityMode::WalFdatasyncGroupCommit)
                    .expect("open fdatasync WAL"),
            );
            let s = Arc::new(
                DataService::open(
                    DataServiceConfig::default(),
                    wal,
                    Arc::new(MemoryStore::new()),
                    Arc::new(SystemClock::new()),
                )
                .expect("open DataService"),
            );
            s.start_serving().expect("start_serving");
            s
        }
    };

    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind DataServer")
        .spawn();
    let addr = srv.bound_addr().clone();

    let mut seed_cli = DataClient::connect(&addr).expect("connect seed client");
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor.billing", "quotas");
    req.durable_default = mode.durable();
    let obj = seed_cli.create_or_open(&req).expect("create quotas dict");

    // Seed NUM_TENANTS accounts with generous balances so debits stay in the active fast path.
    let mut seed_items = Vec::with_capacity(NUM_TENANTS);
    for t in 0..NUM_TENANTS {
        seed_items.push(DictDebitItem {
            account_key: format!("tenant-{t:04}").into_bytes(),
            amount: -1_000_000_000,
            floor: 0,
            debit_id: 0,
            flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        });
    }
    seed_cli
        .dict_debit(obj.object_id, &seed_items, mode.durable())
        .expect("seed tenants");
    drop(seed_cli);

    let stop = Arc::new(AtomicBool::new(false));
    let total_rpcs = Arc::new(AtomicU64::new(0));
    let start_barrier = Arc::new(Barrier::new(clients + 1));

    let mut handles = Vec::with_capacity(clients);
    for cid in 0..clients {
        let addr_c = addr.clone();
        let stop_c = Arc::clone(&stop);
        let rpcs_c = Arc::clone(&total_rpcs);
        let barrier_c = Arc::clone(&start_barrier);
        let object_id = obj.object_id;
        let durable = mode.durable();

        handles.push(thread::spawn(move || {
            let mut cli = DataClient::connect(&addr_c).expect("connect bench client");
            let mut items = Vec::with_capacity(batch_size);
            for i in 0..batch_size {
                let tid = (cid * batch_size + i) % NUM_TENANTS;
                items.push(DictDebitItem {
                    account_key: format!("tenant-{tid:04}").into_bytes(),
                    amount: 1,
                    floor: 0,
                    debit_id: 0,
                    flags: DICT_DEBIT_FLAG_SATURATING,
                });
            }

            let mut lats_us = Vec::with_capacity(4096);
            let mut seq: u64 = 1;
            barrier_c.wait();
            while !stop_c.load(Ordering::Relaxed) {
                for (i, item) in items.iter_mut().enumerate() {
                    item.debit_id = ((cid as u128 + 1) << 64) | ((seq as u128) << 16) | (i as u128);
                }
                seq = seq.wrapping_add(1);
                let t0 = Instant::now();
                let resp = cli
                    .dict_debit(object_id, &items, durable)
                    .expect("dict_debit");
                let elapsed_us = t0.elapsed().as_micros() as u64;
                debug_assert_eq!(resp.outcomes.len(), batch_size);
                lats_us.push(elapsed_us);
                rpcs_c.fetch_add(1, Ordering::Relaxed);
            }
            lats_us
        }));
    }

    start_barrier.wait();
    let t_start = Instant::now();
    thread::sleep(duration);
    stop.store(true, Ordering::Release);

    let mut all_lats = Vec::new();
    for h in handles {
        all_lats.extend(h.join().expect("bench worker joined"));
    }
    let elapsed = t_start.elapsed().as_secs_f64();
    let rpcs = total_rpcs.load(Ordering::Relaxed);
    let debits = rpcs * (batch_size as u64);
    let rpcs_per_sec = (rpcs as f64) / elapsed;
    let debits_per_sec = (debits as f64) / elapsed;

    all_lats.sort_unstable();
    let p50 = percentile_us(&all_lats, 50, 100);
    let p99 = percentile_us(&all_lats, 99, 100);

    println!(
        "{:<14} | {:>7} | {:>5} | {:>10.0} | {:>13.0} | {:>8} | {:>8}",
        mode.label(),
        clients,
        batch_size,
        rpcs_per_sec,
        debits_per_sec,
        p50,
        p99,
    );

    srv.shutdown();
}

fn main() {
    let cell_ms = std::env::var("QUOTA_DEBIT_BENCH_CELL_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_CELL_MS);
    let duration = Duration::from_millis(cell_ms);

    println!(
        "{:<14} | {:>7} | {:>5} | {:>10} | {:>13} | {:>8} | {:>8}",
        "mode", "clients", "batch", "rpc_ops/s", "debits/s", "p50_us", "p99_us"
    );
    println!("{}", "-".repeat(79));

    for mode in [
        BenchMode::InMemory,
        BenchMode::WalBuffered,
        BenchMode::WalFdatasync,
    ] {
        for &clients in &CLIENT_COUNTS {
            for &batch_size in &BATCH_SIZES {
                run_cell(mode, clients, batch_size, duration);
            }
        }
    }
}
