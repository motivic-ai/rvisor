#![forbid(unsafe_code)]

//! Stress, fault-injection, deterministic fuzzing, and codegen-drift tests for
//! `rvisor-rpc`, all executed by default in `cargo test -p rvisor-rpc`.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use common::{AUTH_TOKEN, ConformanceHandler, generate_ephemeral_localhost_tls};
use rvisor_rpc::codegen;
use rvisor_rpc::edge::{
    CreateSandboxRequest, CreateSandboxResponse, EdgeServiceClient, ExecStreamChunk,
    ExecStreamRequest, GetSandboxRequest, JobTier, ListSandboxesRequest, ListSandboxesResponse,
    PreemptionOutcome, SandboxRecord, TerminateSandboxRequest, TerminateSandboxResponse,
};
use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM,
    FRAME_GOAWAY, FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE,
    FrameHeader, HelloPayload, MAX_HARD_FRAME_PAYLOAD, RawFrame, RecvItem, RvrpServer,
    RvrpServerConfig, StatusCode, build_client_tls_config, build_server_tls_config,
    decode_end_stream_payload, decode_open_payload_with_flags,
};

fn auth_opts() -> CallOptions {
    CallOptions::with_auth(AUTH_TOKEN).with_deadline(Duration::from_secs(5))
}

fn mk_create_req(name: &str) -> CreateSandboxRequest {
    CreateSandboxRequest {
        request_id: [0x11; 16],
        spec_digest: [0x22; 32],
        image_digest: [0x33; 32],
        tier: JobTier::OnDemand,
        preemption: PreemptionOutcome::Move,
        wait_ready: true,
        cpu_millis: 500,
        memory_mib: 256,
        name: name.to_owned(),
    }
}

struct TruncatingProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TruncatingProxy {
    fn start(upstream: SocketAddr, cut_after_s2c_bytes: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind truncating proxy");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((cli, _)) => {
                        let _ = cli.set_nonblocking(false);
                        let _ = cli.set_nodelay(true);
                        let Ok(srv) = TcpStream::connect(upstream) else {
                            continue;
                        };
                        let _ = srv.set_nodelay(true);
                        let Ok(mut cli_r) = cli.try_clone() else {
                            continue;
                        };
                        let Ok(mut srv_w) = srv.try_clone() else {
                            continue;
                        };
                        let mut srv_r = srv;
                        let mut cli_w = cli;
                        let h1 = thread::spawn(move || {
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = cli_r.read(&mut buf) {
                                if n == 0 || srv_w.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                        });
                        let h2 = thread::spawn(move || {
                            let mut sent = 0usize;
                            let mut buf = [0u8; 256];
                            while sent < cut_after_s2c_bytes {
                                let want = (cut_after_s2c_bytes - sent).min(buf.len());
                                match srv_r.read(&mut buf[..want]) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        if cli_w.write_all(&buf[..n]).is_err() {
                                            break;
                                        }
                                        sent += n;
                                    }
                                }
                            }
                            let _ = cli_w.shutdown(std::net::Shutdown::Both);
                            let _ = srv_r.shutdown(std::net::Shutdown::Both);
                        });
                        conns.push(h1);
                        conns.push(h2);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            drop(listener);
            for h in conns {
                let _ = h.join();
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for TruncatingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn truncating_proxy_stress_never_returns_clean_ok() {
    let handler = ConformanceHandler::new(true);
    let server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn rvisor_rpc::RpcHandler>,
    )
    .expect("start server");

    // HELLO ACK is 16 + 20 = 36 bytes; cut both inside HELLO ACK and inside a multi-chunk stream reply.
    for cut_bytes in [0usize, 1, 7, 16, 24, 35, 36, 40, 52, 64, 96, 128] {
        let proxy = TruncatingProxy::start(server.addr(), cut_bytes);
        let cfg = ClientConnectConfig {
            connect_timeout: Duration::from_secs(2),
            ..ClientConnectConfig::default()
        };
        match ClientConn::connect(proxy.addr, cfg) {
            Err(e) => {
                assert!(
                    matches!(
                        e.code,
                        StatusCode::Unavailable
                            | StatusCode::InvalidArgument
                            | StatusCode::DeadlineExceeded
                    ),
                    "unexpected connect error at cut={cut_bytes}: {e:?}"
                );
            }
            Ok(conn) => {
                let client = EdgeServiceClient::new(conn);
                let mut st = client
                    .open_stream_exec(&auth_opts().with_deadline(Duration::from_secs(2)))
                    .expect("open_stream_exec");
                let _ = st.send(
                    &ExecStreamRequest {
                        job_shard: 1,
                        job_seq: 1,
                        chunk_count: 4,
                        chunk_bytes: 1024,
                        delay_ms: 0,
                        stdin_chunk: Vec::new(),
                    }
                    .encode(),
                );
                let _ = st.close_send();
                let saw_unavailable;
                loop {
                    match st.recv_next() {
                        Ok(RecvItem::Data(_)) => continue,
                        Ok(RecvItem::EndOk) | Ok(RecvItem::DataAndEndOk(_)) => {
                            panic!(
                                "truncating proxy at cut={cut_bytes} MUST NEVER yield clean EndOk"
                            );
                        }
                        Err(e) => {
                            assert_eq!(
                                e.code,
                                StatusCode::Unavailable,
                                "cut={cut_bytes} yielded {e:?} instead of Unavailable"
                            );
                            saw_unavailable = true;
                            break;
                        }
                    }
                }
                assert!(saw_unavailable);
            }
        }
        drop(proxy);
    }
    drop(server);
}

#[test]
fn concurrent_32_stream_tls13_drain_stress() {
    let mat = generate_ephemeral_localhost_tls();
    let srv_tls =
        build_server_tls_config(&mat.server_cert_pem, &mat.server_key_pem).expect("srv tls");
    let cli_tls = build_client_tls_config(&mat.ca_cert_pem).expect("cli tls");

    let handler = ConformanceHandler::new(true);
    let server = RvrpServer::start(
        RvrpServerConfig {
            tls: Some(srv_tls),
            ..RvrpServerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn rvisor_rpc::RpcHandler>,
    )
    .expect("start TLS server");

    let conn = ClientConn::connect(
        server.addr(),
        ClientConnectConfig {
            tls: Some(cli_tls),
            tls_server_name: "localhost".to_owned(),
            ..ClientConnectConfig::default()
        },
    )
    .expect("connect TLS client");
    let client = Arc::new(EdgeServiceClient::new(conn));

    let mut handles = Vec::new();
    for worker in 0..32u32 {
        let c = Arc::clone(&client);
        handles.push(thread::spawn(move || {
            for iter in 0..10u32 {
                let name = format!("tls32-w{worker}-i{iter}-{}", "z".repeat(256));
                let resp = c
                    .create_sandbox(&mk_create_req(&name), &auth_opts())
                    .expect("tls32 create");
                let rec = c
                    .get_sandbox(
                        &GetSandboxRequest {
                            job_shard: resp.job_shard,
                            job_seq: resp.job_seq,
                        },
                        &auth_opts(),
                    )
                    .expect("tls32 get");
                assert_eq!(rec.name, name);
                let term = c
                    .terminate_sandbox(
                        &TerminateSandboxRequest {
                            job_shard: resp.job_shard,
                            job_seq: resp.job_seq,
                            grace_ms: 1000,
                        },
                        &auth_opts(),
                    )
                    .expect("tls32 terminate");
                assert_eq!(term.status, 1);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    drop(client);
    drop(server);
}

#[test]
fn rapid_tls13_reconnect_stress_rust_and_python() {
    let mat = generate_ephemeral_localhost_tls();
    let srv_tls =
        build_server_tls_config(&mat.server_cert_pem, &mat.server_key_pem).expect("srv tls");
    let cli_tls = build_client_tls_config(&mat.ca_cert_pem).expect("cli tls");

    let handler = ConformanceHandler::new(true);
    let server = RvrpServer::start(
        RvrpServerConfig {
            tls: Some(srv_tls),
            ..RvrpServerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn rvisor_rpc::RpcHandler>,
    )
    .expect("start TLS server");

    for i in 0..60u32 {
        let conn = ClientConn::connect(
            server.addr(),
            ClientConnectConfig {
                tls: Some(Arc::clone(&cli_tls)),
                tls_server_name: "localhost".to_owned(),
                ..ClientConnectConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("Rust rapid TLS connect cycle {i} failed: {e:?}"));
        conn.ping(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("Rust rapid TLS ping cycle {i} failed: {e:?}"));
        let cli = EdgeServiceClient::new(conn);
        let r = cli
            .create_sandbox(&mk_create_req(&format!("rapid-rs-{i}")), &auth_opts())
            .unwrap_or_else(|e| panic!("Rust rapid TLS create cycle {i} failed: {e:?}"));
        assert_eq!(r.job_shard, 1);
    }

    let py_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python");
    let ca_pem = String::from_utf8(mat.ca_cert_pem).unwrap();
    let script = r#"
import os, sys
sys.path.insert(0, os.environ["RVRPC_PY_DIR"])
import rvrpc_runtime as rt
import rvisor_edge_rvrpc as edge

addr = os.environ["RVRPC_ADDR"]
token = os.environ["RVRPC_TOKEN"]
ca_pem = os.environ["RVRPC_CA_PEM"]

for i in range(60):
    with rt.RvrpClientConn(addr, ca_cert_pem=ca_pem, server_hostname="localhost") as conn:
        assert conn.negotiated_version == 2
        assert conn.ping() < 2.0
        cli = edge.EdgeServiceClient(conn, auth_token=token)
        resp = cli.create_sandbox(edge.CreateSandboxRequest(
            request_id=b"\x11"*16,
            spec_digest=b"\x22"*32,
            image_digest=b"\x33"*32,
            tier=edge.JobTier.SPOT,
            preemption=edge.PreemptionOutcome.MOVE,
            wait_ready=True,
            cpu_millis=100,
            memory_mib=128,
            name=f"rapid-py-{i}",
        ))
        assert resp.job_shard == 1
print("RAPID_PY_TLS_OK")
"#;
    let out = Command::new("python3")
        .arg("-c")
        .arg(script)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("RVRPC_PY_DIR", &py_dir)
        .env("RVRPC_ADDR", server.addr().to_string())
        .env("RVRPC_TOKEN", AUTH_TOKEN)
        .env("RVRPC_CA_PEM", &ca_pem)
        .output()
        .expect("spawn python3 rapid TLS stress");
    assert!(
        out.status.success(),
        "Python rapid TLS reconnect stress failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("RAPID_PY_TLS_OK"));

    drop(server);
}

struct XorShift64(u64);
impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

#[test]
fn deterministic_frame_and_codec_decoder_fuzz_50k() {
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
    let mut buf = Vec::with_capacity(512);
    let valid_types = [
        FRAME_HELLO,
        FRAME_OPEN,
        FRAME_DATA,
        FRAME_END_STREAM,
        FRAME_WINDOW_UPDATE,
        FRAME_CANCEL,
        FRAME_PING,
        FRAME_GOAWAY,
    ];

    for iter in 0..50_000u32 {
        let len = (rng.next_u64() as usize) % 256;
        buf.resize(len, 0);
        rng.fill(&mut buf);

        if iter % 2 == 0 && buf.len() >= FRAME_HEADER_LEN {
            buf[0] = valid_types[(rng.next_u64() as usize) % valid_types.len()];
            buf[1] &= 0x7F;
            let plen = ((rng.next_u64() as usize) % 128) as u32;
            buf[8..12].copy_from_slice(&plen.to_le_bytes());
            if matches!(buf[0], FRAME_HELLO | FRAME_PING | FRAME_GOAWAY) {
                buf[4..8].copy_from_slice(&0u32.to_le_bytes());
            } else if buf[4..8] == [0, 0, 0, 0] {
                buf[4..8].copy_from_slice(&1u32.to_le_bytes());
            }
        }

        if let Ok(hdr) = FrameHeader::decode_slice(&buf) {
            let _ = hdr.validate(64 * 1024);
            let _ = hdr.validate(MAX_HARD_FRAME_PAYLOAD as usize);
        }
        let mut pos = 0usize;
        for _ in 0..8 {
            match RawFrame::try_decode(&buf, &mut pos, 64 * 1024) {
                Ok(Some(frame)) => {
                    match frame.header.frame_type {
                        FRAME_HELLO => {
                            let _ = HelloPayload::decode(&frame.payload);
                        }
                        FRAME_OPEN => {
                            let _ =
                                decode_open_payload_with_flags(frame.header.flags, &frame.payload);
                        }
                        FRAME_END_STREAM => {
                            let _ = decode_end_stream_payload(frame.header.flags, &frame.payload);
                        }
                        _ => {}
                    }
                    let mut re = Vec::new();
                    frame.encode_into(&mut re);
                    let mut rpos = 0;
                    let back = RawFrame::try_decode(&re, &mut rpos, 64 * 1024)
                        .expect("re-decoded frame must be valid")
                        .expect("complete frame");
                    assert_eq!(back, frame);
                }
                Ok(None) | Err(_) => break,
            }
        }

        let _ = HelloPayload::decode(&buf);
        let flags = buf.first().copied().unwrap_or(0);
        let _ = decode_open_payload_with_flags(flags, &buf);
        let _ = decode_end_stream_payload(flags, &buf);
        let _ = CreateSandboxRequest::decode(&buf);
        let _ = CreateSandboxResponse::decode(&buf);
        let _ = GetSandboxRequest::decode(&buf);
        let _ = SandboxRecord::decode(&buf);
        let _ = ListSandboxesRequest::decode(&buf);
        let _ = ListSandboxesResponse::decode(&buf);
        let _ = TerminateSandboxRequest::decode(&buf);
        let _ = TerminateSandboxResponse::decode(&buf);
        let _ = ExecStreamRequest::decode(&buf);
        let _ = ExecStreamChunk::decode(&buf);
    }

    let huge = FrameHeader {
        frame_type: FRAME_DATA,
        flags: 0,
        method_id: 0,
        stream_id: 1,
        payload_len: MAX_HARD_FRAME_PAYLOAD + 1,
        aux: 0,
    };
    assert_eq!(
        huge.validate(MAX_HARD_FRAME_PAYLOAD as usize)
            .unwrap_err()
            .code,
        StatusCode::ResourceExhausted
    );
    let bad_flags = FrameHeader {
        frame_type: FRAME_DATA,
        flags: 0x80,
        method_id: 0,
        stream_id: 1,
        payload_len: 0,
        aux: 0,
    };
    assert_eq!(
        bad_flags.validate(4096).unwrap_err().code,
        StatusCode::InvalidArgument
    );
    let bad_sid = FrameHeader {
        frame_type: FRAME_OPEN,
        flags: 0,
        method_id: 1,
        stream_id: 0,
        payload_len: 0,
        aux: 1000,
    };
    assert_eq!(
        bad_sid.validate(4096).unwrap_err().code,
        StatusCode::InvalidArgument
    );
}

#[test]
fn generated_edge_stubs_match_schema_byte_for_byte() {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let schema_raw = std::fs::read_to_string(crate_dir.join("schema/rvisor_edge.toml"))
        .expect("read schema/rvisor_edge.toml");
    let schema = codegen::parse_schema(&schema_raw).expect("parse schema");

    let expected_rust = codegen::emit_rust(&schema);
    let actual_rust = std::fs::read_to_string(crate_dir.join("src/edge.rs")).expect("read edge.rs");
    assert_eq!(
        actual_rust, expected_rust,
        "src/edge.rs is out of sync with schema/rvisor_edge.toml — re-run rvrpc-codegen"
    );

    let expected_py = codegen::emit_python(&schema);
    let actual_py = std::fs::read_to_string(crate_dir.join("python/rvisor_edge_rvrpc.py"))
        .expect("read rvisor_edge_rvrpc.py");
    assert_eq!(
        actual_py, expected_py,
        "python/rvisor_edge_rvrpc.py is out of sync with schema/rvisor_edge.toml — re-run rvrpc-codegen"
    );
}
