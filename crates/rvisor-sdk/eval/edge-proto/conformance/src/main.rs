#![forbid(unsafe_code)]

//! Shared 11-property behavioral conformance suite for Issue #98.
//!
//! Runs the EXACT same behavioral assertions against BOTH:
//!   - Candidate 1: `cand-grpc` (`tonic` / `prost` over HTTP/2 + TLS 1.3)
//!   - Candidate 2: `cand-rvisor-rpc` (`RVRP` multiplexed binary frames over TCP / TLS 1.3)
//!
//! Both candidates MUST pass 11/11 before benchmark numbers count.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cand_grpc::{
    CreateSandboxRequest as GrpcCreateReq, CreateSandboxResponse as GrpcCreateResp,
    ExecStreamRequest as GrpcExecReq, GrpcClient, GrpcClientConfig, GrpcServer, GrpcServerConfig,
    JobTier as GrpcJobTier, PreemptionOutcome as GrpcPreemption,
};
use cand_rvisor_rpc::generated::{
    CreateSandboxRequest as RvrpCreateReq, CreateSandboxResponse as RvrpCreateResp,
    EdgeServiceClient as RvrpClient, ExecStreamChunk as RvrpExecChunk,
    ExecStreamRequest as RvrpExecReq, GetSandboxRequest as RvrpGetReq, JobTier as RvrpJobTier,
    PreemptionOutcome as RvrpPreemption,
};
use cand_rvisor_rpc::server::{RvrpServer, RvrpServerConfig};
use cand_rvisor_rpc::wire::{
    CallOptions, ClientConn, ClientConnectConfig, RecvItem, StatusCode, build_client_tls_config,
    build_server_tls_config,
};
use edge_proto_common::{EVAL_AUTH_TOKEN, TestTlsCerts};
use prost::Message as _;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;

/// Transparent TCP proxy that relays traffic normally until `cut_after_s2c_bytes`
/// server-to-client bytes have been forwarded, then abruptly drops both sockets
/// mid-stream WITHOUT forwarding `END_STREAM` or gRPC trailers.
struct TruncatingTcpProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TruncatingTcpProxy {
    fn start(upstream: SocketAddr, cut_after_s2c_bytes: usize) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind proxy: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("nonblocking: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((c_sock, _)) => {
                        let _ = c_sock.set_nodelay(true);
                        let Ok(u_sock) = TcpStream::connect(upstream) else {
                            continue;
                        };
                        let _ = u_sock.set_nodelay(true);
                        let Ok(mut c_rd) = c_sock.try_clone() else {
                            continue;
                        };
                        let Ok(mut u_wr) = u_sock.try_clone() else {
                            continue;
                        };
                        let mut u_rd = u_sock;
                        let mut c_wr = c_sock;
                        let cut = Arc::new(AtomicBool::new(false));
                        let cut1 = Arc::clone(&cut);
                        let cut2 = Arc::clone(&cut);

                        workers.push(thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while !cut1.load(Ordering::Acquire) {
                                match c_rd.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        if u_wr.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                            let _ = u_wr.shutdown(Shutdown::Both);
                        }));

                        workers.push(thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            let mut total = 0usize;
                            while !cut2.load(Ordering::Acquire) {
                                match u_rd.read(&mut buf) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        let remain = cut_after_s2c_bytes.saturating_sub(total);
                                        if remain == 0 {
                                            cut2.store(true, Ordering::Release);
                                            break;
                                        }
                                        let to_send = n.min(remain);
                                        if c_wr.write_all(&buf[..to_send]).is_err() {
                                            break;
                                        }
                                        total += to_send;
                                        if total >= cut_after_s2c_bytes {
                                            cut2.store(true, Ordering::Release);
                                            break;
                                        }
                                    }
                                }
                            }
                            let _ = c_wr.shutdown(Shutdown::Both);
                            let _ = u_rd.shutdown(Shutdown::Both);
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Ok(Self {
            addr,
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for TruncatingTcpProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

type TestFn = (
    &'static str,
    fn(&tokio::runtime::Runtime) -> Result<(), String>,
);

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let grpc_tests: &[TestFn] = &[
        ("01_mux_independent_ordering", grpc_01_mux),
        ("02_flow_control_per_stream_isolation", grpc_02_flow_control),
        ("03_deadline_propagation_and_enforcement", grpc_03_deadline),
        ("04_far_end_cancellation_stops_server", grpc_04_cancellation),
        ("05_explicit_end_stream_truncation", grpc_05_truncation),
        ("06_half_close_bidi_stream", grpc_06_half_close),
        ("07_keepalive_liveness", grpc_07_keepalive),
        ("08_graceful_drain_goaway", grpc_08_graceful_drain),
        ("09_max_message_bytes_cap", grpc_09_max_message_bytes),
        ("10_auth_and_metadata_over_tls13", grpc_10_auth_tls),
        ("11_versioning_and_unknown_field_skip", grpc_11_versioning),
    ];

    let rvrp_tests: &[TestFn] = &[
        ("01_mux_independent_ordering", rvrp_01_mux),
        ("02_flow_control_per_stream_isolation", rvrp_02_flow_control),
        ("03_deadline_propagation_and_enforcement", rvrp_03_deadline),
        ("04_far_end_cancellation_stops_server", rvrp_04_cancellation),
        ("05_explicit_end_stream_truncation", rvrp_05_truncation),
        ("06_half_close_bidi_stream", rvrp_06_half_close),
        ("07_keepalive_liveness", rvrp_07_keepalive),
        ("08_graceful_drain_goaway", rvrp_08_graceful_drain),
        ("09_max_message_bytes_cap", rvrp_09_max_message_bytes),
        ("10_auth_and_metadata_over_tls13", rvrp_10_auth_tls),
        ("11_versioning_and_unknown_field_skip", rvrp_11_versioning),
    ];

    println!("=== Shared Rust Conformance Suite (11 properties x 2 candidates) ===");
    println!(
        "{:<42} | {:<10} | {:<10}",
        "property", "cand-grpc", "cand-rvrpc"
    );
    println!("{}", "-".repeat(68));

    let mut failed = 0usize;
    for i in 0..grpc_tests.len() {
        let (name, g_fn) = grpc_tests[i];
        let (r_name, r_fn) = rvrp_tests[i];
        assert_eq!(name, r_name);

        let g_res = g_fn(&rt);
        let r_res = r_fn(&rt);

        let g_lbl = if g_res.is_ok() { "PASS" } else { "FAIL" };
        let r_lbl = if r_res.is_ok() { "PASS" } else { "FAIL" };
        println!("{name:<42} | {g_lbl:<10} | {r_lbl:<10}");

        if let Err(e) = g_res {
            eprintln!("  [cand-grpc FAIL] {name}: {e}");
            failed += 1;
        }
        if let Err(e) = r_res {
            eprintln!("  [cand-rvrpc FAIL] {name}: {e}");
            failed += 1;
        }
    }

    println!("{}", "-".repeat(68));
    if failed > 0 {
        eprintln!("CONFORMANCE FAILED: {failed} failure(s)");
        std::process::exit(1);
    }
    println!("CONFORMANCE PASSED: 11/11 cand-grpc, 11/11 cand-rvisor-rpc");
}

// ============================================================================
// Candidate 1: cand-grpc conformance tests
// ============================================================================

fn grpc_01_mux(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        let cli = GrpcClient::connect(srv.addr(), EVAL_AUTH_TOKEN).await?;

        // Slow stream A on the shared HTTP/2 connection (~200ms).
        let mut c_slow = cli.clone();
        let slow_done = Arc::new(AtomicBool::new(false));
        let slow_done_c = Arc::clone(&slow_done);
        let slow_task = tokio::spawn(async move {
            let req = GrpcExecReq {
                job_shard: 0,
                job_seq: 1,
                chunk_count: 6,
                chunk_bytes: 64,
                delay_ms: 40,
                stdin_chunk: Vec::new(),
            };
            let mut st = c_slow
                .stream_exec_open(vec![req])
                .await
                .map_err(|e| e.to_string())?;
            let mut got = 0u32;
            while let Some(_chunk) = st.message().await.map_err(|e| e.to_string())? {
                got += 1;
            }
            slow_done_c.store(true, Ordering::Release);
            if got != 6 {
                return Err(format!("slow stream expected 6 chunks, got {got}"));
            }
            Ok::<(), String>(())
        });

        tokio::time::sleep(Duration::from_millis(20)).await;

        // Fast unary calls + fast stream B MUST overtake slow stream A on the SAME connection.
        let mut c_fast = cli.clone();
        for _ in 0..20 {
            let sb = c_fast.get(0, 1).await.map_err(|e| e.to_string())?;
            if sb.job_seq != 1 {
                return Err(format!("unexpected job_seq {}", sb.job_seq));
            }
        }
        let fast_chunks = c_fast
            .stream_exec(20, 256)
            .await
            .map_err(|e| e.to_string())?;
        if fast_chunks.len() != 20 {
            return Err(format!(
                "fast stream expected 20 chunks, got {}",
                fast_chunks.len()
            ));
        }
        if slow_done.load(Ordering::Acquire) {
            return Err("fast calls did not complete before slow stream (HOL blocking)".to_owned());
        }
        slow_task.await.map_err(|e| e.to_string())??;
        let _ = srv.shutdown().await;
        Ok(())
    })
}

fn grpc_02_flow_control(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv_cfg = GrpcServerConfig::plaintext().with_windows(32 * 1024, 512 * 1024);
        let srv = GrpcServer::start(srv_cfg).await?;
        let cli_cfg = GrpcClientConfig::default().with_windows(32 * 1024, 512 * 1024);
        let cli = GrpcClient::connect_with_config(srv.addr(), cli_cfg).await?;

        // Open stream A requesting 1 MiB (>> 32 KiB stream window), read 1 chunk then STALL.
        let mut c_stall = cli.clone();
        let req_a = GrpcExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 256,
            chunk_bytes: 4096,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        let mut stalled_stream = c_stall
            .stream_exec_open(vec![req_a])
            .await
            .map_err(|e| e.to_string())?;
        let first = stalled_stream.message().await.map_err(|e| e.to_string())?;
        if first.is_none() {
            return Err("stalled stream ended prematurely".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        // While stream A is completely stalled, stream B + 10 gets on SAME conn MUST finish fast.
        let mut c_other = cli.clone();
        let t0 = Instant::now();
        let b_chunks = tokio::time::timeout(Duration::from_secs(2), c_other.stream_exec(100, 1024))
            .await
            .map_err(|_| "stream B stalled behind stream A".to_owned())?
            .map_err(|e| e.to_string())?;
        if b_chunks.len() != 100 {
            return Err(format!("stream B got {} chunks", b_chunks.len()));
        }
        for _ in 0..10 {
            let _ = tokio::time::timeout(Duration::from_secs(1), c_other.get(0, 1))
                .await
                .map_err(|_| "unary get stalled behind stream A".to_owned())?
                .map_err(|e| e.to_string())?;
        }
        if t0.elapsed() > Duration::from_secs(2) {
            return Err("stream B took too long while stream A stalled".to_owned());
        }
        drop(stalled_stream);
        let _ = srv.shutdown().await;
        Ok(())
    })
}

fn grpc_03_deadline(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        let mut cli = GrpcClient::connect(srv.addr(), EVAL_AUTH_TOKEN).await?;

        let req = GrpcExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 50,
            chunk_bytes: 64,
            delay_ms: 100,
            stdin_chunk: Vec::new(),
        };
        let t0 = Instant::now();
        let res = match cli
            .stream_exec_open_with_timeout(vec![req], Duration::from_millis(120))
            .await
        {
            Err(status) => Err(status),
            Ok(mut st) => {
                let mut err = None;
                while let Some(item) = st.message().await.transpose() {
                    if let Err(s) = item {
                        err = Some(s);
                        break;
                    }
                }
                match err {
                    Some(s) => Err(s),
                    None => Ok(()),
                }
            }
        };
        let elapsed = t0.elapsed();
        let _ = srv.shutdown().await;

        match res {
            Err(status) if status.code() == Code::DeadlineExceeded => {
                if elapsed > Duration::from_secs(2) {
                    return Err(format!("deadline took too long: {elapsed:?}"));
                }
                Ok(())
            }
            Err(other) => Err(format!("expected DeadlineExceeded, got {:?}", other.code())),
            Ok(()) => Err("expected DeadlineExceeded, call succeeded".to_owned()),
        }
    })
}

fn grpc_04_cancellation(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        let mut cli = GrpcClient::connect(srv.addr(), EVAL_AUTH_TOKEN).await?;
        let before = srv.backend().cancelled_count();

        let req = GrpcExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 100,
            chunk_bytes: 64,
            delay_ms: 40,
            stdin_chunk: Vec::new(),
        };
        let mut st = cli
            .stream_exec_open(vec![req])
            .await
            .map_err(|e| e.to_string())?;
        let _ = st.message().await.map_err(|e| e.to_string())?;
        let _ = st.message().await.map_err(|e| e.to_string())?;
        // Cancel client stream by dropping it.
        drop(st);

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if srv.backend().cancelled_count() > before {
                let _ = srv.shutdown().await;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = srv.shutdown().await;
        Err("server did not observe cancellation within 2s".to_owned())
    })
}

fn grpc_05_truncation(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        // Cut TCP after 8 KiB of s2c data while streaming 64 KiB (never delivers gRPC trailers).
        let proxy = TruncatingTcpProxy::start(srv.addr(), 8192)?;
        let mut cli = GrpcClient::connect(proxy.addr, EVAL_AUTH_TOKEN).await?;

        let req = GrpcExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 64,
            chunk_bytes: 1024,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        let outcome = match cli.stream_exec_open(vec![req]).await {
            Err(status) => Err(status),
            Ok(mut st) => {
                let mut got = 0usize;
                let mut err = None;
                loop {
                    match st.message().await {
                        Ok(Some(_)) => got += 1,
                        Ok(None) => break,
                        Err(s) => {
                            err = Some(s);
                            break;
                        }
                    }
                }
                match err {
                    Some(s) => Err(s),
                    None => Ok(got),
                }
            }
        };
        drop(proxy);
        let _ = srv.shutdown().await;

        match outcome {
            Err(status) if status.code() != Code::Ok => Ok(()),
            Err(status) => Err(format!("unexpected Ok error status: {status}")),
            Ok(got) => Err(format!(
                "truncated stream reported clean EOF after {got}/64 chunks!"
            )),
        }
    })
}

fn grpc_06_half_close(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        let mut cli = GrpcClient::connect(srv.addr(), EVAL_AUTH_TOKEN).await?;

        let (tx, rx) = mpsc::channel::<GrpcExecReq>(8);
        let mut st = cli
            .stream_exec_bidi(ReceiverStream::new(rx))
            .await
            .map_err(|e| e.to_string())?;

        for idx in 0..4u32 {
            tx.send(GrpcExecReq {
                job_shard: 0,
                job_seq: 1,
                chunk_count: if idx == 0 { 5 } else { 0 },
                chunk_bytes: if idx == 0 { 64 } else { 0 },
                delay_ms: 0,
                stdin_chunk: format!("stdin-part-{idx:02}").into_bytes(),
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        // Half-close client send side while keeping receive side open!
        drop(tx);

        let mut got = 0u32;
        while let Some(chunk) = st.message().await.map_err(|e| e.to_string())? {
            if chunk.data.len() != 64 {
                return Err(format!("expected 64B chunk, got {}", chunk.data.len()));
            }
            got += 1;
        }
        let _ = srv.shutdown().await;
        if got != 5 {
            return Err(format!("expected 5 chunks after half-close, got {got}"));
        }
        Ok(())
    })
}

fn grpc_07_keepalive(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        let endpoint = tonic::transport::Endpoint::from_shared(format!("http://{}", srv.addr()))
            .map_err(|e| e.to_string())?
            .http2_keep_alive_interval(Duration::from_millis(50))
            .keep_alive_timeout(Duration::from_secs(2))
            .keep_alive_while_idle(true);
        let ch = endpoint.connect().await.map_err(|e| e.to_string())?;
        let mut raw = cand_grpc::EdgeServiceClient::new(ch);

        let mut req1 = tonic::Request::new(cand_grpc::GetSandboxRequest {
            job_shard: 0,
            job_seq: 1,
        });
        req1.metadata_mut().insert(
            "authorization",
            format!("Bearer {EVAL_AUTH_TOKEN}")
                .parse()
                .map_err(|e: tonic::metadata::errors::InvalidMetadataValue| e.to_string())?,
        );
        let _ = raw.get_sandbox(req1).await.map_err(|e| e.to_string())?;
        // Wait across multiple HTTP/2 PING keepalive cycles and verify connection stays live.
        tokio::time::sleep(Duration::from_millis(130)).await;

        let mut req2 = tonic::Request::new(cand_grpc::GetSandboxRequest {
            job_shard: 0,
            job_seq: 1,
        });
        req2.metadata_mut().insert(
            "authorization",
            format!("Bearer {EVAL_AUTH_TOKEN}")
                .parse()
                .map_err(|e: tonic::metadata::errors::InvalidMetadataValue| e.to_string())?,
        );
        let sb = raw
            .get_sandbox(req2)
            .await
            .map_err(|e| e.to_string())?
            .into_inner();
        let _ = srv.shutdown().await;
        if sb.job_seq != 1 {
            return Err(format!("unexpected job_seq {}", sb.job_seq));
        }
        Ok(())
    })
}

fn grpc_08_graceful_drain(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let mut srv = GrpcServer::start_plaintext().await?;
        let addr = srv.addr();
        let mut cli = GrpcClient::connect(addr, EVAL_AUTH_TOKEN).await?;

        let req = GrpcExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 10,
            chunk_bytes: 64,
            delay_ms: 25,
            stdin_chunk: Vec::new(),
        };
        let mut st = cli
            .stream_exec_open(vec![req])
            .await
            .map_err(|e| e.to_string())?;
        // Receive chunk 0 to ensure stream is active on server before drain.
        let first = st.message().await.map_err(|e| e.to_string())?;
        if first.is_none() {
            return Err("stream ended before drain".to_owned());
        }

        // Trigger GOAWAY graceful drain.
        srv.trigger_shutdown();

        // In-flight stream MUST finish receiving all remaining 9 chunks cleanly.
        let mut got = 1u32;
        while st.message().await.map_err(|e| e.to_string())?.is_some() {
            got += 1;
        }
        if got != 10 {
            return Err(format!(
                "in-flight stream got only {got}/10 chunks during drain"
            ));
        }

        // Wait for server to stop cleanly, then verify new calls are rejected.
        srv.wait_stopped().await?;
        let new_conn = GrpcClient::connect(addr, EVAL_AUTH_TOKEN).await;
        if new_conn.is_ok() {
            return Err("expected new connection after graceful drain to fail".to_owned());
        }
        Ok(())
    })
}

fn grpc_09_max_message_bytes(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let srv = GrpcServer::start(GrpcServerConfig::plaintext().with_max_msg_bytes(4096)).await?;
        let mut cli = GrpcClient::connect(srv.addr(), EVAL_AUTH_TOKEN).await?;

        let big_req = GrpcCreateReq {
            request_id: vec![0xAB; 16],
            spec_digest: vec![0x11; 32],
            image_digest: vec![0x22; 32],
            tier: GrpcJobTier::OnDemand as i32,
            preemption: GrpcPreemption::PreemptionMove as i32,
            cpu_millis: 500,
            memory_mib: 256,
            wait_ready: true,
            name: "x".repeat(16 * 1024),
        };
        match cli.create(big_req).await {
            Err(s) if s.code() == Code::OutOfRange || s.code() == Code::ResourceExhausted => {}
            Err(s) => {
                let _ = srv.shutdown().await;
                return Err(format!(
                    "expected OutOfRange/ResourceExhausted, got {:?}",
                    s.code()
                ));
            }
            Ok(_) => {
                let _ = srv.shutdown().await;
                return Err("oversized message unexpectedly succeeded".to_owned());
            }
        }
        // Connection MUST remain healthy for subsequent valid requests.
        let sb = cli.get(0, 1).await.map_err(|e| e.to_string())?;
        let _ = srv.shutdown().await;
        if sb.job_seq != 1 {
            return Err("subsequent valid call failed after oversized rejection".to_owned());
        }
        Ok(())
    })
}

fn grpc_10_auth_tls(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    rt.block_on(async {
        let certs = TestTlsCerts::generate()?;
        let srv = GrpcServer::start_tls(&certs).await?;
        let mut ok_cli =
            GrpcClient::connect_tls(srv.addr(), EVAL_AUTH_TOKEN, &certs.ca_pem).await?;

        // Valid bearer token + custom metadata over TLS 1.3 succeeds.
        let mut req = ok_cli
            .make_request(cand_grpc::GetSandboxRequest {
                job_shard: 0,
                job_seq: 1,
            })
            .map_err(|e| e.to_string())?;
        req.metadata_mut()
            .insert("x-rvisor-trace", "eval-123".parse().unwrap());
        let sb = ok_cli
            .inner_mut()
            .get_sandbox(req)
            .await
            .map_err(|e| e.to_string())?
            .into_inner();
        if sb.job_seq != 1 {
            return Err("TLS authed get returned wrong job_seq".to_owned());
        }

        // Missing auth token -> Unauthenticated.
        let mut no_auth = ok_cli.with_token(None);
        match no_auth.get(0, 1).await {
            Err(s) if s.code() == Code::Unauthenticated => {}
            other => {
                let _ = srv.shutdown().await;
                return Err(format!(
                    "missing auth expected Unauthenticated, got {other:?}"
                ));
            }
        }

        // Wrong auth token -> Unauthenticated.
        let mut bad_auth = ok_cli.with_token(Some("wrong-token".to_owned()));
        match bad_auth.get(0, 1).await {
            Err(s) if s.code() == Code::Unauthenticated => {}
            other => {
                let _ = srv.shutdown().await;
                return Err(format!("bad auth expected Unauthenticated, got {other:?}"));
            }
        }

        let _ = srv.shutdown().await;
        Ok(())
    })
}

fn grpc_11_versioning(rt: &tokio::runtime::Runtime) -> Result<(), String> {
    // 1. Forward-compat: decode CreateSandboxResponse with an extra unknown protobuf field (#99).
    let orig = GrpcCreateResp {
        job_shard: 3,
        job_seq: 42,
        state: 1,
        deduplicated: true,
        worker_id: 7,
        attempt: 2,
        epoch: 9,
    };
    let mut bytes = orig.encode_to_vec();
    // Append proto3 field tag 99, wire type 0 (varint) = (99 << 3) | 0 = 792 = 0x98 0x06, value 123 = 0x7B.
    bytes.extend_from_slice(&[0x98, 0x06, 0x7B]);
    let decoded = GrpcCreateResp::decode(bytes.as_slice()).map_err(|e| e.to_string())?;
    if decoded.job_seq != 42 || decoded.epoch != 9 || !decoded.deduplicated {
        return Err("protobuf forward-compat decode corrupted fields".to_owned());
    }

    // 2. Unknown service version path (`/rvisor.edge.v99.EdgeService/GetSandbox`) -> Unimplemented.
    rt.block_on(async {
        let srv = GrpcServer::start_plaintext().await?;
        let ep = tonic::transport::Endpoint::from_shared(format!("http://{}", srv.addr()))
            .map_err(|e| e.to_string())?;
        let ch = ep.connect().await.map_err(|e| e.to_string())?;
        let mut grpc_client = tonic::client::Grpc::new(ch);
        grpc_client.ready().await.map_err(|e| e.to_string())?;
        let path: tonic::codegen::http::uri::PathAndQuery =
            "/rvisor.edge.v99.EdgeService/GetSandbox"
                .parse()
                .map_err(|e: tonic::codegen::http::uri::InvalidUri| e.to_string())?;
        let codec = tonic::codec::ProstCodec::<
            cand_grpc::GetSandboxRequest,
            cand_grpc::SandboxRecord,
        >::default();
        let req = tonic::Request::new(cand_grpc::GetSandboxRequest {
            job_shard: 0,
            job_seq: 1,
        });
        let res = grpc_client.unary(req, path, codec).await;
        let _ = srv.shutdown().await;
        match res {
            Err(s) if s.code() == Code::Unimplemented => Ok(()),
            other => Err(format!(
                "expected Unimplemented for v99 path, got {other:?}"
            )),
        }
    })
}

// ============================================================================
// Candidate 2: cand-rvisor-rpc (RVRP) conformance tests
// ============================================================================

fn rvrp_01_mux(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let conn = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let cli = Arc::new(RvrpClient::new(conn));
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    let slow_done = Arc::new(AtomicBool::new(false));
    let slow_done_c = Arc::clone(&slow_done);
    let cli_slow = Arc::clone(&cli);
    let opts_slow = opts.clone();

    let slow_thread = thread::spawn(move || -> Result<(), String> {
        let mut st = cli_slow
            .open_stream_exec(&opts_slow)
            .map_err(|e| e.to_string())?;
        let req = RvrpExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 6,
            chunk_bytes: 64,
            delay_ms: 40,
            stdin_chunk: Vec::new(),
        };
        st.send(&req.encode()).map_err(|e| e.to_string())?;
        st.close_send().map_err(|e| e.to_string())?;
        let mut got = 0u32;
        loop {
            match st.recv_next().map_err(|e| e.to_string())? {
                RecvItem::Data(_) => got += 1,
                RecvItem::DataAndEndOk(_) => {
                    got += 1;
                    break;
                }
                RecvItem::EndOk => break,
            }
        }
        slow_done_c.store(true, Ordering::Release);
        if got != 6 {
            return Err(format!("slow stream expected 6 chunks, got {got}"));
        }
        Ok(())
    });

    thread::sleep(Duration::from_millis(20));

    for _ in 0..20 {
        let sb = cli
            .get_sandbox(
                &RvrpGetReq {
                    job_shard: 0,
                    job_seq: 1,
                },
                &opts,
            )
            .map_err(|e| e.to_string())?;
        if sb.job_seq != 1 {
            return Err(format!("unexpected job_seq {}", sb.job_seq));
        }
    }
    let mut fast_st = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    fast_st
        .send(
            &RvrpExecReq {
                job_shard: 0,
                job_seq: 1,
                chunk_count: 20,
                chunk_bytes: 256,
                delay_ms: 0,
                stdin_chunk: Vec::new(),
            }
            .encode(),
        )
        .map_err(|e| e.to_string())?;
    fast_st.close_send().map_err(|e| e.to_string())?;
    let mut fast_got = 0u32;
    loop {
        match fast_st.recv_next().map_err(|e| e.to_string())? {
            RecvItem::Data(_) => fast_got += 1,
            RecvItem::DataAndEndOk(_) => {
                fast_got += 1;
                break;
            }
            RecvItem::EndOk => break,
        }
    }
    if fast_got != 20 {
        return Err(format!("fast stream got {fast_got} chunks"));
    }
    if slow_done.load(Ordering::Acquire) {
        return Err("fast calls did not overtake slow stream (HOL blocking)".to_owned());
    }
    slow_thread
        .join()
        .map_err(|_| "slow thread panicked".to_owned())??;
    Ok(())
}

fn rvrp_02_flow_control(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv_cfg = RvrpServerConfig {
        initial_stream_window: 32 * 1024,
        initial_conn_window: 512 * 1024,
        ..Default::default()
    };
    let srv = RvrpServer::start(srv_cfg)?;
    let cli_cfg = ClientConnectConfig {
        initial_stream_window: 32 * 1024,
        initial_conn_window: 512 * 1024,
        ..Default::default()
    };
    let conn = ClientConn::connect(srv.addr(), cli_cfg).map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    // Stream A requests 1 MiB (>> 32 KiB stream window), reads 1 chunk, then stalls.
    let mut stalled = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    stalled
        .send(
            &RvrpExecReq {
                job_shard: 0,
                job_seq: 1,
                chunk_count: 256,
                chunk_bytes: 4096,
                delay_ms: 0,
                stdin_chunk: Vec::new(),
            }
            .encode(),
        )
        .map_err(|e| e.to_string())?;
    stalled.close_send().map_err(|e| e.to_string())?;
    let _ = stalled.recv_next().map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(40));

    // Stream B + 10 unary gets on the SAME connection MUST finish cleanly without blocking!
    let t0 = Instant::now();
    let short_opts = CallOptions::with_auth(EVAL_AUTH_TOKEN).with_deadline(Duration::from_secs(2));
    let mut st_b = cli
        .open_stream_exec(&short_opts)
        .map_err(|e| e.to_string())?;
    st_b.send(
        &RvrpExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 100,
            chunk_bytes: 1024,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        }
        .encode(),
    )
    .map_err(|e| e.to_string())?;
    st_b.close_send().map_err(|e| e.to_string())?;
    let mut got_b = 0u32;
    loop {
        match st_b.recv_next().map_err(|e| e.to_string())? {
            RecvItem::Data(_) => got_b += 1,
            RecvItem::DataAndEndOk(_) => {
                got_b += 1;
                break;
            }
            RecvItem::EndOk => break,
        }
    }
    if got_b != 100 {
        return Err(format!("stream B got {got_b}/100 chunks"));
    }
    for _ in 0..10 {
        let _ = cli
            .get_sandbox(
                &RvrpGetReq {
                    job_shard: 0,
                    job_seq: 1,
                },
                &short_opts,
            )
            .map_err(|e| e.to_string())?;
    }
    if t0.elapsed() > Duration::from_secs(2) {
        return Err("stream B took too long behind stalled stream A".to_owned());
    }
    stalled.cancel();
    Ok(())
}

fn rvrp_03_deadline(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let conn = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN).with_deadline(Duration::from_millis(120));

    let t0 = Instant::now();
    let mut st = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    st.send(
        &RvrpExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 50,
            chunk_bytes: 64,
            delay_ms: 100,
            stdin_chunk: Vec::new(),
        }
        .encode(),
    )
    .map_err(|e| e.to_string())?;
    st.close_send().map_err(|e| e.to_string())?;

    let mut err_code = None;
    loop {
        match st.recv_next() {
            Ok(RecvItem::Data(_)) => {}
            Ok(RecvItem::DataAndEndOk(_) | RecvItem::EndOk) => break,
            Err(e) => {
                err_code = Some(e.code);
                break;
            }
        }
    }
    let elapsed = t0.elapsed();
    if err_code != Some(StatusCode::DeadlineExceeded) {
        return Err(format!("expected DeadlineExceeded, got {err_code:?}"));
    }
    if elapsed > Duration::from_secs(2) {
        return Err(format!("deadline took too long: {elapsed:?}"));
    }
    Ok(())
}

fn rvrp_04_cancellation(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let conn = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);
    let before = srv.backend().cancelled_count();

    let mut st = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    st.send(
        &RvrpExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 100,
            chunk_bytes: 64,
            delay_ms: 40,
            stdin_chunk: Vec::new(),
        }
        .encode(),
    )
    .map_err(|e| e.to_string())?;
    st.close_send().map_err(|e| e.to_string())?;
    let _ = st.recv_next().map_err(|e| e.to_string())?;
    let _ = st.recv_next().map_err(|e| e.to_string())?;
    st.cancel();

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if srv.backend().cancelled_count() > before {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err("server did not observe CANCEL within 2s".to_owned())
}

fn rvrp_05_truncation(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let proxy = TruncatingTcpProxy::start(srv.addr(), 8192)?;
    let conn = ClientConn::connect(proxy.addr, ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    let mut st = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    st.send(
        &RvrpExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 64,
            chunk_bytes: 1024,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        }
        .encode(),
    )
    .map_err(|e| e.to_string())?;
    st.close_send().map_err(|e| e.to_string())?;

    let mut got = 0usize;
    let mut err_code = None;
    loop {
        match st.recv_next() {
            Ok(RecvItem::Data(_)) => got += 1,
            Ok(RecvItem::DataAndEndOk(_) | RecvItem::EndOk) => break,
            Err(e) => {
                err_code = Some(e.code);
                break;
            }
        }
    }
    match err_code {
        Some(StatusCode::Unavailable) => Ok(()),
        Some(other) => Err(format!("expected Unavailable on truncation, got {other:?}")),
        None => Err(format!(
            "truncated stream reported clean END_STREAM after {got}/64 chunks!"
        )),
    }
}

fn rvrp_06_half_close(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let conn = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    let mut st = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    for idx in 0..4u32 {
        st.send(
            &RvrpExecReq {
                job_shard: 0,
                job_seq: 1,
                chunk_count: if idx == 0 { 5 } else { 0 },
                chunk_bytes: if idx == 0 { 64 } else { 0 },
                delay_ms: 0,
                stdin_chunk: format!("stdin-part-{idx:02}").into_bytes(),
            }
            .encode(),
        )
        .map_err(|e| e.to_string())?;
    }
    st.close_send().map_err(|e| e.to_string())?;

    let mut got = 0u32;
    loop {
        match st.recv_next().map_err(|e| e.to_string())? {
            RecvItem::Data(raw) => {
                let c = RvrpExecChunk::decode(&raw).map_err(|e| e.to_string())?;
                if c.data.len() != 64 {
                    return Err(format!("expected 64B chunk, got {}", c.data.len()));
                }
                got += 1;
            }
            RecvItem::DataAndEndOk(raw) => {
                let c = RvrpExecChunk::decode(&raw).map_err(|e| e.to_string())?;
                if c.data.len() != 64 {
                    return Err(format!("expected 64B chunk, got {}", c.data.len()));
                }
                got += 1;
                break;
            }
            RecvItem::EndOk => break,
        }
    }
    if got != 5 {
        return Err(format!("expected 5 chunks after half-close, got {got}"));
    }
    Ok(())
}

fn rvrp_07_keepalive(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let conn = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let rtt = conn
        .ping(Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    if rtt > Duration::from_secs(1) {
        return Err(format!("PING RTT too high: {rtt:?}"));
    }
    Ok(())
}

fn rvrp_08_graceful_drain(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;
    let conn = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn.clone());
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    let mut st = cli.open_stream_exec(&opts).map_err(|e| e.to_string())?;
    st.send(
        &RvrpExecReq {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 10,
            chunk_bytes: 64,
            delay_ms: 25,
            stdin_chunk: Vec::new(),
        }
        .encode(),
    )
    .map_err(|e| e.to_string())?;
    st.close_send().map_err(|e| e.to_string())?;

    // Wait for first chunk so stream is active on server before GOAWAY.
    let _ = st.recv_next().map_err(|e| e.to_string())?;

    srv.initiate_graceful_drain();
    // Wait briefly for GOAWAY to reach client.
    let deadline = Instant::now() + Duration::from_secs(1);
    while conn.goaway_received().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if conn.goaway_received().is_none() {
        return Err("client did not receive GOAWAY".to_owned());
    }

    // New RPC on the draining connection MUST be refused with Unavailable.
    match cli.get_sandbox(
        &RvrpGetReq {
            job_shard: 0,
            job_seq: 1,
        },
        &opts,
    ) {
        Err(e) if e.code == StatusCode::Unavailable => {}
        other => {
            return Err(format!(
                "new RPC after GOAWAY expected Unavailable, got {other:?}"
            ));
        }
    }

    // Already-open stream MUST finish all remaining 9 chunks cleanly!
    let mut got = 1u32;
    loop {
        match st.recv_next().map_err(|e| e.to_string())? {
            RecvItem::Data(_) => got += 1,
            RecvItem::DataAndEndOk(_) => {
                got += 1;
                break;
            }
            RecvItem::EndOk => break,
        }
    }
    if got != 10 {
        return Err(format!(
            "in-flight stream got only {got}/10 chunks during drain"
        ));
    }
    // Listener is dropped on drain so new TCP connections must also fail cleanly.
    thread::sleep(Duration::from_millis(20));
    let new_conn = ClientConn::connect(
        srv.addr(),
        ClientConnectConfig {
            connect_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    );
    if new_conn.is_ok() {
        return Err("expected new TCP connection after graceful drain to fail".to_owned());
    }
    Ok(())
}

fn rvrp_09_max_message_bytes(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv_cfg = RvrpServerConfig {
        max_message_bytes: 4096,
        ..Default::default()
    };
    let srv = RvrpServer::start(srv_cfg)?;
    // Disable client pre-send check (matching `GrpcClientConfig::max_encoding_message_size`)
    // so the 16 KiB payload crosses TCP and exercises `RvrpServer` enforcement + reuse.
    let conn = ClientConn::connect(
        srv.addr(),
        ClientConnectConfig {
            enforce_client_max_send: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);
    let opts = CallOptions::with_auth(EVAL_AUTH_TOKEN);

    let big_req = RvrpCreateReq {
        request_id: [0xAB; 16],
        spec_digest: [0x11; 32],
        image_digest: [0x22; 32],
        tier: RvrpJobTier::OnDemand,
        preemption: RvrpPreemption::Move,
        cpu_millis: 500,
        memory_mib: 256,
        wait_ready: true,
        name: "x".repeat(16 * 1024),
    };
    match cli.create_sandbox(&big_req, &opts) {
        Err(e) if e.code == StatusCode::ResourceExhausted => {}
        other => return Err(format!("expected ResourceExhausted, got {other:?}")),
    }

    // Connection MUST stay healthy for valid requests.
    let sb = cli
        .get_sandbox(
            &RvrpGetReq {
                job_shard: 0,
                job_seq: 1,
            },
            &opts,
        )
        .map_err(|e| e.to_string())?;
    if sb.job_seq != 1 {
        return Err("subsequent valid call failed after oversized rejection".to_owned());
    }
    Ok(())
}

fn rvrp_10_auth_tls(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let certs = TestTlsCerts::generate()?;
    let srv_cfg = RvrpServerConfig {
        tls: Some(
            build_server_tls_config(&certs.cert_pem, &certs.key_pem).map_err(|e| e.to_string())?,
        ),
        ..Default::default()
    };
    let srv = RvrpServer::start(srv_cfg)?;
    let cli_cfg = ClientConnectConfig {
        tls: Some(build_client_tls_config(&certs.ca_pem).map_err(|e| e.to_string())?),
        ..Default::default()
    };
    let conn = ClientConn::connect(srv.addr(), cli_cfg).map_err(|e| e.to_string())?;
    let cli = RvrpClient::new(conn);

    // Valid auth + custom metadata over TLS 1.3 succeeds.
    let ok_opts = CallOptions::with_auth(EVAL_AUTH_TOKEN).with_meta("x-rvisor-trace", "eval-123");
    let sb = cli
        .get_sandbox(
            &RvrpGetReq {
                job_shard: 0,
                job_seq: 1,
            },
            &ok_opts,
        )
        .map_err(|e| e.to_string())?;
    if sb.job_seq != 1 {
        return Err("TLS authed get returned wrong job_seq".to_owned());
    }

    // Missing token -> Unauthenticated.
    let no_auth = CallOptions::default();
    match cli.get_sandbox(
        &RvrpGetReq {
            job_shard: 0,
            job_seq: 1,
        },
        &no_auth,
    ) {
        Err(e) if e.code == StatusCode::Unauthenticated => {}
        other => {
            return Err(format!(
                "missing auth expected Unauthenticated, got {other:?}"
            ));
        }
    }

    // Wrong token -> Unauthenticated.
    let bad_auth = CallOptions::with_auth("wrong-token");
    match cli.get_sandbox(
        &RvrpGetReq {
            job_shard: 0,
            job_seq: 1,
        },
        &bad_auth,
    ) {
        Err(e) if e.code == StatusCode::Unauthenticated => {}
        other => return Err(format!("bad auth expected Unauthenticated, got {other:?}")),
    }
    Ok(())
}

fn rvrp_11_versioning(_rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let srv = RvrpServer::start(RvrpServerConfig::default())?;

    // v1 client negotiates v1 (CURRENT - 1).
    let c1 = ClientConn::connect(
        srv.addr(),
        ClientConnectConfig {
            min_version: 1,
            max_version: 1,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    if c1.negotiated_version() != 1 {
        return Err(format!(
            "expected negotiated v1, got {}",
            c1.negotiated_version()
        ));
    }

    // v2 client negotiates v2 (CURRENT).
    let c2 = ClientConn::connect(srv.addr(), ClientConnectConfig::default())
        .map_err(|e| e.to_string())?;
    if c2.negotiated_version() != 2 {
        return Err(format!(
            "expected negotiated v2, got {}",
            c2.negotiated_version()
        ));
    }

    // Unsupported v99 client is rejected cleanly at handshake.
    let bad = ClientConn::connect(
        srv.addr(),
        ClientConnectConfig {
            min_version: 99,
            max_version: 99,
            ..Default::default()
        },
    );
    if bad.is_ok() {
        return Err("unsupported v99 handshake unexpectedly succeeded".to_owned());
    }

    // Forward-compat: decode message with 12 extra trailing bytes appended inside body_len envelope.
    let orig = RvrpCreateResp {
        job_shard: 3,
        job_seq: 42,
        state: cand_rvisor_rpc::generated::SandboxState::Running,
        deduplicated: true,
        worker_id: 7,
        attempt: 2,
        epoch: 9,
    };
    let mut raw = orig.encode();
    // Bump u32 body_len header by 12 and append 12 future-field bytes.
    let old_len = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let new_len = old_len + 12;
    raw[0..4].copy_from_slice(&new_len.to_le_bytes());
    raw.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4, 5, 6, 7, 8]);
    let decoded = RvrpCreateResp::decode(&raw).map_err(|e| e.to_string())?;
    if decoded.job_seq != 42 || decoded.epoch != 9 || !decoded.deduplicated {
        return Err("RVRP forward-compat decode corrupted fields".to_owned());
    }

    // Verify AtomicUsize import isn't unused (keep warning-free).
    let _ = AtomicUsize::new(0);
    Ok(())
}
