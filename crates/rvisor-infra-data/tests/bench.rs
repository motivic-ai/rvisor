#![forbid(unsafe_code)]

//! Committed microbenchmark suite for `rvisor-infra-data` over real TCP loopback.
//!
//! Run in release mode to capture reproducible numbers for `BENCHMARKS.md`:
//! ```sh
//! cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1
//! ```

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, DataServiceConfig, DurabilityMode,
    ListenEndpoint, LocalWalDataLog, LockMode, OBJ_FLAG_SINGLE_READER, ObjectKind, SystemClock,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-data-bench-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create bench dir");
        Self { path: dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn spawn_bench_server(
    mode: DurabilityMode,
    state_dir: Option<&std::path::Path>,
) -> (rvisor_infra_data::DataServerHandle, DataClient) {
    let log = match (mode, state_dir) {
        (DurabilityMode::InMemory, _) | (_, None) => Arc::new(LocalWalDataLog::in_memory()),
        (m, Some(dir)) => Arc::new(LocalWalDataLog::open(dir, m).expect("open bench wal")),
    };
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            log,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open bench service"),
    );
    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind bench server")
        .spawn();
    let client = DataClient::connect(handle.bound_addr()).expect("connect bench client");
    (handle, client)
}

/// Fast deterministic smoke test (no timing assertions) run in default `cargo test --workspace`.
#[test]
fn bench_harness_smoke() {
    let (_mem_srv, mut mem_c) = spawn_bench_server(DurabilityMode::InMemory, None);
    let ring = mem_c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "smoke", "ring"))
        .unwrap();
    let app = mem_c
        .ring_append_batch(ring.object_id, &[b"a", b"b"], false)
        .unwrap();
    assert_eq!(app.tail_seq, 2);
    let fetched = mem_c.ring_fetch(ring.object_id, "r", 0, 10, 0, 0).unwrap();
    assert_eq!(fetched.items.len(), 2);
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1"]
fn bench_tcp_loopback_scoreboard() {
    let tmp = TempDirGuard::new("scoreboard");
    let (_mem_srv, mut mem_c) = spawn_bench_server(DurabilityMode::InMemory, None);
    let (_wal_srv, mut wal_c) =
        spawn_bench_server(DurabilityMode::WalFdatasyncGroupCommit, Some(&tmp.path));

    println!("\n=== rvisor-infra-data TCP loopback microbenchmarks ===");

    // 1. Ring append + fetch batched over TCP loopback (64B and 1024B payloads, pipelined!)
    for &payload_size in &[64usize, 1024usize] {
        let batch_size = if payload_size <= 64 {
            1024usize
        } else {
            256usize
        };
        let pipeline = 8usize;
        let waves = if cfg!(debug_assertions) {
            8usize
        } else {
            80usize
        };
        let total_msgs = batch_size * pipeline * waves;

        let mut req =
            CreateOrOpenReq::named(ObjectKind::Ring, "bench", format!("ring-{payload_size}"));
        req.capacity = 65_536;
        req.max_bytes = 128 * 1024 * 1024;
        let ring = mem_c.create_or_open(&req).unwrap();
        let batch: Vec<Vec<u8>> = (0..batch_size)
            .map(|i| vec![(i & 0xFF) as u8; payload_size])
            .collect();

        let t0 = Instant::now();
        for _ in 0..waves {
            for _ in 0..pipeline {
                mem_c
                    .ring_append_batch_pipelined(ring.object_id, &batch, false)
                    .unwrap();
            }
            mem_c.flush().unwrap();
            for _ in 0..pipeline {
                mem_c.recv_ring_append().unwrap();
            }
        }
        let elapsed = t0.elapsed();
        let mps = total_msgs as f64 / elapsed.as_secs_f64();
        let mbps = (total_msgs * payload_size) as f64 / (1024.0 * 1024.0 * elapsed.as_secs_f64());
        println!(
            "Ring append (durable=false, {payload_size}B, batch={batch_size}, pipe={pipeline}): {:>10.0} msgs/s ({:.1} MiB/s) in {:.3}s",
            mps,
            mbps,
            elapsed.as_secs_f64()
        );
        if !cfg!(debug_assertions) && payload_size == 64 {
            assert!(
                mps > 1_000_000.0,
                "Ring 64B throughput {mps:.0} msgs/s below 1,000,000 msgs/s target!"
            );
        }

        // Ring fetch throughput on retained entries
        let stats = mem_c.ring_stats(ring.object_id).unwrap();
        let fetch_rounds = if cfg!(debug_assertions) {
            4usize
        } else {
            32usize
        };
        let mut fetched_total = 0usize;
        let tf = Instant::now();
        for _ in 0..fetch_rounds {
            let mut cursor = stats.earliest_seq;
            while cursor < stats.tail_seq {
                let r = mem_c
                    .ring_fetch(ring.object_id, "", cursor, 4096, 4 * 1024 * 1024, 0)
                    .unwrap();
                if r.items.is_empty() {
                    break;
                }
                fetched_total += r.items.len();
                cursor = r.next_seq;
            }
        }
        let f_elapsed = tf.elapsed();
        let f_mps = fetched_total as f64 / f_elapsed.as_secs_f64();
        println!(
            "Ring fetch  (durable=false, {payload_size}B): {:>10.0} msgs/s ({fetched_total} msgs in {:.3}s)",
            f_mps,
            f_elapsed.as_secs_f64()
        );
    }

    // 2. Queue: single-reader fast path vs competing multi-reader + ack
    let q_batch = 256usize;
    let q_iters = if cfg!(debug_assertions) {
        20usize
    } else {
        200usize
    };
    let q_total = q_batch * q_iters;
    let q_payloads: Vec<Vec<u8>> = (0..q_batch).map(|i| vec![(i & 0xFF) as u8; 64]).collect();

    let mut sr_req = CreateOrOpenReq::named(ObjectKind::Queue, "bench", "q-single");
    sr_req.obj_flags = OBJ_FLAG_SINGLE_READER;
    let q_sr = mem_c.create_or_open(&sr_req).unwrap();
    let t_sr = Instant::now();
    for _ in 0..q_iters {
        mem_c
            .queue_put_batch(q_sr.object_id, &q_payloads, false)
            .unwrap();
        let got = mem_c
            .queue_get(q_sr.object_id, "r", q_batch as u32, 0, 0, false)
            .unwrap();
        assert_eq!(got.len(), q_batch);
    }
    let sr_mps = q_total as f64 / t_sr.elapsed().as_secs_f64();

    let mr_req = CreateOrOpenReq::named(ObjectKind::Queue, "bench", "q-multi");
    let q_mr = mem_c.create_or_open(&mr_req).unwrap();
    let t_mr = Instant::now();
    for _ in 0..q_iters {
        mem_c
            .queue_put_batch(q_mr.object_id, &q_payloads, false)
            .unwrap();
        let got = mem_c
            .queue_get(q_mr.object_id, "r", q_batch as u32, 0, 30_000, false)
            .unwrap();
        let dids: Vec<u64> = got.iter().map(|d| d.delivery_id).collect();
        mem_c.queue_ack(q_mr.object_id, &dids, false).unwrap();
    }
    let mr_mps = q_total as f64 / t_mr.elapsed().as_secs_f64();
    println!(
        "Queue put+get single-reader (64B, batch={q_batch}): {:>10.0} msgs/s",
        sr_mps
    );
    println!(
        "Queue put+get+ack multi-reader (64B, batch={q_batch}): {:>10.0} msgs/s (single-reader speedup: {:.2}x)",
        mr_mps,
        sr_mps / mr_mps.max(1.0)
    );
    if !cfg!(debug_assertions) {
        assert!(
            sr_mps > mr_mps,
            "single-reader fast path ({sr_mps:.0}) should beat competing multi-reader ({mr_mps:.0})"
        );
    }

    // 3. Dict batched put/get (durable=false vs durable=true WAL fdatasync)
    let dict_mem = mem_c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-mem"))
        .unwrap();
    let dict_wal = wal_c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "bench", "d-wal"))
        .unwrap();
    let kv_batch: Vec<(Vec<u8>, Vec<u8>)> = (0..64)
        .map(|i| (format!("k-{i:04}").into_bytes(), vec![0x42u8; 64]))
        .collect();
    let keys_ref: Vec<&[u8]> = kv_batch.iter().map(|(k, _)| k.as_slice()).collect();
    let kv_ref: Vec<(&[u8], &[u8])> = kv_batch
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();

    let d_iters = if cfg!(debug_assertions) {
        20usize
    } else {
        200usize
    };
    let td_put = Instant::now();
    for _ in 0..d_iters {
        mem_c.dict_put(dict_mem.object_id, &kv_ref, false).unwrap();
    }
    let dict_put_ops = (d_iters * kv_ref.len()) as f64 / td_put.elapsed().as_secs_f64();

    let td_get = Instant::now();
    for _ in 0..d_iters {
        let res = mem_c
            .dict_get(dict_mem.object_id, &keys_ref, false)
            .unwrap();
        assert_eq!(res.len(), keys_ref.len());
    }
    let dict_get_ops = (d_iters * keys_ref.len()) as f64 / td_get.elapsed().as_secs_f64();

    let d_wal_iters = if cfg!(debug_assertions) {
        10usize
    } else {
        40usize
    };
    let td_wal = Instant::now();
    for _ in 0..d_wal_iters {
        wal_c.dict_put(dict_wal.object_id, &kv_ref, true).unwrap();
    }
    let dict_wal_ops = (d_wal_iters * kv_ref.len()) as f64 / td_wal.elapsed().as_secs_f64();
    println!(
        "Dict put (durable=false, 64B, batch=64): {:>10.0} keys/s",
        dict_put_ops
    );
    println!(
        "Dict get (durable=false, 64B, batch=64): {:>10.0} keys/s",
        dict_get_ops
    );
    println!(
        "Dict put (durable=true fdatasync, 64B, batch=64): {:>10.0} keys/s",
        dict_wal_ops
    );

    // 4. Counter add (durable=false vs durable=true)
    let cnt_mem = mem_c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "bench",
            "c-mem",
        ))
        .unwrap();
    let cnt_wal = wal_c
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "bench",
            "c-wal",
        ))
        .unwrap();
    let c_iters = if cfg!(debug_assertions) {
        200usize
    } else {
        2000usize
    };
    let tc_mem = Instant::now();
    for _ in 0..c_iters {
        mem_c.counter_add(cnt_mem.object_id, 1, false).unwrap();
    }
    let cnt_mem_ops = c_iters as f64 / tc_mem.elapsed().as_secs_f64();

    let c_wal_iters = if cfg!(debug_assertions) {
        10usize
    } else {
        40usize
    };
    let tc_wal = Instant::now();
    for _ in 0..c_wal_iters {
        wal_c.counter_add(cnt_wal.object_id, 1, true).unwrap();
    }
    let cnt_wal_ops = c_wal_iters as f64 / tc_wal.elapsed().as_secs_f64();
    println!(
        "Counter add (durable=false, unary RTT): {:>10.0} ops/s",
        cnt_mem_ops
    );
    println!(
        "Counter add (durable=true fdatasync, unary RTT): {:>10.0} ops/s",
        cnt_wal_ops
    );

    // 5. Lock acquire+release (always durable: memory log vs WAL fdatasync)
    let lk_mem = mem_c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "bench", "l-mem"))
        .unwrap();
    let lk_wal = wal_c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Lock, "bench", "l-wal"))
        .unwrap();
    let l_iters = if cfg!(debug_assertions) {
        100usize
    } else {
        1000usize
    };
    let tl_mem = Instant::now();
    for _ in 0..l_iters {
        let g = mem_c
            .lock_acquire(lk_mem.object_id, "h", LockMode::Exclusive, 30_000, 0)
            .unwrap();
        mem_c
            .lock_release(lk_mem.object_id, "h", g.fencing_token)
            .unwrap();
    }
    let lk_mem_ops = l_iters as f64 / tl_mem.elapsed().as_secs_f64();

    let l_wal_iters = if cfg!(debug_assertions) {
        10usize
    } else {
        30usize
    };
    let tl_wal = Instant::now();
    for _ in 0..l_wal_iters {
        let g = wal_c
            .lock_acquire(lk_wal.object_id, "h", LockMode::Exclusive, 30_000, 0)
            .unwrap();
        wal_c
            .lock_release(lk_wal.object_id, "h", g.fencing_token)
            .unwrap();
    }
    let lk_wal_ops = l_wal_iters as f64 / tl_wal.elapsed().as_secs_f64();
    println!("Lock acq+rel (InMemory log): {:>10.0} cycles/s", lk_mem_ops);
    println!(
        "Lock acq+rel (WAL fdatasync): {:>10.0} cycles/s",
        lk_wal_ops
    );

    // 6. Future create+resolve+await (always durable: memory log vs WAL fdatasync)
    let f_iters = if cfg!(debug_assertions) {
        50usize
    } else {
        500usize
    };
    let tf_mem = Instant::now();
    for i in 0..f_iters {
        let f = mem_c
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Future,
                "bench",
                format!("fm-{i}"),
            ))
            .unwrap();
        mem_c
            .future_resolve(f.object_id, f.write_token, false, 0, b"ok")
            .unwrap();
        let a = mem_c.future_await(f.object_id, f.read_token, 0).unwrap();
        assert!(a.resolved);
    }
    let fut_mem_ops = f_iters as f64 / tf_mem.elapsed().as_secs_f64();

    let f_wal_iters = if cfg!(debug_assertions) {
        10usize
    } else {
        30usize
    };
    let tf_wal = Instant::now();
    for i in 0..f_wal_iters {
        let f = wal_c
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Future,
                "bench",
                format!("fw-{i}"),
            ))
            .unwrap();
        wal_c
            .future_resolve(f.object_id, f.write_token, false, 0, b"ok")
            .unwrap();
        let a = wal_c.future_await(f.object_id, f.read_token, 0).unwrap();
        assert!(a.resolved);
    }
    let fut_wal_ops = f_wal_iters as f64 / tf_wal.elapsed().as_secs_f64();
    println!(
        "Future create+resolve+await (InMemory log): {:>10.0} ops/s",
        fut_mem_ops
    );
    println!(
        "Future create+resolve+await (WAL fdatasync): {:>10.0} ops/s",
        fut_wal_ops
    );

    // 7. Concurrent group-commit WAL coalescing (16 threads doing durable=true counter_add)
    let wal_addr = _wal_srv.bound_addr().clone();
    let gc_threads = 16usize;
    let gc_per_thread = if cfg!(debug_assertions) {
        10usize
    } else {
        40usize
    };
    let t_gc = Instant::now();
    let handles: Vec<_> = (0..gc_threads)
        .map(|_| {
            let a = wal_addr.clone();
            let cid = cnt_wal.object_id;
            std::thread::spawn(move || {
                let mut c = DataClient::connect(&a).unwrap();
                for _ in 0..gc_per_thread {
                    c.counter_add(cid, 1, true).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let gc_ops = (gc_threads * gc_per_thread) as f64 / t_gc.elapsed().as_secs_f64();
    println!(
        "Counter add (durable=true fdatasync, {gc_threads}-thread group-commit): {:>10.0} ops/s ({:.2}x over 1-thread)",
        gc_ops,
        gc_ops / cnt_wal_ops.max(1.0)
    );
}
