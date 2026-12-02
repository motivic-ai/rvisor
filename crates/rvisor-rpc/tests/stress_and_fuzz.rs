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
    CURRENT_PROTOCOL_VERSION, CallOptions, ClientConn, ClientConnectConfig, FLAG_ACK,
    FLAG_END_STREAM, FLAG_HALF_CLOSE, FRAME_CANCEL, FRAME_DATA, FRAME_END_STREAM, FRAME_GOAWAY,
    FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FRAME_PING, FRAME_WINDOW_UPDATE, FrameHeader,
    HelloPayload, MAX_HARD_FRAME_PAYLOAD, MIN_PROTOCOL_VERSION, RawFrame, RecvItem, RequestContext,
    RpcError, RpcHandler, RvrpServer, RvrpServerConfig, ServerStream, StatusCode, SyncClientConn,
    build_client_tls_config, build_server_tls_config, decode_end_stream_payload,
    decode_open_payload_with_flags, encode_open_payload,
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
                let mut st = match client
                    .open_stream_exec(&auth_opts().with_deadline(Duration::from_secs(2)))
                {
                    Ok(st) => st,
                    Err(e) => {
                        assert_eq!(
                            e.code,
                            StatusCode::Unavailable,
                            "cut={cut_bytes} open_stream_exec yielded {e:?} instead of Unavailable"
                        );
                        drop(proxy);
                        continue;
                    }
                };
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
fn sandbox_record_requires_a_known_exit_reason_byte() {
    use rvisor_rpc::edge::SandboxExitReason::{Exited, Failed, Killed, Moved, None, Signaled};

    let mut wire = vec![0; 94];
    wire[..4].copy_from_slice(&90u32.to_le_bytes());
    for (byte, reason) in [
        (0, None),
        (1, Exited),
        (2, Signaled),
        (3, Moved),
        (4, Killed),
        (5, Failed),
    ] {
        wire[93] = byte;
        let record = SandboxRecord::decode(&wire).unwrap();
        assert_eq!(record.exit_reason, reason);
        assert_eq!(record.encode(), wire);
    }
    wire[93] = 6;
    assert!(SandboxRecord::decode(&wire).is_err());
    wire.pop();
    wire[..4].copy_from_slice(&89u32.to_le_bytes());
    assert!(SandboxRecord::decode(&wire).is_err());
}

#[test]
fn restore_reply_contains_one_length_prefixed_sandbox_record() {
    use rvisor_rpc::edge::RestoreSandboxResponse;
    let mut wire = vec![0; 99];
    wire[..4].copy_from_slice(&95u32.to_le_bytes());
    wire[4] = 1;
    wire[5..9].copy_from_slice(&90u32.to_le_bytes());
    let reply = RestoreSandboxResponse::decode(&wire).unwrap();
    assert!(reply.deduplicated);
    assert_eq!(reply.sandbox, SandboxRecord::decode(&wire[5..]).unwrap());
    assert_eq!(reply.encode(), wire);
    wire[5] += 1;
    assert!(RestoreSandboxResponse::decode(&wire).is_err());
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

#[test]
fn adversarial_python_decoder_and_runtime_hardening() {
    let handler = ConformanceHandler::new(true);
    let mut server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start server");

    let py_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python");
    let script = r#"
import struct, sys, time
sys.path.insert(0, sys.argv[1])
from rvrpc_runtime import RvrpClientConn, encode_open_payload, RvrpError, StatusCode
from rvisor_edge_rvrpc import (
    CreateSandboxRequest,
    EdgeServiceClient,
    ExecStreamChunk,
    JobTier,
    ListSandboxesResponse,
    PreemptionOutcome,
    RestoreSandboxResponse,
)

def assert_raises_value_error(fn, label):
    try:
        fn()
    except ValueError:
        return
    raise AssertionError(f"expected ValueError for {label}")

# 1. Blocking #1: ExecStreamChunk length-prefix overshoot (0xFFFFFFFF on 8-byte body)
assert_raises_value_error(
    lambda: ExecStreamChunk.decode(struct.pack("<III", 8, 42, 0xFFFFFFFF)),
    "ExecStreamChunk 4GiB length overshoot",
)

# 2. Blocking #1: envelope body_len clamping (claims body_len=4 with 100 trailing bytes)
assert_raises_value_error(
    lambda: CreateSandboxRequest.decode(struct.pack("<I", 4) + b"\x00" * 100),
    "CreateSandboxRequest truncated body_len with trailing garbage",
)

# 3. Blocking #1: nested list<T> count amplification inside ListSandboxesResponse
assert_raises_value_error(
    lambda: ListSandboxesResponse.decode(struct.pack("<II", 404, 80) + b"\x00" * 400),
    "ListSandboxesResponse nested list amplification",
)

wire = struct.pack("<IBI", 95, 1, 90) + bytes(90)
reply = RestoreSandboxResponse.decode(wire)
assert reply.deduplicated and reply.sandbox.encode() == wire[5:]
assert reply.encode() == wire
assert_raises_value_error(
    lambda: RestoreSandboxResponse.decode(struct.pack("<IBI", 95, 1, 91) + bytes(91)),
    "nested sandbox extends past restore body_len",
)

# 4. Blocking #1: invalid bool byte (2 instead of 0/1)
good = CreateSandboxRequest(
    request_id=b"\x11" * 16,
    spec_digest=b"\x22" * 32,
    image_digest=b"\x33" * 32,
    tier=JobTier.ON_DEMAND,
    preemption=PreemptionOutcome.MOVE,
    wait_ready=True,
    cpu_millis=500,
    memory_mib=256,
    name="ok",
).encode()
bad_bool = bytearray(good)
# 4(body_len) + 16(request_id) + 32(spec_digest) + 32(image_digest) + 1(tier) + 1(preemption) = 86
bad_bool[86] = 2
assert_raises_value_error(
    lambda: CreateSandboxRequest.decode(bytes(bad_bool)),
    "CreateSandboxRequest invalid bool byte",
)

# 5. Blocking #1: encode() rejects invalid fixed-length bytes with ValueError even under python3 -O
assert_raises_value_error(
    lambda: CreateSandboxRequest(
        request_id=b"short",
        spec_digest=b"\x22" * 32,
        image_digest=b"\x33" * 32,
        tier=JobTier.ON_DEMAND,
        preemption=PreemptionOutcome.MOVE,
        wait_ready=True,
        cpu_millis=500,
        memory_mib=256,
        name="bad",
    ).encode(),
    "CreateSandboxRequest short request_id under -O",
)

# 6. Blocking #4: encode_open_payload rejects > 65535 auth/metadata and > 128 entries
for label, args in [
    ("auth > u16", ("a" * 65536, None)),
    ("meta count > 128", (None, [(f"k{i}", "v") for i in range(129)])),
    ("meta key > u16", (None, [("k" * 65536, "v")])),
    ("meta val > u16", (None, [("k", "v" * 65536)])),
]:
    try:
        encode_open_payload(*args)
        raise AssertionError(f"expected InvalidArgument for {label}")
    except RvrpError as e:
        assert e.code == StatusCode.INVALID_ARGUMENT, f"{label}: got {e}"

# 7. Blocking #7: ClientStream.recv_next() returns None immediately on repeat calls after EndOk
conn = RvrpClientConn(sys.argv[2])
try:
    st = conn.open_stream(1, auth_token=sys.argv[3], deadline_ms=2000)
    st.send(good)
    st.close_send()
    first = st.recv_next()
    assert first is not None and len(first) > 0
    t0 = time.monotonic()
    second = st.recv_next()
    elapsed = time.monotonic() - t0
    assert second is None, f"expected None, got {second!r}"
    assert elapsed < 0.5, f"second recv_next blocked for {elapsed:.3f}s"
finally:
    conn.close()
print("PY_ADVERSARIAL_OK")
"#;

    // Run with -B -O to prove encode() validation does NOT rely on strippable `assert`
    // and never writes `__pycache__/*.pyc` into the source tree.
    let out = Command::new("python3")
        .args(["-B", "-O", "-c", script])
        .arg(&py_dir)
        .arg(server.addr().to_string())
        .arg(AUTH_TOKEN)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("spawn python3 -B -O adversarial checks");
    assert!(
        out.status.success(),
        "python3 -O adversarial check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("PY_ADVERSARIAL_OK"));
    server.shutdown();
}

fn send_raw_frame(stream: &mut TcpStream, hdr: FrameHeader, payload: &[u8]) {
    stream.write_all(&hdr.encode()).expect("write frame header");
    if !payload.is_empty() {
        stream.write_all(payload).expect("write frame payload");
    }
    stream.flush().expect("flush raw frame");
}

fn read_raw_frame(stream: &mut TcpStream) -> Option<RawFrame> {
    let mut hdr_bytes = [0u8; FRAME_HEADER_LEN];
    if stream.read_exact(&mut hdr_bytes).is_err() {
        return None;
    }
    let hdr = FrameHeader::decode(&hdr_bytes);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if !payload.is_empty() && stream.read_exact(&mut payload).is_err() {
        return None;
    }
    Some(RawFrame {
        header: hdr,
        payload,
    })
}

fn raw_hello_handshake(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).expect("connect raw");
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    let hello = HelloPayload {
        min_version: MIN_PROTOCOL_VERSION,
        max_version: CURRENT_PROTOCOL_VERSION,
        max_message_bytes: 64 * 1024,
        initial_stream_window: 64 * 1024,
        initial_conn_window: 128 * 1024,
    }
    .encode();
    send_raw_frame(
        &mut s,
        FrameHeader {
            frame_type: FRAME_HELLO,
            flags: 0,
            method_id: 0,
            stream_id: 0,
            payload_len: hello.len() as u32,
            aux: 0,
        },
        &hello,
    );
    let ack = read_raw_frame(&mut s).expect("read HELLO ACK");
    assert_eq!(ack.header.frame_type, FRAME_HELLO);
    assert_ne!(ack.header.flags & FLAG_ACK, 0);
    s
}

fn assert_server_rejects_connection(stream: &mut TcpStream, label: &str) {
    // Server must either send GOAWAY and close or close immediately.
    let mut buf = [0u8; 64];
    let mut saw_goaway = false;
    for _ in 0..4 {
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if n >= FRAME_HEADER_LEN && buf[0] == FRAME_GOAWAY {
                    saw_goaway = true;
                }
            }
            Err(_) => return,
        }
    }
    assert!(saw_goaway, "{label}: server did not close or send GOAWAY");
}

#[test]
fn adversarial_server_wire_validation_and_limits() {
    let handler = ConformanceHandler::new(true);
    let mut server = RvrpServer::start(
        RvrpServerConfig {
            max_message_bytes: 2048,
            ..RvrpServerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start server");

    // 1. Pre-HELLO FRAME_OPEN must be rejected.
    {
        let mut s = TcpStream::connect(server.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        send_raw_frame(
            &mut s,
            FrameHeader {
                frame_type: FRAME_OPEN,
                flags: FLAG_HALF_CLOSE,
                method_id: 1,
                stream_id: 1,
                payload_len: 0,
                aux: 1000,
            },
            &[],
        );
        assert_server_rejects_connection(&mut s, "pre-HELLO OPEN");
    }

    // 2. Client HELLO with FLAG_ACK set must be rejected.
    {
        let mut s = TcpStream::connect(server.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let hello = HelloPayload {
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 2048,
            initial_stream_window: 64 * 1024,
            initial_conn_window: 128 * 1024,
        }
        .encode();
        send_raw_frame(
            &mut s,
            FrameHeader {
                frame_type: FRAME_HELLO,
                flags: FLAG_ACK,
                method_id: 0,
                stream_id: 0,
                payload_len: hello.len() as u32,
                aux: 0,
            },
            &hello,
        );
        assert_server_rejects_connection(&mut s, "client HELLO(ACK)");
    }

    // 3. Duplicate HELLO after handshake must be rejected.
    {
        let mut s = raw_hello_handshake(server.addr());
        let hello = HelloPayload {
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 2048,
            initial_stream_window: 64 * 1024,
            initial_conn_window: 128 * 1024,
        }
        .encode();
        send_raw_frame(
            &mut s,
            FrameHeader {
                frame_type: FRAME_HELLO,
                flags: 0,
                method_id: 0,
                stream_id: 0,
                payload_len: hello.len() as u32,
                aux: 0,
            },
            &hello,
        );
        assert_server_rejects_connection(&mut s, "duplicate HELLO");
    }

    // 4. Unknown reserved flags bit (0x80) must be rejected.
    {
        let mut s = raw_hello_handshake(server.addr());
        send_raw_frame(
            &mut s,
            FrameHeader {
                frame_type: FRAME_PING,
                flags: 0x80,
                method_id: 0,
                stream_id: 0,
                payload_len: 0,
                aux: 1,
            },
            &[],
        );
        assert_server_rejects_connection(&mut s, "unknown flags 0x80");
    }

    // 5. Non-inline unary request accumulating > max_message_bytes yields ResourceExhausted.
    {
        let mut s = raw_hello_handshake(server.addr());
        let meta = encode_open_payload(&CallOptions::with_auth(AUTH_TOKEN), None).unwrap();
        send_raw_frame(
            &mut s,
            FrameHeader {
                frame_type: FRAME_OPEN,
                flags: 0,
                method_id: 1,
                stream_id: 1,
                payload_len: meta.len() as u32,
                aux: 2000,
            },
            &meta,
        );
        // Send three 1024-byte DATA frames (3072 > 2048 max_message_bytes).
        let chunk = vec![0xAA; 1024];
        for _ in 0..3 {
            send_raw_frame(
                &mut s,
                FrameHeader {
                    frame_type: FRAME_DATA,
                    flags: 0,
                    method_id: 0,
                    stream_id: 1,
                    payload_len: chunk.len() as u32,
                    aux: 0,
                },
                &chunk,
            );
        }
        // Read frames until we see END_STREAM with ResourceExhausted.
        let mut saw_resource_exhausted = false;
        for _ in 0..8 {
            if let Some(frame) = read_raw_frame(&mut s) {
                if frame.header.frame_type == FRAME_END_STREAM && frame.header.stream_id == 1 {
                    let _ = decode_end_stream_payload(frame.header.flags, &frame.payload)
                        .expect("decode END_STREAM");
                    assert_eq!(
                        StatusCode::from_u32(frame.header.aux),
                        StatusCode::ResourceExhausted
                    );
                    saw_resource_exhausted = true;
                    break;
                }
            } else {
                break;
            }
        }
        assert!(
            saw_resource_exhausted,
            "expected ResourceExhausted for oversized non-inline unary accumulation"
        );
    }

    // 6. Rust encode_open_payload rejects oversized auth/metadata and > 128 entries.
    assert_eq!(
        encode_open_payload(&CallOptions::with_auth("a".repeat(70_000)), None)
            .unwrap_err()
            .code,
        StatusCode::InvalidArgument
    );
    let mut too_many = CallOptions::default();
    for i in 0..129 {
        too_many.metadata.push((format!("k{i}"), "v".to_owned()));
    }
    assert_eq!(
        encode_open_payload(&too_many, None).unwrap_err().code,
        StatusCode::InvalidArgument
    );

    // 7. codegen::parse_schema rejects duplicate and zero method IDs.
    let dup_schema = r#"
[service]
name = "Dup"
[[method]]
id = 1
name = "A"
kind = "unary"
request = "M"
response = "M"
[[method]]
id = 1
name = "B"
kind = "unary"
request = "M"
response = "M"
[[message]]
name = "M"
fields = [{ name = "x", type = "u32" }]
"#;
    assert!(codegen::parse_schema(dup_schema).is_err());

    let zero_schema = r#"
[service]
name = "Zero"
[[method]]
id = 0
name = "A"
kind = "unary"
request = "M"
response = "M"
[[message]]
name = "M"
fields = [{ name = "x", type = "u32" }]
"#;
    assert!(codegen::parse_schema(zero_schema).is_err());

    server.shutdown();
}

struct SyncTestHandler {
    delay_ms: u64,
    multi_frame_reply: bool,
}

impl RpcHandler for SyncTestHandler {
    fn handle_unary(&self, ctx: &RequestContext, req: &[u8]) -> Result<Vec<u8>, RpcError> {
        if self.delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.delay_ms));
        }
        let mut out = req.to_vec();
        out.extend_from_slice(&ctx.stream_id.to_le_bytes());
        Ok(out)
    }

    fn handle_stream(
        &self,
        _ctx: &RequestContext,
        stream: &mut ServerStream,
    ) -> Result<(), RpcError> {
        if self.multi_frame_reply {
            let _ = stream.recv_next();
            stream.send_data(b"part1-")?;
            stream.send_data(b"part2-")?;
            stream.send_data(b"part3")?;
            Ok(())
        } else {
            Err(RpcError::new(StatusCode::Unimplemented, "unused"))
        }
    }
}

#[test]
fn adversarial_sync_client_tls_rejection_deadline_multiframe_and_goaway() {
    let tls = generate_ephemeral_localhost_tls();
    let client_tls = build_client_tls_config(&tls.ca_cert_pem).expect("build client tls");
    let mut server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::new(SyncTestHandler {
            delay_ms: 0,
            multi_frame_reply: true,
        }),
    )
    .expect("start server");

    // 1. SyncClientConn::connect rejects TLS config instead of silently downgrading.
    let err = SyncClientConn::connect(
        server.addr(),
        ClientConnectConfig {
            tls: Some(client_tls),
            tls_server_name: "localhost".to_owned(),
            ..ClientConnectConfig::default()
        },
    )
    .err()
    .expect("SyncClientConn must reject TLS config");
    assert_eq!(err.code, StatusCode::InvalidArgument);

    // 2. SyncClientConn accumulates multi-frame DATA replies cleanly.
    let mut sync_conn =
        SyncClientConn::connect(server.addr(), ClientConnectConfig::default()).expect("connect");
    // Use non-streaming unary path first (sanity check).
    let opts = CallOptions::default().with_deadline(Duration::from_secs(2));
    let reply = sync_conn
        .call_unary_slice(1, b"hello", &opts)
        .expect("unary ok");
    assert_eq!(&reply[..5], b"hello");

    // 3. Slow server triggers DeadlineExceeded on SyncClientConn.
    let mut slow_server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::new(SyncTestHandler {
            delay_ms: 400,
            multi_frame_reply: false,
        }),
    )
    .expect("start slow server");
    let mut slow_conn = SyncClientConn::connect(slow_server.addr(), ClientConnectConfig::default())
        .expect("connect slow");
    let slow_err = slow_conn
        .call_unary_slice(
            1,
            b"slow",
            &CallOptions::default().with_deadline(Duration::from_millis(60)),
        )
        .expect_err("expected DeadlineExceeded");
    assert_eq!(slow_err.code, StatusCode::DeadlineExceeded);

    // 4. Accepted in-flight stream completes cleanly even when server sends GOAWAY mid-call.
    let mut slow_server2 = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::new(SyncTestHandler {
            delay_ms: 120,
            multi_frame_reply: false,
        }),
    )
    .expect("start slow server 2");
    let drain_conn = SyncClientConn::connect(slow_server2.addr(), ClientConnectConfig::default())
        .expect("connect drain");
    let drain_thread = thread::spawn(move || {
        let mut c = drain_conn;
        c.call_unary_slice(
            1,
            b"inflight",
            &CallOptions::default().with_deadline(Duration::from_secs(2)),
        )
        .map(|s| s.to_vec())
    });
    thread::sleep(Duration::from_millis(25));
    slow_server2.initiate_graceful_drain();
    let inflight = drain_thread
        .join()
        .expect("join drain thread")
        .expect("accepted in-flight call must succeed across GOAWAY");
    assert_eq!(&inflight[..8], b"inflight");

    // 5. Mock server returning 2 DATA frames + END_STREAM(OK) verifies multi-frame accumulation.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_handle = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let hello = read_raw_frame(&mut sock).unwrap();
        assert_eq!(hello.header.frame_type, FRAME_HELLO);
        let ack = HelloPayload {
            min_version: CURRENT_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 64 * 1024,
            initial_stream_window: 64 * 1024,
            initial_conn_window: 128 * 1024,
        }
        .encode();
        send_raw_frame(
            &mut sock,
            FrameHeader {
                frame_type: FRAME_HELLO,
                flags: FLAG_ACK,
                method_id: 0,
                stream_id: 0,
                payload_len: ack.len() as u32,
                aux: 0,
            },
            &ack,
        );
        let open = read_raw_frame(&mut sock).unwrap();
        assert_eq!(open.header.frame_type, FRAME_OPEN);
        let sid = open.header.stream_id;
        send_raw_frame(
            &mut sock,
            FrameHeader {
                frame_type: FRAME_DATA,
                flags: 0,
                method_id: 0,
                stream_id: sid,
                payload_len: 6,
                aux: 0,
            },
            b"chunk1",
        );
        send_raw_frame(
            &mut sock,
            FrameHeader {
                frame_type: FRAME_DATA,
                flags: FLAG_END_STREAM,
                method_id: 0,
                stream_id: sid,
                payload_len: 6,
                aux: 0,
            },
            b"chunk2",
        );
    });
    let mut multi_conn =
        SyncClientConn::connect(mock_addr, ClientConnectConfig::default()).expect("connect mock");
    let combined = multi_conn
        .call_unary_slice(1, b"req", &opts)
        .expect("multi-frame reply");
    assert_eq!(combined, b"chunk1chunk2");
    mock_handle.join().unwrap();

    server.shutdown();
    slow_server.shutdown();
    slow_server2.shutdown();
}

#[test]
fn adversarial_tls12_client_rejected_by_tls13_only_server() {
    let tls = generate_ephemeral_localhost_tls();
    let server_tls =
        build_server_tls_config(&tls.server_cert_pem, &tls.server_key_pem).expect("server tls");
    let handler = ConformanceHandler::new(true);
    let mut server = RvrpServer::start(
        RvrpServerConfig {
            tls: Some(server_tls),
            ..RvrpServerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start tls13 server");

    // Build a rustls client restricted exclusively to TLS 1.2.
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls::pki_types::CertificateDer::pem_slice_iter(&tls.ca_cert_pem)
            .collect::<Result<_, _>>()
            .expect("parse ca pem");
    for c in certs {
        roots.add(c).expect("add root");
    }
    let tls12_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS12])
        .expect("tls12 version")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );

    let mut tcp = TcpStream::connect(server.addr()).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    let sni = rustls_pki_types::ServerName::try_from("localhost".to_owned()).unwrap();
    let mut conn = rustls::ClientConnection::new(tls12_cfg, sni).expect("client conn");
    let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
    let mut buf = [0u8; 16];
    let res = stream
        .write_all(b"ping")
        .and_then(|_| stream.read(&mut buf));
    assert!(
        res.is_err(),
        "TLS 1.2 client handshake MUST fail against TLS 1.3-only RvrpServer"
    );
    server.shutdown();
}

#[test]
fn adversarial_flow_control_unary_and_cancelled_streams_do_not_leak_window() {
    let handler = ConformanceHandler::new(true);
    // Tiny windows so any leaked credit immediately stalls subsequent RPCs!
    let mut server = RvrpServer::start(
        RvrpServerConfig {
            initial_stream_window: 8 * 1024,
            initial_conn_window: 16 * 1024,
            ..RvrpServerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start tight-window server");

    let conn = ClientConn::connect(
        server.addr(),
        ClientConnectConfig {
            initial_stream_window: 8 * 1024,
            initial_conn_window: 16 * 1024,
            ..ClientConnectConfig::default()
        },
    )
    .expect("connect");
    let client = EdgeServiceClient::new(conn);

    // 1. 40 unary RPCs (~120 bytes reply each, plus larger ListSandboxes replies > 16 KiB total)
    for i in 0..40 {
        let _ = client
            .create_sandbox(&mk_create_req(&format!("fc-unary-{i}")), &auth_opts())
            .expect("unary create must never stall on window credit");
    }
    for _ in 0..10 {
        let listed = client
            .list_sandboxes(&ListSandboxesRequest { limit: 40 }, &auth_opts())
            .expect("large unary list must never stall on window credit");
        assert!(listed.sandboxes.len() >= 40);
    }

    // 2. Cancel 12 streaming RPCs mid-flight while server streams 4 KiB chunks (> 16 KiB conn_window).
    for _ in 0..12 {
        let mut st = client
            .open_stream_exec(&auth_opts())
            .expect("open_stream_exec");
        st.send(
            &ExecStreamRequest {
                job_shard: 1,
                job_seq: 1,
                chunk_count: 8,
                chunk_bytes: 2048,
                delay_ms: 2,
                stdin_chunk: Vec::new(),
            }
            .encode(),
        )
        .expect("send exec req");
        let _ = st.recv_next();
        st.cancel();
    }

    // 3. After cancelled streams, a full 24 KiB streaming RPC must still complete cleanly
    //    (proving cancelled in-flight DATA returned its connection window credit!).
    let mut final_st = client
        .open_stream_exec(&auth_opts())
        .expect("final open_stream_exec");
    final_st
        .send(
            &ExecStreamRequest {
                job_shard: 1,
                job_seq: 1,
                chunk_count: 12,
                chunk_bytes: 2048,
                delay_ms: 0,
                stdin_chunk: Vec::new(),
            }
            .encode(),
        )
        .expect("send final exec req");
    final_st.close_send().expect("close_send");
    let mut chunks = 0usize;
    loop {
        match final_st.recv_next().expect("recv_next") {
            RecvItem::Data(_) => chunks += 1,
            RecvItem::DataAndEndOk(_) => {
                chunks += 1;
                break;
            }
            RecvItem::EndOk => break,
        }
    }
    assert_eq!(chunks, 12);

    server.shutdown();
}

#[test]
fn adversarial_server_shutdown_under_rapid_connects_never_deadlocks() {
    let handler = ConformanceHandler::new(true);
    for _ in 0..10 {
        let mut server = RvrpServer::start(
            RvrpServerConfig::default(),
            Arc::clone(&handler) as Arc<dyn RpcHandler>,
        )
        .expect("start server");
        let addr = server.addr();
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for _ in 0..6 {
            let stop_c = Arc::clone(&stop);
            threads.push(thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(50));
                }
            }));
        }
        thread::sleep(Duration::from_millis(15));
        // Must never deadlock even when connections race with shutdown().
        server.shutdown();
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
    }
}
