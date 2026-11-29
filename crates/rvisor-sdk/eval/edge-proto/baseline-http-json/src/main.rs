#![forbid(unsafe_code)]

use std::env;
use std::io::{self, Read, Write};
use std::thread;
use std::time::Instant;

use baseline_http_json::{CreateSandboxReq, HttpJsonClient, HttpJsonServer};
use edge_proto_common::{
    BenchSummary, DEFAULT_MAX_MSG_BYTES, EVAL_AUTH_TOKEN, FixedRatePacer, WireByteProxy,
    process_cpu_ns,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("usage: baseline-http-json <serve|bench> [options]");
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
    let mut max_msg_bytes = DEFAULT_MAX_MSG_BYTES;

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
            "--max-msg-bytes" => {
                i += 1;
                max_msg_bytes = args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| {
                    eprintln!("--max-msg-bytes requires an integer");
                    std::process::exit(2);
                });
            }
            other => {
                eprintln!("unknown option `{other}`");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let server = HttpJsonServer::bind(&listen, max_msg_bytes).unwrap_or_else(|e| {
        eprintln!("failed to bind {listen}: {e}");
        std::process::exit(1);
    });

    println!("listening={}", server.addr());
    let _ = io::stdout().flush();

    // Block until stdin reaches EOF (parent harness closes stdin pipe) or SIGTERM kills process.
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    drop(server);
}

fn make_create_req(idx: u64) -> CreateSandboxReq {
    let mut req_id = [0u8; 16];
    req_id[..8].copy_from_slice(&idx.to_le_bytes());
    req_id[8..16].copy_from_slice(&(idx.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
    CreateSandboxReq {
        request_id: req_id,
        spec_digest: [0x11; 32],
        image_digest: [0x22; 32],
        tier: (idx % 2) as u8,
        preemption: (idx % 3) as u8,
        cpu_millis: 500,
        memory_mib: 256,
        wait_ready: false,
        name: "bench-sb".to_owned(),
    }
}

fn run_bench(args: &[String]) {
    let mut calls: usize = 2000;
    let mut fixed_rate: u64 = 5000;
    let mut stream_chunks: u32 = 200;
    let mut chunk_bytes: u32 = 1024;
    let mut parallel_conns: usize = 32;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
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
                parallel_conns = parse_arg(args.get(i), "--concurrent-streams");
            }
            other => {
                eprintln!("unknown option `{other}`");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let server = HttpJsonServer::start().expect("start HttpJsonServer");
    let proxy = WireByteProxy::start(server.addr()).expect("start WireByteProxy");

    println!("=== baseline-http-json benchmark ===");
    println!(
        "config: calls={calls} fixed_rate={fixed_rate}/s stream_chunks={stream_chunks} chunk_bytes={chunk_bytes}"
    );
    println!();

    // 1. Exact wire bytes over WireByteProxy (single keep-alive TCP connection).
    println!("-- Wire Bytes (HTTP/1.1 keep-alive + JSON, exact TCP bytes via WireByteProxy) --");
    let mut proxy_client =
        HttpJsonClient::connect(proxy.addr(), EVAL_AUTH_TOKEN).expect("connect via proxy");
    // Warm up TCP connection.
    let _ = proxy_client.get(0, 1).expect("warmup get");

    let measure_wire = |label: &str,
                        client: &mut HttpJsonClient,
                        f: &mut dyn FnMut(&mut HttpJsonClient)|
     -> (u64, u64) {
        proxy.reset();
        f(client);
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

    let mut wire_req_seq = 10_000u64;
    measure_wire("create", &mut proxy_client, &mut |c| {
        wire_req_seq += 1;
        let _ = c.create(&make_create_req(wire_req_seq)).expect("create");
    });
    measure_wire("get", &mut proxy_client, &mut |c| {
        let _ = c.get(0, 1).expect("get");
    });
    measure_wire("list(1)", &mut proxy_client, &mut |c| {
        let v = c.list(1).expect("list(1)");
        assert_eq!(v.len(), 1);
    });
    measure_wire("list(10)", &mut proxy_client, &mut |c| {
        let v = c.list(10).expect("list(10)");
        assert_eq!(v.len(), 10);
    });
    measure_wire("list(100)", &mut proxy_client, &mut |c| {
        let v = c.list(100).expect("list(100)");
        assert_eq!(v.len(), 100);
    });
    measure_wire("terminate", &mut proxy_client, &mut |c| {
        let _ = c.terminate(0, 1, 5000).expect("terminate");
    });
    let (sc2s, ss2c) = measure_wire("stream_exec(100x1024B)", &mut proxy_client, &mut |c| {
        let chunks = c.stream_exec(100, 1024).expect("stream_exec");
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

    // Direct client (no proxy) for latency, CPU, and throughput benchmarks.
    let mut client =
        HttpJsonClient::connect(server.addr(), EVAL_AUTH_TOKEN).expect("connect direct");
    // Warmup
    for idx in 0..200u64 {
        let _ = client.get(0, 1).expect("warmup get");
        let _ = client
            .create(&make_create_req(20_000 + idx))
            .expect("warmup create");
    }

    // 2. Fixed-rate latency & CPU per call.
    println!("-- Fixed-Rate Latency & CPU ({fixed_rate} calls/s, n={calls}, 1 keep-alive conn) --");
    let fr_get = bench_fixed_rate(&mut client, calls, fixed_rate, |c, _| {
        let _ = c.get(0, 1).expect("get");
    });
    print_summary("fixed_rate get", &fr_get);

    let mut req_counter = 100_000u64;
    let fr_create = bench_fixed_rate(&mut client, calls, fixed_rate, |c, _| {
        req_counter += 1;
        let _ = c.create(&make_create_req(req_counter)).expect("create");
    });
    print_summary("fixed_rate create", &fr_create);
    println!();

    // 3. Max throughput on 1 keep-alive connection.
    println!("-- Max Throughput (1 keep-alive conn, sequential, n={calls}) --");
    let max_get = bench_max_throughput(&mut client, calls, |c, _| {
        let _ = c.get(0, 1).expect("get");
    });
    print_summary("max_tput get", &max_get);

    let max_create = bench_max_throughput(&mut client, calls, |c, _| {
        req_counter += 1;
        let _ = c.create(&make_create_req(req_counter)).expect("create");
    });
    print_summary("max_tput create", &max_create);
    println!();

    // 4. Streaming throughput & concurrent streams note.
    println!("-- Streaming (stream_exec {stream_chunks} x {chunk_bytes}B) --");
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let chunks = client
        .stream_exec(stream_chunks, chunk_bytes)
        .expect("stream_exec bench");
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    assert_eq!(chunks.len(), stream_chunks as usize);
    let total_payload = stream_chunks as f64 * chunk_bytes as f64;
    let mb_s = (total_payload / (1024.0 * 1024.0)) / wall.as_secs_f64().max(1e-9);
    let chunks_s = stream_chunks as f64 / wall.as_secs_f64().max(1e-9);
    println!(
        "stream_1conn: chunks={} payload={}B wall={:.2}ms tput={:.1} MiB/s ({:.0} chunks/s) cpu={:.1} us/chunk",
        stream_chunks,
        stream_chunks as u64 * chunk_bytes as u64,
        wall.as_secs_f64() * 1000.0,
        mb_s,
        chunks_s,
        (cpu_delta as f64 / 1000.0) / (stream_chunks.max(1) as f64)
    );

    // Concurrent streams note: HTTP/1.1 cannot multiplex streams on 1 connection;
    // measure N parallel TCP connections instead.
    let addr = server.addr();
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(parallel_conns);
    for _ in 0..parallel_conns {
        handles.push(thread::spawn(move || {
            let mut c = HttpJsonClient::connect(addr, EVAL_AUTH_TOKEN).expect("connect parallel");
            let res = c
                .stream_exec(stream_chunks, chunk_bytes)
                .expect("parallel stream_exec");
            assert_eq!(res.len(), stream_chunks as usize);
        }));
    }
    for h in handles {
        h.join().expect("join parallel stream");
    }
    let wall_par = t0.elapsed();
    let cpu_par = process_cpu_ns().saturating_sub(cpu0);
    let total_chunks = parallel_conns as u64 * stream_chunks as u64;
    let total_bytes = total_chunks as f64 * chunk_bytes as f64;
    let par_mb_s = (total_bytes / (1024.0 * 1024.0)) / wall_par.as_secs_f64().max(1e-9);
    println!(
        "concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); {parallel_conns} parallel TCP conns => total_chunks={total_chunks} wall={:.2}ms agg_tput={:.1} MiB/s cpu={:.1} us/chunk",
        wall_par.as_secs_f64() * 1000.0,
        par_mb_s,
        (cpu_par as f64 / 1000.0) / (total_chunks.max(1) as f64)
    );

    drop(client);
    drop(server);
}

fn bench_fixed_rate<F>(
    client: &mut HttpJsonClient,
    calls: usize,
    rate_per_sec: u64,
    mut f: F,
) -> BenchSummary
where
    F: FnMut(&mut HttpJsonClient, usize),
{
    let mut pacer = FixedRatePacer::new(rate_per_sec);
    let mut latencies = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for i in 0..calls {
        let scheduled = pacer.next_scheduled();
        f(client, i);
        let lat_ns = scheduled.elapsed().as_nanos() as u64;
        latencies.push(lat_ns);
    }
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(latencies, wall, cpu_delta)
}

fn bench_max_throughput<F>(client: &mut HttpJsonClient, calls: usize, mut f: F) -> BenchSummary
where
    F: FnMut(&mut HttpJsonClient, usize),
{
    let mut latencies = Vec::with_capacity(calls);
    let cpu0 = process_cpu_ns();
    let t0 = Instant::now();
    for i in 0..calls {
        let start = Instant::now();
        f(client, i);
        latencies.push(start.elapsed().as_nanos() as u64);
    }
    let wall = t0.elapsed();
    let cpu_delta = process_cpu_ns().saturating_sub(cpu0);
    BenchSummary::from_samples(latencies, wall, cpu_delta)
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
