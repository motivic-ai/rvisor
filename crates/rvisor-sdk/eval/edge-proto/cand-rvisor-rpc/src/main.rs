#![forbid(unsafe_code)]

//! CLI entrypoint for `cand-rvisor-rpc` (`serve` for Python clients, `bench` for Rust benchmarks).

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use cand_rvisor_rpc::generated::{
    CreateSandboxRequest, EdgeServiceClient, ExecStreamChunk, ExecStreamRequest, GetSandboxRequest,
    JobTier, ListSandboxesRequest, PreemptionOutcome, TerminateSandboxRequest,
};
use cand_rvisor_rpc::server::{RvrpServer, RvrpServerConfig};
use cand_rvisor_rpc::wire::{
    CallOptions, ClientConn, ClientConnectConfig, RecvItem, build_client_tls_config,
    build_server_tls_config,
};
use edge_proto_common::{
    BenchSummary, EVAL_AUTH_TOKEN, FixedRatePacer, TestTlsCerts, WireByteProxy, process_cpu_ns,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => cmd_serve(&args[1..]),
        Some("bench") => cmd_bench(&args[1..]),
        _ => {
            eprintln!("Usage: cand-rvisor-rpc <serve|bench> [options]");
            process::exit(2);
        }
    }
}

fn cmd_serve(args: &[String]) {
    let mut cfg = RvrpServerConfig::default();
    let mut tls = false;
    let mut cert_path: Option<PathBuf> = None;
    let mut key_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                i += 1;
                cfg.listen_addr = args[i].clone();
            }
            "--tls" => tls = true,
            "--cert" => {
                i += 1;
                cert_path = Some(PathBuf::from(&args[i]));
            }
            "--key" => {
                i += 1;
                key_path = Some(PathBuf::from(&args[i]));
            }
            "--max-msg-bytes" => {
                i += 1;
                cfg.max_message_bytes = args[i].parse().expect("u32 --max-msg-bytes");
            }
            "--stream-window" => {
                i += 1;
                cfg.initial_stream_window = args[i].parse().expect("u32 --stream-window");
            }
            "--conn-window" => {
                i += 1;
                cfg.initial_conn_window = args[i].parse().expect("u32 --conn-window");
            }
            "--truncate-after" => {
                i += 1;
                cfg.truncate_after_chunks = Some(args[i].parse().expect("u32 --truncate-after"));
            }
            other => {
                eprintln!("unknown serve flag: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }

    let _ephemeral_certs = if tls {
        if let (Some(cp), Some(kp)) = (cert_path, key_path) {
            let c = fs::read(&cp).expect("read cert");
            let k = fs::read(&kp).expect("read key");
            cfg.tls = Some(build_server_tls_config(&c, &k).expect("build server tls"));
            None
        } else {
            let certs = TestTlsCerts::generate().expect("gen tls certs");
            cfg.tls = Some(
                build_server_tls_config(&certs.cert_pem, &certs.key_pem).expect("build server tls"),
            );
            Some(certs)
        }
    } else {
        None
    };

    let mut srv = RvrpServer::start(cfg).expect("start RvrpServer");
    println!("listening={}", srv.addr());
    let _ = io::stdout().flush();

    let mut buf = [0u8; 64];
    let mut stdin = io::stdin();
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(s) = std::str::from_utf8(&buf[..n])
                    && s.contains("drain")
                {
                    srv.initiate_graceful_drain();
                }
            }
        }
    }
    srv.shutdown();
}

/// Identical payload generator to `cand-grpc` and `baseline-http-json` for exact apples-to-apples parity.
fn make_create_req(idx: u64) -> CreateSandboxRequest {
    let mut req_id = [0u8; 16];
    req_id[..8].copy_from_slice(&idx.to_le_bytes());
    req_id[8..16].copy_from_slice(&(idx.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
    CreateSandboxRequest {
        request_id: req_id,
        spec_digest: [0x11; 32],
        image_digest: [0x22; 32],
        tier: if idx.is_multiple_of(2) {
            JobTier::OnDemand
        } else {
            JobTier::Spot
        },
        preemption: match idx % 3 {
            0 => PreemptionOutcome::Move,
            1 => PreemptionOutcome::Stop,
            _ => PreemptionOutcome::Terminate,
        },
        wait_ready: false,
        cpu_millis: 500,
        memory_mib: 256,
        name: "bench-sb".to_owned(),
    }
}

/// Open-loop fixed-rate benchmark using a bounded worker pool so scheduling is never
/// blocked by response latency (matching `cand-grpc`'s open-loop fixed-rate bench).
fn bench_open_loop_fixed_rate<F>(
    calls: usize,
    rate: u64,
    workers: usize,
    call_fn: F,
) -> BenchSummary
where
    F: Fn(usize) + Send + Sync + 'static,
{
    let call_fn = Arc::new(call_fn);
    let mut senders = Vec::with_capacity(workers);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let (tx, rx) = mpsc::channel::<(usize, Instant)>();
        let f = Arc::clone(&call_fn);
        handles.push(thread::spawn(move || {
            let mut local = Vec::with_capacity(calls / workers + 4);
            while let Ok((idx, sched)) = rx.recv() {
                f(idx);
                local.push(sched.elapsed().as_nanos() as u64);
            }
            local
        }));
        senders.push(tx);
    }

    let mut pacer = FixedRatePacer::new(rate);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for idx in 0..calls {
        let sched = pacer.next_scheduled();
        let _ = senders[idx % workers].send((idx, sched));
    }
    drop(senders);
    let mut all_lats = Vec::with_capacity(calls);
    for h in handles {
        all_lats.extend(h.join().unwrap());
    }
    BenchSummary::from_samples(all_lats, t0.elapsed(), process_cpu_ns() - cpu0)
}

fn bench_mux_calls<F>(calls: usize, workers: usize, call_fn: F) -> BenchSummary
where
    F: Fn(usize) + Send + Sync + 'static,
{
    let call_fn = Arc::new(call_fn);
    let next = Arc::new(AtomicUsize::new(0));
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let f = Arc::clone(&call_fn);
        let n = Arc::clone(&next);
        handles.push(thread::spawn(move || {
            let mut local = Vec::with_capacity(calls / workers + 8);
            loop {
                let idx = n.fetch_add(1, Ordering::Relaxed);
                if idx >= calls {
                    break;
                }
                let c0 = Instant::now();
                f(idx);
                local.push(c0.elapsed().as_nanos() as u64);
            }
            local
        }));
    }
    let mut all_lats = Vec::with_capacity(calls);
    for h in handles {
        all_lats.extend(h.join().unwrap());
    }
    BenchSummary::from_samples(all_lats, t0.elapsed(), process_cpu_ns() - cpu0)
}

fn cmd_bench(args: &[String]) {
    let mut tls = false;
    let mut calls: usize = 2000;
    let mut fixed_rate: u64 = 5000;
    let mut stream_chunks: u32 = 200;
    let mut chunk_bytes: u32 = 1024;
    let mut concurrent_streams: usize = 32;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tls" => tls = true,
            "--calls" => {
                i += 1;
                calls = args[i].parse().expect("usize --calls");
            }
            "--fixed-rate" => {
                i += 1;
                fixed_rate = args[i].parse().expect("u64 --fixed-rate");
            }
            "--stream-chunks" => {
                i += 1;
                stream_chunks = args[i].parse().expect("u32 --stream-chunks");
            }
            "--chunk-bytes" => {
                i += 1;
                chunk_bytes = args[i].parse().expect("u32 --chunk-bytes");
            }
            "--concurrent-streams" => {
                i += 1;
                concurrent_streams = args[i].parse().expect("usize --concurrent-streams");
            }
            other => {
                eprintln!("unknown bench flag: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }

    let certs = if tls {
        Some(TestTlsCerts::generate().expect("generate tls certs"))
    } else {
        None
    };
    let mut srv_cfg = RvrpServerConfig::default();
    if let Some(ref c) = certs {
        srv_cfg.tls = Some(build_server_tls_config(&c.cert_pem, &c.key_pem).expect("server tls"));
    }
    let srv = RvrpServer::start(srv_cfg).expect("start server");
    let proxy = WireByteProxy::start(srv.addr()).expect("start proxy");

    let mut cli_cfg = ClientConnectConfig::default();
    if let Some(ref c) = certs {
        cli_cfg.tls = Some(build_client_tls_config(&c.ca_pem).expect("client tls"));
    }

    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    // 1. Exact wire bytes (through proxy, post-warmup, identical payload to baseline & gRPC).
    let proxy_conn = ClientConn::connect(proxy.addr(), cli_cfg.clone()).expect("connect proxy");
    let proxy_cli = EdgeServiceClient::new(proxy_conn);
    let _ = proxy_cli
        .get_sandbox(
            &GetSandboxRequest {
                job_shard: 0,
                job_seq: 1,
            },
            &opts,
        )
        .expect("warmup");

    let measure_bytes = |f: &dyn Fn()| -> (u64, u64, u64) {
        proxy.reset();
        f();
        thread::sleep(Duration::from_millis(5));
        let (c2s, s2c) = proxy.counts();
        (c2s, s2c, c2s + s2c)
    };

    let wire_create_req = make_create_req(1);
    let b_create = measure_bytes(&|| {
        let _ = proxy_cli.create_sandbox(&wire_create_req, &opts).unwrap();
    });
    let b_get = measure_bytes(&|| {
        let _ = proxy_cli
            .get_sandbox(
                &GetSandboxRequest {
                    job_shard: 0,
                    job_seq: 1,
                },
                &opts,
            )
            .unwrap();
    });
    let b_list1 = measure_bytes(&|| {
        let _ = proxy_cli
            .list_sandboxes(&ListSandboxesRequest { limit: 1 }, &opts)
            .unwrap();
    });
    let b_list10 = measure_bytes(&|| {
        let _ = proxy_cli
            .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &opts)
            .unwrap();
    });
    let b_list100 = measure_bytes(&|| {
        let _ = proxy_cli
            .list_sandboxes(&ListSandboxesRequest { limit: 100 }, &opts)
            .unwrap();
    });
    let b_term = measure_bytes(&|| {
        let _ = proxy_cli
            .terminate_sandbox(
                &TerminateSandboxRequest {
                    job_shard: 0,
                    job_seq: 1,
                    grace_ms: 5000,
                },
                &opts,
            )
            .unwrap();
    });
    let b_stream = measure_bytes(&|| {
        let mut st = proxy_cli.open_stream_exec(&opts).unwrap();
        let sreq = ExecStreamRequest {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 100,
            chunk_bytes: 1024,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        st.send(&sreq.encode()).unwrap();
        st.close_send().unwrap();
        let mut got = 0u32;
        loop {
            match st.recv_next().unwrap() {
                RecvItem::Data(raw) => {
                    let c = ExecStreamChunk::decode(&raw).unwrap();
                    assert_eq!(c.data.len(), 1024);
                    got += 1;
                }
                RecvItem::DataAndEndOk(raw) => {
                    let c = ExecStreamChunk::decode(&raw).unwrap();
                    assert_eq!(c.data.len(), 1024);
                    got += 1;
                    break;
                }
                RecvItem::EndOk => break,
            }
        }
        assert_eq!(got, 100);
    });
    drop(proxy_cli);
    drop(proxy);

    // 2. Direct connection latency, CPU, and throughput benchmarks (identical warmup & call counts).
    let conn = ClientConn::connect(srv.addr(), cli_cfg).expect("connect direct");
    let client = Arc::new(EdgeServiceClient::new(conn));
    for idx in 0..200u64 {
        let _ = client
            .get_sandbox(
                &GetSandboxRequest {
                    job_shard: 0,
                    job_seq: 1,
                },
                &opts,
            )
            .unwrap();
        let _ = client
            .create_sandbox(&make_create_req(20_000 + idx), &opts)
            .unwrap();
    }

    // 2a. Open-loop fixed-rate get & create (`calls` = 2000 at `fixed_rate`/s).
    let cli_fr_get = Arc::clone(&client);
    let opts_fr_get = opts.clone();
    let fixed_get = bench_open_loop_fixed_rate(calls, fixed_rate, 32, move |_| {
        let _ = cli_fr_get
            .get_sandbox(
                &GetSandboxRequest {
                    job_shard: 0,
                    job_seq: 1,
                },
                &opts_fr_get,
            )
            .unwrap();
    });

    let cli_fr_cr = Arc::clone(&client);
    let opts_fr_cr = opts.clone();
    let fixed_create = bench_open_loop_fixed_rate(calls, fixed_rate, 32, move |idx| {
        let _ = cli_fr_cr
            .create_sandbox(&make_create_req(100_000 + idx as u64), &opts_fr_cr)
            .unwrap();
    });

    // 2b. Max throughput sequential 1 conn (get & create, exact `calls`).
    let mut lats = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for _ in 0..calls {
        let c0 = Instant::now();
        let _ = client
            .get_sandbox(
                &GetSandboxRequest {
                    job_shard: 0,
                    job_seq: 1,
                },
                &opts,
            )
            .unwrap();
        lats.push(c0.elapsed().as_nanos() as u64);
    }
    let max_seq_get = BenchSummary::from_samples(lats, t0.elapsed(), process_cpu_ns() - cpu0);

    let mut lats = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for idx in 0..calls {
        let req = make_create_req(200_000 + idx as u64);
        let c0 = Instant::now();
        let _ = client.create_sandbox(&req, &opts).unwrap();
        lats.push(c0.elapsed().as_nanos() as u64);
    }
    let max_seq_create = BenchSummary::from_samples(lats, t0.elapsed(), process_cpu_ns() - cpu0);

    // 2c. Multiplexed 32 concurrent callers on ONE connection (exact `calls` for get & create).
    let cli_m_get = Arc::clone(&client);
    let opts_m_get = opts.clone();
    let max_mux32_get = bench_mux_calls(calls, concurrent_streams, move |_| {
        let _ = cli_m_get
            .get_sandbox(
                &GetSandboxRequest {
                    job_shard: 0,
                    job_seq: 1,
                },
                &opts_m_get,
            )
            .unwrap();
    });

    let cli_m_cr = Arc::clone(&client);
    let opts_m_cr = opts.clone();
    let max_mux32_create = bench_mux_calls(calls, concurrent_streams, move |idx| {
        let _ = cli_m_cr
            .create_sandbox(&make_create_req(300_000 + idx as u64), &opts_m_cr)
            .unwrap();
    });

    // 2d. Single stream + concurrent streams on ONE connection.
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    {
        let mut st = client.open_stream_exec(&opts).unwrap();
        let sreq = ExecStreamRequest {
            job_shard: 0,
            job_seq: 1,
            chunk_count: stream_chunks,
            chunk_bytes,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        st.send(&sreq.encode()).unwrap();
        st.close_send().unwrap();
        let mut got = 0u32;
        loop {
            match st.recv_next().unwrap() {
                RecvItem::Data(raw) => {
                    let _ = ExecStreamChunk::decode(&raw).unwrap();
                    got += 1;
                }
                RecvItem::DataAndEndOk(raw) => {
                    let _ = ExecStreamChunk::decode(&raw).unwrap();
                    got += 1;
                    break;
                }
                RecvItem::EndOk => break,
            }
        }
        assert_eq!(got, stream_chunks);
    }
    let stream1_wall = t0.elapsed();
    let stream1_cpu_ns = process_cpu_ns() - cpu0;
    let stream1_mb = (stream_chunks as u64 * chunk_bytes as u64) as f64 / (1024.0 * 1024.0);

    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let mut shandles = Vec::new();
    for _ in 0..concurrent_streams {
        let cli = Arc::clone(&client);
        let o = opts.clone();
        shandles.push(thread::spawn(move || {
            let mut st = cli.open_stream_exec(&o).unwrap();
            let sreq = ExecStreamRequest {
                job_shard: 0,
                job_seq: 1,
                chunk_count: stream_chunks,
                chunk_bytes,
                delay_ms: 0,
                stdin_chunk: Vec::new(),
            };
            st.send(&sreq.encode()).unwrap();
            st.close_send().unwrap();
            let mut got = 0u32;
            loop {
                match st.recv_next().unwrap() {
                    RecvItem::Data(raw) => {
                        let _ = ExecStreamChunk::decode(&raw).unwrap();
                        got += 1;
                    }
                    RecvItem::DataAndEndOk(raw) => {
                        let _ = ExecStreamChunk::decode(&raw).unwrap();
                        got += 1;
                        break;
                    }
                    RecvItem::EndOk => break,
                }
            }
            assert_eq!(got, stream_chunks);
        }));
    }
    for h in shandles {
        h.join().unwrap();
    }
    let stream_wall = t0.elapsed();
    let stream_cpu_ns = process_cpu_ns() - cpu0;
    let total_chunks = concurrent_streams as u64 * stream_chunks as u64;
    let total_payload_mb = (total_chunks * chunk_bytes as u64) as f64 / (1024.0 * 1024.0);
    let stream_overhead_per_chunk = (b_stream.2 as f64 - (100.0 * 1024.0)) / 100.0;

    println!("=== cand-rvisor-rpc (tls={tls}) ===");
    println!(
        "wire_bytes.create       : c2s={} s2c={} total={}",
        b_create.0, b_create.1, b_create.2
    );
    println!(
        "wire_bytes.get          : c2s={} s2c={} total={}",
        b_get.0, b_get.1, b_get.2
    );
    println!(
        "wire_bytes.list_1       : c2s={} s2c={} total={}",
        b_list1.0, b_list1.1, b_list1.2
    );
    println!(
        "wire_bytes.list_10      : c2s={} s2c={} total={}",
        b_list10.0, b_list10.1, b_list10.2
    );
    println!(
        "wire_bytes.list_100     : c2s={} s2c={} total={}",
        b_list100.0, b_list100.1, b_list100.2
    );
    println!(
        "wire_bytes.terminate    : c2s={} s2c={} total={}",
        b_term.0, b_term.1, b_term.2
    );
    println!(
        "wire_bytes.stream_100x1k: c2s={} s2c={} total={} overhead_per_chunk={:.1} B",
        b_stream.0, b_stream.1, b_stream.2, stream_overhead_per_chunk
    );
    println!(
        "fixed_rate.get@{fixed_rate}rps : calls={} rate={:.1}/s p50={:.1}us p95={:.1}us p99={:.1}us max={:.1}us cpu={:.2}us/call",
        fixed_get.calls,
        fixed_get.calls_per_sec,
        fixed_get.p50_us,
        fixed_get.p95_us,
        fixed_get.p99_us,
        fixed_get.max_us,
        fixed_get.cpu_us_per_call
    );
    println!(
        "fixed_rate.create@{fixed_rate}rps : calls={} rate={:.1}/s p50={:.1}us p95={:.1}us p99={:.1}us max={:.1}us cpu={:.2}us/call",
        fixed_create.calls,
        fixed_create.calls_per_sec,
        fixed_create.p50_us,
        fixed_create.p95_us,
        fixed_create.p99_us,
        fixed_create.max_us,
        fixed_create.cpu_us_per_call
    );
    println!(
        "max_1conn_seq.get       : calls={} {:.0} calls/s p50={:.1}us p99={:.1}us cpu={:.2}us/call",
        max_seq_get.calls,
        max_seq_get.calls_per_sec,
        max_seq_get.p50_us,
        max_seq_get.p99_us,
        max_seq_get.cpu_us_per_call
    );
    println!(
        "max_1conn_seq.create    : calls={} {:.0} calls/s p50={:.1}us p99={:.1}us cpu={:.2}us/call",
        max_seq_create.calls,
        max_seq_create.calls_per_sec,
        max_seq_create.p50_us,
        max_seq_create.p99_us,
        max_seq_create.cpu_us_per_call
    );
    println!(
        "max_1conn_mux32.get     : calls={} {:.0} calls/s p50={:.1}us p99={:.1}us cpu={:.2}us/call",
        max_mux32_get.calls,
        max_mux32_get.calls_per_sec,
        max_mux32_get.p50_us,
        max_mux32_get.p99_us,
        max_mux32_get.cpu_us_per_call
    );
    println!(
        "max_1conn_mux32.create  : calls={} {:.0} calls/s p50={:.1}us p99={:.1}us cpu={:.2}us/call",
        max_mux32_create.calls,
        max_mux32_create.calls_per_sec,
        max_mux32_create.p50_us,
        max_mux32_create.p99_us,
        max_mux32_create.cpu_us_per_call
    );
    println!(
        "stream_1                 : chunks={} payload={:.2}MiB wall={:.2}ms throughput={:.1}MiB/s cpu={:.2}us/chunk",
        stream_chunks,
        stream1_mb,
        stream1_wall.as_secs_f64() * 1000.0,
        stream1_mb / stream1_wall.as_secs_f64().max(1e-9),
        (stream1_cpu_ns as f64 / 1000.0) / stream_chunks as f64
    );
    println!(
        "stream_mux{concurrent_streams}             : chunks={} payload={:.2}MiB wall={:.2}ms throughput={:.1}MiB/s cpu={:.2}us/chunk",
        total_chunks,
        total_payload_mb,
        stream_wall.as_secs_f64() * 1000.0,
        total_payload_mb / stream_wall.as_secs_f64().max(1e-9),
        (stream_cpu_ns as f64 / 1000.0) / total_chunks as f64
    );
}
