#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use cand_grpc::{
    CreateSandboxRequest, DEFAULT_CONN_WINDOW, DEFAULT_STREAM_WINDOW, GrpcClient, GrpcClientConfig,
    GrpcServer, GrpcServerConfig, JobTier, PreemptionOutcome, ServerTlsPem,
};
use edge_proto_common::{
    BenchSummary, DEFAULT_MAX_MSG_BYTES, EVAL_AUTH_TOKEN, TestTlsCerts, WireByteProxy,
    process_cpu_ns,
};
use tokio::runtime::Builder;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("usage: cand-grpc <serve|bench> [options]");
        std::process::exit(2);
    };
    match cmd {
        "serve" => run_serve(&args[1..]),
        "bench" => run_bench(&args[1..]),
        other => {
            eprintln!("unknown subcommand `{other}`; expected `serve` or `bench`");
            std::process::exit(2);
        }
    }
}

fn run_serve(args: &[String]) {
    let mut listen = "127.0.0.1:0".to_owned();
    let mut tls = false;
    let mut cert_path: Option<String> = None;
    let mut key_path: Option<String> = None;
    let mut max_msg_bytes = DEFAULT_MAX_MSG_BYTES;
    let mut stream_window = DEFAULT_STREAM_WINDOW;
    let mut conn_window: Option<u32> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" => {
                i += 1;
                listen = args.get(i).cloned().unwrap_or_else(|| {
                    eprintln!("--listen requires a value");
                    std::process::exit(2);
                });
            }
            "--tls" => {
                tls = true;
            }
            "--cert" => {
                i += 1;
                cert_path = Some(args.get(i).cloned().unwrap_or_else(|| {
                    eprintln!("--cert requires a path");
                    std::process::exit(2);
                }));
            }
            "--key" => {
                i += 1;
                key_path = Some(args.get(i).cloned().unwrap_or_else(|| {
                    eprintln!("--key requires a path");
                    std::process::exit(2);
                }));
            }
            "--max-msg-bytes" => {
                i += 1;
                max_msg_bytes = parse_arg(args.get(i), "--max-msg-bytes");
            }
            "--stream-window" => {
                i += 1;
                stream_window = parse_arg(args.get(i), "--stream-window");
            }
            "--conn-window" => {
                i += 1;
                conn_window = Some(parse_arg(args.get(i), "--conn-window"));
            }
            other => {
                eprintln!("unknown option `{other}`");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let mut generated_certs: Option<TestTlsCerts> = None;
    let tls_pem = if tls {
        match (cert_path, key_path) {
            (Some(cp), Some(kp)) => {
                let cert_pem = fs::read(&cp).unwrap_or_else(|e| {
                    eprintln!("failed to read --cert {cp}: {e}");
                    std::process::exit(1);
                });
                let key_pem = fs::read(&kp).unwrap_or_else(|e| {
                    eprintln!("failed to read --key {kp}: {e}");
                    std::process::exit(1);
                });
                Some(ServerTlsPem { cert_pem, key_pem })
            }
            (None, None) => {
                let certs = TestTlsCerts::generate().unwrap_or_else(|e| {
                    eprintln!("failed to generate ephemeral tls certs: {e}");
                    std::process::exit(1);
                });
                let pem = ServerTlsPem {
                    cert_pem: certs.cert_pem.clone(),
                    key_pem: certs.key_pem.clone(),
                };
                generated_certs = Some(certs);
                Some(pem)
            }
            _ => {
                eprintln!("--cert and --key must be provided together");
                std::process::exit(2);
            }
        }
    } else {
        None
    };

    let effective_conn_window =
        conn_window.unwrap_or_else(|| DEFAULT_CONN_WINDOW.max(stream_window.saturating_mul(8)));
    let cfg = GrpcServerConfig {
        listen,
        max_msg_bytes,
        initial_stream_window_size: Some(stream_window),
        initial_connection_window_size: Some(effective_conn_window),
        tls: tls_pem,
        tcp_nodelay: true,
    };

    let rt = Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async move {
        let server = GrpcServer::start(cfg).await.unwrap_or_else(|e| {
            eprintln!("failed to start grpc server: {e}");
            std::process::exit(1);
        });

        println!("listening={}", server.addr());
        println!("tls={}", server.is_tls());
        if let Some(ref c) = generated_certs {
            println!("ca_path={}", c.ca_path.display());
            println!("cert_path={}", c.cert_path.display());
        }
        let _ = io::stdout().flush();

        // Watch stdin EOF on a blocking thread so closing stdin cleanly triggers graceful drain.
        let (eof_tx, eof_rx) = oneshot::channel::<()>();
        std::thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let _ = eof_tx.send(());
        });

        wait_for_shutdown_signal(eof_rx).await;
        let _ = server.shutdown().await;
    });
}

async fn wait_for_shutdown_signal(eof_rx: oneshot::Receiver<()>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = eof_rx => {}
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = eof_rx => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

fn make_create_req(idx: u64) -> CreateSandboxRequest {
    let mut req_id = [0u8; 16];
    req_id[..8].copy_from_slice(&idx.to_le_bytes());
    req_id[8..16].copy_from_slice(&(idx.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
    CreateSandboxRequest {
        request_id: req_id.to_vec(),
        spec_digest: vec![0x11; 32],
        image_digest: vec![0x22; 32],
        tier: if idx.is_multiple_of(2) {
            JobTier::OnDemand as i32
        } else {
            JobTier::Spot as i32
        },
        preemption: match idx % 3 {
            0 => PreemptionOutcome::PreemptionMove as i32,
            1 => PreemptionOutcome::PreemptionStop as i32,
            _ => PreemptionOutcome::PreemptionTerminate as i32,
        },
        cpu_millis: 500,
        memory_mib: 256,
        wait_ready: false,
        name: "bench-sb".to_owned(),
    }
}

fn run_bench(args: &[String]) {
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
                calls = parse_arg(args.get(i), "--calls");
            }
            "--fixed-rate" => {
                i += 1;
                fixed_rate = parse_arg(args.get(i), "--fixed-rate");
            }
            "--stream-chunks" => {
                i += 1;
                stream_chunks = parse_arg(args.get(i), "--stream-chunks");
            }
            "--chunk-bytes" => {
                i += 1;
                chunk_bytes = parse_arg(args.get(i), "--chunk-bytes");
            }
            "--concurrent-streams" => {
                i += 1;
                concurrent_streams = parse_arg(args.get(i), "--concurrent-streams");
            }
            other => {
                eprintln!("unknown option `{other}`");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let rt = Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let certs = if tls {
        Some(TestTlsCerts::generate().expect("generate test TLS certs"))
    } else {
        None
    };

    let server_cfg = if let Some(ref c) = certs {
        GrpcServerConfig::plaintext().with_tls_certs(c)
    } else {
        GrpcServerConfig::plaintext()
    };

    let server = rt
        .block_on(GrpcServer::start(server_cfg))
        .expect("start GrpcServer");
    let proxy = WireByteProxy::start(server.addr()).expect("start WireByteProxy");

    let make_client_cfg = || {
        let mut cfg = GrpcClientConfig::default().with_token(Some(EVAL_AUTH_TOKEN.to_owned()));
        if let Some(ref c) = certs {
            cfg = cfg.with_tls_ca_pem(c.ca_pem.clone());
        }
        cfg
    };

    let mode = if tls {
        "TLS 1.3 (ring)"
    } else {
        "plaintext h2c"
    };
    println!("=== cand-grpc benchmark ({mode}) ===");
    println!(
        "config: tls={tls} calls={calls} fixed_rate={fixed_rate}/s stream_chunks={stream_chunks} chunk_bytes={chunk_bytes} concurrent_streams={concurrent_streams}"
    );
    println!();

    // 1. Exact wire bytes over WireByteProxy (single HTTP/2 connection, warm HPACK).
    println!(
        "-- Wire Bytes (gRPC HTTP/2 + Protobuf [{mode}], exact TCP bytes via WireByteProxy) --"
    );
    let mut proxy_client = rt
        .block_on(GrpcClient::connect_with_config(
            proxy.addr(),
            make_client_cfg(),
        ))
        .expect("connect via proxy");

    // Warm up TCP + TLS + HTTP/2 SETTINGS + HPACK dynamic table.
    rt.block_on(async {
        let _ = proxy_client.get(0, 1).await.expect("warmup get");
        let _ = proxy_client
            .create(make_create_req(1))
            .await
            .expect("warmup create");
        tokio::time::sleep(Duration::from_millis(20)).await;
    });

    let mut wire_seq = 10_000u64;
    let measure_wire =
        |label: &str, client: &mut GrpcClient, op: &mut dyn FnMut(&mut GrpcClient)| -> (u64, u64) {
            proxy.reset();
            op(client);
            // Allow proxy copy threads + any immediate HTTP/2 ACKs/WINDOW_UPDATEs to flush.
            std::thread::sleep(Duration::from_millis(5));
            let (c2s, s2c) = proxy.counts();
            println!(
                "wire {:<24} c2s={:<7} s2c={:<7} total={}",
                label,
                c2s,
                s2c,
                c2s + s2c
            );
            (c2s, s2c)
        };

    measure_wire("create", &mut proxy_client, &mut |c| {
        wire_seq += 1;
        let req = make_create_req(wire_seq);
        let _ = rt.block_on(c.create(req)).expect("create");
    });
    measure_wire("get", &mut proxy_client, &mut |c| {
        let _ = rt.block_on(c.get(0, 1)).expect("get");
    });
    measure_wire("list(1)", &mut proxy_client, &mut |c| {
        let v = rt.block_on(c.list(1)).expect("list(1)");
        assert_eq!(v.len(), 1);
    });
    measure_wire("list(10)", &mut proxy_client, &mut |c| {
        let v = rt.block_on(c.list(10)).expect("list(10)");
        assert_eq!(v.len(), 10);
    });
    measure_wire("list(100)", &mut proxy_client, &mut |c| {
        let v = rt.block_on(c.list(100)).expect("list(100)");
        assert_eq!(v.len(), 100);
    });
    measure_wire("terminate", &mut proxy_client, &mut |c| {
        let _ = rt.block_on(c.terminate(0, 1, 5000)).expect("terminate");
    });
    let (sc2s, ss2c) = measure_wire("stream_exec(100x1024B)", &mut proxy_client, &mut |c| {
        let chunks = rt.block_on(c.stream_exec(100, 1024)).expect("stream_exec");
        assert_eq!(chunks.len(), 100);
    });
    let stream_total = sc2s + ss2c;
    let payload_bytes = 100u64 * 1024;
    let overhead_bytes = stream_total.saturating_sub(payload_bytes);
    let overhead_per_chunk = overhead_bytes as f64 / 100.0;
    let overhead_pct = (overhead_bytes as f64 / payload_bytes as f64) * 100.0;
    println!(
        "stream_exec overhead: payload={payload_bytes}B wire={stream_total}B overhead={overhead_bytes}B ({overhead_per_chunk:.1} B/chunk, +{overhead_pct:.2}%)"
    );
    drop(proxy_client);
    drop(proxy);
    println!();

    // Direct HTTP/2 client (no proxy) for latency, CPU, and throughput.
    let mut client = rt
        .block_on(GrpcClient::connect_with_config(
            server.addr(),
            make_client_cfg(),
        ))
        .expect("connect direct");

    // Warmup
    rt.block_on(async {
        for idx in 0..200u64 {
            let _ = client.get(0, 1).await.expect("warmup get");
            let _ = client
                .create(make_create_req(20_000 + idx))
                .await
                .expect("warmup create");
        }
    });

    // 2. Fixed-rate latency & CPU.
    println!("-- Fixed-Rate Latency & CPU ({fixed_rate} calls/s, n={calls}, 1 HTTP/2 conn) --");
    let fr_get = bench_fixed_rate_get(&rt, &client, calls, fixed_rate);
    print_summary("fixed_rate get", &fr_get);

    let mut req_counter = 100_000u64;
    let fr_create = bench_fixed_rate_create(&rt, &client, calls, fixed_rate, &mut req_counter);
    print_summary("fixed_rate create", &fr_create);
    println!();

    // 3. Max throughput on 1 HTTP/2 connection (sequential AND pipelined).
    println!("-- Max Throughput (1 HTTP/2 conn, sequential, n={calls}) --");
    let seq_get = rt.block_on(bench_sequential_get(&mut client, calls));
    print_summary("seq_1conn get", &seq_get);

    let seq_create = rt.block_on(bench_sequential_create(
        &mut client,
        calls,
        &mut req_counter,
    ));
    print_summary("seq_1conn create", &seq_create);

    println!(
        "-- Max Throughput (1 HTTP/2 conn, pipelined {concurrent_streams} concurrent calls, n={calls}) --"
    );
    let pipe_get = rt.block_on(bench_pipelined_get(
        client.clone(),
        calls,
        concurrent_streams,
    ));
    print_summary("pipe_1conn get", &pipe_get);

    let pipe_create = rt.block_on(bench_pipelined_create(
        client.clone(),
        calls,
        concurrent_streams,
        req_counter + 10_000,
    ));
    print_summary("pipe_1conn create", &pipe_create);
    println!();

    // 4. Streaming (single stream + N concurrent streams on 1 HTTP/2 connection).
    println!("-- Streaming (stream_exec {stream_chunks} x {chunk_bytes}B on 1 HTTP/2 conn) --");
    let (wall_1, cpu_1) = rt.block_on(async {
        let cpu0 = process_cpu_ns();
        let t0 = Instant::now();
        let chunks = client
            .stream_exec(stream_chunks, chunk_bytes)
            .await
            .expect("single stream_exec");
        let wall = t0.elapsed();
        let cpu = process_cpu_ns().saturating_sub(cpu0);
        assert_eq!(chunks.len(), stream_chunks as usize);
        (wall, cpu)
    });
    let payload_1 = stream_chunks as f64 * chunk_bytes as f64;
    println!(
        "stream_1:  chunks={} payload={}B wall={:.2}ms tput={:.1} MiB/s ({:.0} chunks/s) cpu={:.1} us/chunk",
        stream_chunks,
        stream_chunks as u64 * chunk_bytes as u64,
        wall_1.as_secs_f64() * 1000.0,
        (payload_1 / (1024.0 * 1024.0)) / wall_1.as_secs_f64().max(1e-9),
        stream_chunks as f64 / wall_1.as_secs_f64().max(1e-9),
        (cpu_1 as f64 / 1000.0) / (stream_chunks.max(1) as f64)
    );

    let (wall_n, cpu_n) = rt.block_on(async {
        let cpu0 = process_cpu_ns();
        let t0 = Instant::now();
        let mut set = JoinSet::new();
        for _ in 0..concurrent_streams {
            let mut c = client.clone();
            set.spawn(async move {
                let chunks = c
                    .stream_exec(stream_chunks, chunk_bytes)
                    .await
                    .expect("concurrent stream_exec");
                assert_eq!(chunks.len(), stream_chunks as usize);
            });
        }
        while let Some(res) = set.join_next().await {
            res.expect("stream task join");
        }
        let wall = t0.elapsed();
        let cpu = process_cpu_ns().saturating_sub(cpu0);
        (wall, cpu)
    });
    let total_chunks = concurrent_streams as u64 * stream_chunks as u64;
    let total_bytes = total_chunks as f64 * chunk_bytes as f64;
    println!(
        "stream_{concurrent_streams}x: total_chunks={total_chunks} (on 1 HTTP/2 conn) wall={:.2}ms agg_tput={:.1} MiB/s ({:.0} chunks/s) cpu={:.1} us/chunk",
        wall_n.as_secs_f64() * 1000.0,
        (total_bytes / (1024.0 * 1024.0)) / wall_n.as_secs_f64().max(1e-9),
        total_chunks as f64 / wall_n.as_secs_f64().max(1e-9),
        (cpu_n as f64 / 1000.0) / (total_chunks.max(1) as f64)
    );

    drop(client);
    rt.block_on(async {
        let _ = server.shutdown().await;
    });
}

fn pace_until_blocking(target: Instant) {
    loop {
        let now = Instant::now();
        if now >= target {
            break;
        }
        let rem = target.saturating_duration_since(now);
        if rem > Duration::from_micros(40) {
            std::thread::sleep(rem - Duration::from_micros(20));
        } else {
            std::thread::yield_now();
        }
    }
}

fn bench_fixed_rate_get(
    rt: &tokio::runtime::Runtime,
    client: &GrpcClient,
    calls: usize,
    rate_per_sec: u64,
) -> BenchSummary {
    let interval = Duration::from_secs_f64(1.0 / (rate_per_sec.max(1) as f64));
    let mut handles = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for i in 0..calls {
        let scheduled = t0 + interval.saturating_mul(i as u32);
        pace_until_blocking(scheduled);
        let mut c = client.clone();
        handles.push(rt.spawn(async move {
            let _ = c.get(0, 1).await.expect("fixed_rate get");
            scheduled.elapsed().as_nanos() as u64
        }));
    }
    let latencies = rt.block_on(async move {
        let mut out = Vec::with_capacity(calls);
        for h in handles {
            out.push(h.await.expect("fixed_rate get join"));
        }
        out
    });
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(latencies, wall, cpu_delta)
}

fn bench_fixed_rate_create(
    rt: &tokio::runtime::Runtime,
    client: &GrpcClient,
    calls: usize,
    rate_per_sec: u64,
    req_counter: &mut u64,
) -> BenchSummary {
    let interval = Duration::from_secs_f64(1.0 / (rate_per_sec.max(1) as f64));
    let mut handles = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for i in 0..calls {
        let scheduled = t0 + interval.saturating_mul(i as u32);
        pace_until_blocking(scheduled);
        *req_counter += 1;
        let req = make_create_req(*req_counter);
        let mut c = client.clone();
        handles.push(rt.spawn(async move {
            let _ = c.create(req).await.expect("fixed_rate create");
            scheduled.elapsed().as_nanos() as u64
        }));
    }
    let latencies = rt.block_on(async move {
        let mut out = Vec::with_capacity(calls);
        for h in handles {
            out.push(h.await.expect("fixed_rate create join"));
        }
        out
    });
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(latencies, wall, cpu_delta)
}

async fn bench_sequential_get(client: &mut GrpcClient, calls: usize) -> BenchSummary {
    let mut latencies = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for _ in 0..calls {
        let start = Instant::now();
        let _ = client.get(0, 1).await.expect("get");
        latencies.push(start.elapsed().as_nanos() as u64);
    }
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(latencies, wall, cpu_delta)
}

async fn bench_sequential_create(
    client: &mut GrpcClient,
    calls: usize,
    req_counter: &mut u64,
) -> BenchSummary {
    let mut latencies = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for _ in 0..calls {
        *req_counter += 1;
        let req = make_create_req(*req_counter);
        let start = Instant::now();
        let _ = client.create(req).await.expect("create");
        latencies.push(start.elapsed().as_nanos() as u64);
    }
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(latencies, wall, cpu_delta)
}

async fn bench_pipelined_get(client: GrpcClient, calls: usize, concurrency: usize) -> BenchSummary {
    let workers = concurrency.max(1).min(calls.max(1));
    let base = calls / workers;
    let rem = calls % workers;
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let mut set = JoinSet::new();
    for w in 0..workers {
        let n = base + usize::from(w < rem);
        let mut c = client.clone();
        set.spawn(async move {
            let mut lats = Vec::with_capacity(n);
            for _ in 0..n {
                let s = Instant::now();
                let _ = c.get(0, 1).await.expect("pipelined get");
                lats.push(s.elapsed().as_nanos() as u64);
            }
            lats
        });
    }
    let mut all_lats = Vec::with_capacity(calls);
    while let Some(res) = set.join_next().await {
        all_lats.extend(res.expect("pipelined get join"));
    }
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(all_lats, wall, cpu_delta)
}

async fn bench_pipelined_create(
    client: GrpcClient,
    calls: usize,
    concurrency: usize,
    start_seq: u64,
) -> BenchSummary {
    let workers = concurrency.max(1).min(calls.max(1));
    let base = calls / workers;
    let rem = calls % workers;
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let mut set = JoinSet::new();
    let mut offset = 0u64;
    for w in 0..workers {
        let n = base + usize::from(w < rem);
        let my_start = start_seq + offset;
        offset += n as u64;
        let mut c = client.clone();
        set.spawn(async move {
            let mut lats = Vec::with_capacity(n);
            for k in 0..n {
                let req = make_create_req(my_start + k as u64);
                let s = Instant::now();
                let _ = c.create(req).await.expect("pipelined create");
                lats.push(s.elapsed().as_nanos() as u64);
            }
            lats
        });
    }
    let mut all_lats = Vec::with_capacity(calls);
    while let Some(res) = set.join_next().await {
        all_lats.extend(res.expect("pipelined create join"));
    }
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(all_lats, wall, cpu_delta)
}

fn print_summary(label: &str, s: &BenchSummary) {
    println!(
        "{:<20} calls={:<5} rate={:>9.1}/s  p50={:>6.1}us p95={:>6.1}us p99={:>6.1}us max={:>7.1}us  cpu={:>5.1}us/call",
        label, s.calls, s.calls_per_sec, s.p50_us, s.p95_us, s.p99_us, s.max_us, s.cpu_us_per_call
    );
}

fn parse_arg<T: std::str::FromStr>(val: Option<&String>, flag: &str) -> T {
    val.and_then(|s| s.parse().ok()).unwrap_or_else(|| {
        eprintln!("{flag} requires a valid numeric value");
        std::process::exit(2);
    })
}
