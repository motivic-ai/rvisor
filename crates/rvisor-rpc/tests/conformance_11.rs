#![forbid(unsafe_code)]

//! 11-property conformance suite for `rvisor-rpc` (`RVRP`), running by default
//! in `cargo test -p rvisor-rpc` across:
//! 1. Rust client -> Rust server (plaintext TCP)
//! 2. Rust client -> Rust server (`rustls` TLS 1.3)
//! 3. Pure-Python stdlib client -> Rust server (plaintext TCP & TLS 1.3)

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use common::{
    AUTH_TOKEN, ConformanceHandler, OP_DATA_ERROR_DETAILS, OP_RING_APPEND, OP_RING_FETCH,
    generate_ephemeral_localhost_tls,
};
use rvisor_rpc::edge::{
    CreateSandboxRequest, EdgeServiceClient, ExecStreamChunk, ExecStreamRequest, GetSandboxRequest,
    JobTier, ListSandboxesRequest, PreemptionOutcome, TerminateSandboxRequest,
};
use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, FLAG_DURABLE, FLAG_NO_META, FLAG_STALE_OK,
    RecvItem, RvrpServer, RvrpServerConfig, StatusCode, SyncClientConn, WireBuf, WireCursor,
    build_client_tls_config, build_server_tls_config, data_method_id,
};

fn auth_opts() -> CallOptions {
    CallOptions::with_auth(AUTH_TOKEN).with_deadline(Duration::from_secs(5))
}

fn mk_create_req(name: &str, tier: JobTier) -> CreateSandboxRequest {
    CreateSandboxRequest {
        request_id: [0x11; 16],
        spec_digest: [0x22; 32],
        image_digest: [0x33; 32],
        tier,
        preemption: PreemptionOutcome::Move,
        wait_ready: true,
        cpu_millis: 1000,
        memory_mib: 512,
        name: name.to_owned(),
    }
}

fn run_rust_11_properties(use_tls: bool) {
    let tls = if use_tls {
        let m = generate_ephemeral_localhost_tls();
        let srv =
            build_server_tls_config(&m.server_cert_pem, &m.server_key_pem).expect("server TLS");
        let cli = build_client_tls_config(&m.ca_cert_pem).expect("client TLS");
        Some((srv, cli))
    } else {
        None
    };

    let handler = ConformanceHandler::new(true);
    let srv_cfg = RvrpServerConfig {
        max_message_bytes: 64 * 1024,
        initial_stream_window: 16 * 1024,
        initial_conn_window: 64 * 1024,
        tls: tls.as_ref().map(|(s, _)| Arc::clone(s)),
        ..RvrpServerConfig::default()
    };
    let server = RvrpServer::start(
        srv_cfg,
        Arc::clone(&handler) as Arc<dyn rvisor_rpc::RpcHandler>,
    )
    .expect("start server");

    let mk_client_cfg = || ClientConnectConfig {
        max_message_bytes: 64 * 1024,
        initial_stream_window: 16 * 1024,
        initial_conn_window: 64 * 1024,
        tls: tls.as_ref().map(|(_, c)| Arc::clone(c)),
        tls_server_name: "localhost".to_owned(),
        ..ClientConnectConfig::default()
    };

    let conn = ClientConn::connect(server.addr(), mk_client_cfg()).expect("connect");
    assert_eq!(conn.negotiated_version(), 2);
    let client = Arc::new(EdgeServiceClient::new(conn));

    // --- P1: Unary CRUD + Multiplexing (16 concurrent interleaved streams on 1 conn) ---
    let created = client
        .create_sandbox(
            &mk_create_req("alpine-primary", JobTier::OnDemand),
            &auth_opts().with_meta("x-trace-id", "trace-p1"),
        )
        .expect("create_sandbox");
    let (job_shard, job_seq) = (created.job_shard, created.job_seq);

    // P7 metadata verification
    assert!(
        handler
            .last_meta_seen
            .lock()
            .unwrap()
            .iter()
            .any(|(k, v)| k == "x-trace-id" && v == "trace-p1")
    );

    let got = client
        .get_sandbox(&GetSandboxRequest { job_shard, job_seq }, &auth_opts())
        .expect("get_sandbox");
    assert_eq!(got.name, "alpine-primary");

    let listed = client
        .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &auth_opts())
        .expect("list_sandboxes");
    assert_eq!(listed.sandboxes.len(), 1);

    let mut mux_handles = Vec::new();
    for i in 0..16u32 {
        let c = Arc::clone(&client);
        mux_handles.push(thread::spawn(move || {
            let name = format!("sb-mux-{i}");
            let r = c
                .create_sandbox(&mk_create_req(&name, JobTier::Spot), &auth_opts())
                .expect("mux create");
            let g = c
                .get_sandbox(
                    &GetSandboxRequest {
                        job_shard: r.job_shard,
                        job_seq: r.job_seq,
                    },
                    &auth_opts(),
                )
                .expect("mux get");
            assert_eq!(g.name, name);
            let t = c
                .terminate_sandbox(
                    &TerminateSandboxRequest {
                        job_shard: r.job_shard,
                        job_seq: r.job_seq,
                        grace_ms: 1000,
                    },
                    &auth_opts(),
                )
                .expect("mux terminate");
            assert_eq!(t.status, 1);
        }));
    }
    for h in mux_handles {
        h.join().unwrap();
    }

    // --- P2: Bidirectional streaming + Half-close (FLAG_HALF_CLOSE) ---
    let mut exec_st = client.open_stream_exec(&auth_opts()).expect("open_exec");
    for (idx, msg) in ["hello-", "bidi-", "stream"].iter().enumerate() {
        exec_st
            .send(
                &ExecStreamRequest {
                    job_shard,
                    job_seq,
                    chunk_count: 0,
                    chunk_bytes: 0,
                    delay_ms: 0,
                    stdin_chunk: msg.as_bytes().to_vec(),
                }
                .encode(),
            )
            .expect("send stdin chunk");
        match exec_st.recv_next().expect("recv echo") {
            RecvItem::Data(b) => {
                let out = ExecStreamChunk::decode(&b).expect("decode echo");
                assert_eq!(out.seq, idx as u32);
                assert_eq!(out.data, msg.as_bytes());
            }
            other => panic!("expected Data echo, got {other:?}"),
        }
    }
    exec_st.close_send().expect("half-close");
    let final_bytes = match exec_st.recv_next().expect("recv final exec") {
        RecvItem::Data(b) | RecvItem::DataAndEndOk(b) => b,
        other => panic!("expected final ExecStreamChunk, got {other:?}"),
    };
    let final_out = ExecStreamChunk::decode(&final_bytes).expect("decode final");
    assert_eq!(final_out.data, b"total=17");
    assert_eq!(exec_st.recv_next().expect("recv EndOk"), RecvItem::EndOk);

    // --- P3: Per-stream & per-connection flow control backpressure ---
    let mut bulk_st = client
        .open_stream_exec(&auth_opts().with_deadline(Duration::from_secs(10)))
        .expect("open bulk stream");
    bulk_st
        .send(
            &ExecStreamRequest {
                job_shard,
                job_seq,
                chunk_count: 16,
                chunk_bytes: 8192,
                delay_ms: 0,
                stdin_chunk: Vec::new(),
            }
            .encode(),
        )
        .expect("send bulk req");
    bulk_st.close_send().expect("half-close bulk");
    let mut recv_chunks = 0u32;
    while let RecvItem::Data(b) = bulk_st.recv_next().expect("recv bulk chunk") {
        let chunk = ExecStreamChunk::decode(&b).expect("decode chunk");
        assert_eq!(chunk.seq, recv_chunks);
        assert_eq!(chunk.data.len(), 8192);
        recv_chunks += 1;
        if recv_chunks <= 4 {
            thread::sleep(Duration::from_millis(25));
        }
    }
    assert_eq!(recv_chunks, 16);
    assert!(
        handler.slow_stream_blocked_ms.load(Ordering::Acquire) >= 60,
        "expected server to observe slow-reader backpressure >= 60ms, got {}ms",
        handler.slow_stream_blocked_ms.load(Ordering::Acquire)
    );

    // --- P4: Deadlines (0ms rejected immediately + handler deadline enforcement) ---
    let err0 = client
        .create_sandbox(
            &mk_create_req("zero-dl", JobTier::OnDemand),
            &auth_opts().with_deadline(Duration::ZERO),
        )
        .unwrap_err();
    assert_eq!(err0.code, StatusCode::DeadlineExceeded);

    let err_dl = client
        .create_sandbox(
            &mk_create_req("sleep-deadline", JobTier::OnDemand),
            &auth_opts().with_deadline(Duration::from_millis(80)),
        )
        .unwrap_err();
    assert_eq!(err_dl.code, StatusCode::DeadlineExceeded);

    // --- P5: Far-end cancellation stops server handler ---
    handler
        .exec_cancelled_observed
        .store(false, Ordering::Release);
    let mut cancel_st = client.open_stream_exec(&auth_opts()).expect("open cancel");
    cancel_st
        .send(
            &ExecStreamRequest {
                job_shard,
                job_seq,
                chunk_count: 0,
                chunk_bytes: 0,
                delay_ms: 0,
                stdin_chunk: b"wait-cancel".to_vec(),
            }
            .encode(),
        )
        .expect("send wait-cancel");
    thread::sleep(Duration::from_millis(30));
    cancel_st.cancel();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !handler.exec_cancelled_observed.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        handler.exec_cancelled_observed.load(Ordering::Acquire),
        "server did not observe far-end CANCEL within 2s"
    );

    // --- P7: Bearer auth rejection ---
    let unauth = client
        .get_sandbox(
            &GetSandboxRequest { job_shard, job_seq },
            &CallOptions::with_auth("wrong-token"),
        )
        .unwrap_err();
    assert_eq!(unauth.code, StatusCode::Unauthenticated);

    // --- P9: Max message size enforced without killing connection ---
    let mut oversized_cfg = mk_client_cfg();
    oversized_cfg.enforce_client_max_send = false;
    let conn_big = ClientConn::connect(server.addr(), oversized_cfg).expect("connect big");
    let big_client = EdgeServiceClient::new(conn_big);
    let too_big = big_client
        .create_sandbox(
            &mk_create_req(&"x".repeat(80 * 1024), JobTier::OnDemand),
            &auth_opts(),
        )
        .unwrap_err();
    assert_eq!(too_big.code, StatusCode::ResourceExhausted);
    let still_ok = big_client
        .get_sandbox(&GetSandboxRequest { job_shard, job_seq }, &auth_opts())
        .expect("connection must survive oversized message rejection");
    assert_eq!(still_ok.name, "alpine-primary");
    drop(big_client);

    // --- P10: HELLO v2-only version negotiation (reject v1 & incompatible) + forward-compat envelope ---
    let mut v1_cfg = mk_client_cfg();
    v1_cfg.min_version = 1;
    v1_cfg.max_version = 1;
    let v1_err = match ClientConn::connect(server.addr(), v1_cfg) {
        Ok(_) => panic!("v1-only version range [1, 1] must be rejected on v2-only server"),
        Err(e) => e,
    };
    assert_eq!(v1_err.code, StatusCode::InvalidArgument);

    let mut bad_v_cfg = mk_client_cfg();
    bad_v_cfg.min_version = 9;
    bad_v_cfg.max_version = 10;
    let bad_err = match ClientConn::connect(server.addr(), bad_v_cfg) {
        Ok(_) => panic!("incompatible version range [9, 10] must fail"),
        Err(e) => e,
    };
    assert_eq!(bad_err.code, StatusCode::InvalidArgument);

    // Forward-compat schema envelope: unknown trailing bytes inside body_len are ignored
    let mut wire = mk_create_req("fwd-compat", JobTier::OnDemand).encode();
    let orig_len = u32::from_le_bytes(wire[0..4].try_into().unwrap());
    let extra = b"FUTURE_V3_FIELD_BYTES";
    wire[0..4].copy_from_slice(&(orig_len + extra.len() as u32).to_le_bytes());
    wire.extend_from_slice(extra);
    let decoded = CreateSandboxRequest::decode(&wire).expect("forward-compat decode");
    assert_eq!(decoded.name, "fwd-compat");

    // --- P11: Unified DataService framing (FLAG_NO_META, FLAG_DURABLE, FLAG_STALE_OK, details) ---
    let mut append_wb = WireBuf::new();
    append_wb.put_u64(77);
    append_wb.put_u32(2);
    append_wb.put_bytes(b"alpha");
    append_wb.put_bytes(b"beta");
    let append_resp = client
        .conn()
        .call_unary(
            data_method_id(OP_RING_APPEND),
            append_wb.as_slice(),
            &CallOptions::default().with_durable(true),
        )
        .expect("RingAppend on unified RVRP");
    let seen_flags = *handler.last_flags_seen.lock().unwrap();
    assert_ne!(seen_flags & FLAG_NO_META, 0);
    assert_ne!(seen_flags & FLAG_DURABLE, 0);
    let mut acur = WireCursor::new(&append_resp);
    assert_eq!(acur.read_u64().unwrap(), 0);
    assert_eq!(acur.read_u64().unwrap(), 1);
    assert_eq!(acur.read_u64().unwrap(), 2);

    let mut fetch_wb = WireBuf::new();
    fetch_wb.put_u64(77);
    fetch_wb.put_str("r1");
    fetch_wb.put_u64(0);
    fetch_wb.put_u32(10);
    let fetch_resp = client
        .conn()
        .call_unary(
            data_method_id(OP_RING_FETCH),
            fetch_wb.as_slice(),
            &CallOptions::default().with_stale_ok(true),
        )
        .expect("RingFetch on unified RVRP");
    let fetch_flags = *handler.last_flags_seen.lock().unwrap();
    assert_ne!(fetch_flags & FLAG_STALE_OK, 0);
    let mut fcur = WireCursor::new(&fetch_resp);
    assert_eq!(fcur.read_u64().unwrap(), 2);
    assert_eq!(fcur.read_u64().unwrap(), 2);
    assert_eq!(fcur.read_u32().unwrap(), 2);
    assert_eq!(fcur.read_u64().unwrap(), 0);
    assert_eq!(fcur.read_bytes().unwrap(), b"alpha");
    assert_eq!(fcur.read_u64().unwrap(), 1);
    assert_eq!(fcur.read_bytes().unwrap(), b"beta");

    let det_err = client
        .conn()
        .call_unary(
            data_method_id(OP_DATA_ERROR_DETAILS),
            &[],
            &CallOptions::default(),
        )
        .unwrap_err();
    assert_eq!(det_err.code, StatusCode::RingLagged);
    let mut dcur = WireCursor::new(&det_err.details);
    assert_eq!(dcur.read_u64().unwrap(), 4200);
    assert_eq!(dcur.read_u64().unwrap(), 100);

    // Verify zero-thread-hop SyncClientConn against the exact same RvrpServer (plaintext)
    if !use_tls {
        let mut sync_cli = SyncClientConn::connect(server.addr(), mk_client_cfg())
            .expect("connect SyncClientConn");
        assert_eq!(sync_cli.negotiated_version(), 2);
        let resp_slice = sync_cli
            .call_unary_slice(
                data_method_id(OP_RING_APPEND),
                append_wb.as_slice(),
                &CallOptions::default().with_durable(true),
            )
            .expect("SyncClientConn RingAppend");
        let mut scur = WireCursor::new(resp_slice);
        assert_eq!(scur.read_u64().unwrap(), 2);
        assert_eq!(scur.read_u64().unwrap(), 3);
        assert_eq!(scur.read_u64().unwrap(), 4);

        let serr = sync_cli
            .call_unary_slice(
                data_method_id(OP_DATA_ERROR_DETAILS),
                &[],
                &CallOptions::default(),
            )
            .unwrap_err();
        assert_eq!(serr.code, StatusCode::RingLagged);
        let mut sdcur = WireCursor::new(&serr.details);
        assert_eq!(sdcur.read_u64().unwrap(), 4200);
        assert_eq!(sdcur.read_u64().unwrap(), 100);
    }

    // --- P6: Explicit END_STREAM vs abrupt connection drop mid-stream ---
    let drop_conn = ClientConn::connect(server.addr(), mk_client_cfg()).expect("connect drop");
    let drop_client = EdgeServiceClient::new(drop_conn);
    let mut drop_st = drop_client
        .open_stream_exec(&auth_opts())
        .expect("open drop exec");
    drop_st
        .send(
            &ExecStreamRequest {
                job_shard,
                job_seq,
                chunk_count: 0,
                chunk_bytes: 0,
                delay_ms: 0,
                stdin_chunk: b"drop-mid-stream".to_vec(),
            }
            .encode(),
        )
        .expect("send drop cmd");
    let partial = match drop_st.recv_next().expect("recv partial") {
        RecvItem::Data(b) => ExecStreamChunk::decode(&b).unwrap(),
        other => panic!("expected partial ExecStreamChunk, got {other:?}"),
    };
    assert_eq!(partial.data, b"partial-before-drop");
    let trunc_err = drop_st.recv_next().unwrap_err();
    assert_eq!(
        trunc_err.code,
        StatusCode::Unavailable,
        "abrupt drop before END_STREAM MUST surface as Unavailable, got {trunc_err:?}"
    );
    drop(drop_st);
    drop(drop_client);

    // --- P8: PING keepalive + GOAWAY graceful drain ---
    let rtt = client
        .conn()
        .ping(Duration::from_secs(2))
        .expect("PING/PONG");
    assert!(rtt < Duration::from_secs(2));

    let mut drain_st = client
        .open_stream_exec(&auth_opts())
        .expect("open slow-drain");
    drain_st
        .send(
            &ExecStreamRequest {
                job_shard,
                job_seq,
                chunk_count: 0,
                chunk_bytes: 0,
                delay_ms: 0,
                stdin_chunk: b"slow-drain".to_vec(),
            }
            .encode(),
        )
        .expect("send slow-drain");
    thread::sleep(Duration::from_millis(25));
    server.initiate_graceful_drain();
    let dl = Instant::now() + Duration::from_secs(2);
    while !client.conn().is_draining() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(client.conn().is_draining(), "client must observe GOAWAY");
    let post_goaway = client
        .get_sandbox(&GetSandboxRequest { job_shard, job_seq }, &auth_opts())
        .unwrap_err();
    assert_eq!(post_goaway.code, StatusCode::Unavailable);
    let drain_out = match drain_st.recv_next().expect("in-flight drain recv") {
        RecvItem::Data(b) | RecvItem::DataAndEndOk(b) => ExecStreamChunk::decode(&b).unwrap(),
        other => panic!("expected finished-during-drain output, got {other:?}"),
    };
    assert_eq!(drain_out.data, b"finished-during-drain");
    assert_eq!(drain_st.recv_next().expect("drain EndOk"), RecvItem::EndOk);

    drop(client);
    drop(server);
}

#[test]
fn conformance_11_rust_plaintext() {
    run_rust_11_properties(false);
}

#[test]
fn conformance_11_rust_tls13() {
    run_rust_11_properties(true);
}

#[test]
fn conformance_11_python_client_plaintext_and_tls13() {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let py_dir = crate_dir.join("python");

    for use_tls in [false, true] {
        let tls_mat = if use_tls {
            Some(generate_ephemeral_localhost_tls())
        } else {
            None
        };
        let srv_tls = tls_mat.as_ref().map(|m| {
            build_server_tls_config(&m.server_cert_pem, &m.server_key_pem).expect("server TLS")
        });

        let handler = ConformanceHandler::new(true);
        let server = RvrpServer::start(
            RvrpServerConfig {
                max_message_bytes: 64 * 1024,
                initial_stream_window: 16 * 1024,
                initial_conn_window: 64 * 1024,
                tls: srv_tls,
                ..RvrpServerConfig::default()
            },
            Arc::clone(&handler) as Arc<dyn rvisor_rpc::RpcHandler>,
        )
        .expect("start server for python conformance");

        let ca_pem_str = tls_mat
            .as_ref()
            .map(|m| String::from_utf8(m.ca_cert_pem.clone()).unwrap())
            .unwrap_or_default();

        let script = r#"
import os, struct, sys, threading, time
sys.path.insert(0, os.environ["RVRPC_PY_DIR"])
import rvrpc_runtime as rt
import rvisor_edge_rvrpc as edge

addr = os.environ["RVRPC_ADDR"]
token = os.environ["RVRPC_TOKEN"]
ca_pem = os.environ.get("RVRPC_CA_PEM") or None

def make_conn(**kw):
    return rt.RvrpClientConn(
        addr,
        ca_cert_pem=ca_pem,
        server_hostname="localhost",
        max_message_bytes=64 * 1024,
        initial_stream_window=16 * 1024,
        initial_conn_window=64 * 1024,
        **kw,
    )

def mk_create(name, tier=edge.JobTier.ON_DEMAND):
    return edge.CreateSandboxRequest(
        request_id=b"\x11" * 16,
        spec_digest=b"\x22" * 32,
        image_digest=b"\x33" * 32,
        tier=tier,
        preemption=edge.PreemptionOutcome.MOVE,
        wait_ready=True,
        cpu_millis=500,
        memory_mib=256,
        name=name,
    )

with make_conn() as conn:
    assert conn.negotiated_version == 2
    cli = edge.EdgeServiceClient(conn, auth_token=token)

    # P1 + P7: CRUD + auth + metadata
    c = cli.create_sandbox(mk_create("py-alpine"), metadata=[("x-py-client", "ok")])
    sh, seq = c.job_shard, c.job_seq
    assert cli.get_sandbox(edge.GetSandboxRequest(job_shard=sh, job_seq=seq)).name == "py-alpine"

    # P7: bad token rejected
    try:
        cli.get_sandbox(edge.GetSandboxRequest(job_shard=sh, job_seq=seq), auth_token="bad")
        raise AssertionError("expected UNAUTHENTICATED")
    except rt.RvrpError as e:
        assert e.code == rt.StatusCode.UNAUTHENTICATED, e

    # P1: 8 concurrent multiplexed RPCs on 1 connection
    errs = []
    def worker(idx):
        try:
            r = cli.create_sandbox(mk_create(f"py-mux-{idx}", edge.JobTier.SPOT))
            assert cli.get_sandbox(edge.GetSandboxRequest(job_shard=r.job_shard, job_seq=r.job_seq)).name == f"py-mux-{idx}"
            t = cli.terminate_sandbox(edge.TerminateSandboxRequest(job_shard=r.job_shard, job_seq=r.job_seq, grace_ms=1000))
            assert t.status == 1
        except Exception as exc:
            errs.append(exc)
    ts = [threading.Thread(target=worker, args=(i,)) for i in range(8)]
    for t in ts: t.start()
    for t in ts: t.join()
    assert not errs, errs

    # P2: bidi StreamExec + half-close
    with cli.open_stream_exec() as st:
        for i, chunk in enumerate((b"py-", b"bidi")):
            st.send(edge.ExecStreamRequest(job_shard=sh, job_seq=seq, chunk_count=0, chunk_bytes=0, delay_ms=0, stdin_chunk=chunk).encode())
            out = edge.ExecStreamChunk.decode(st.recv_next())
            assert out.seq == i and out.data == chunk
        st.close_send()
        fin = edge.ExecStreamChunk.decode(st.recv_next())
        assert fin.data == b"total=7"
        assert st.recv_next() is None

    # P3: flow control (16 x 8 KiB = 128 KiB over 16 KiB stream window)
    with cli.open_stream_exec(deadline_ms=10000) as lst:
        lst.send(edge.ExecStreamRequest(job_shard=sh, job_seq=seq, chunk_count=16, chunk_bytes=8192, delay_ms=0, stdin_chunk=b"").encode())
        lst.close_send()
        n = 0
        while True:
            raw = lst.recv_next()
            if raw is None:
                break
            lc = edge.ExecStreamChunk.decode(raw)
            assert lc.seq == n and len(lc.data) == 8192
            n += 1
        assert n == 16

    # P4: deadline
    try:
        cli.create_sandbox(mk_create("sleep-deadline"), deadline_ms=80)
        raise AssertionError("expected DEADLINE_EXCEEDED")
    except rt.RvrpError as e:
        assert e.code == rt.StatusCode.DEADLINE_EXCEEDED, e

    # P5: cancel
    st_c = cli.open_stream_exec()
    st_c.send(edge.ExecStreamRequest(job_shard=sh, job_seq=seq, chunk_count=0, chunk_bytes=0, delay_ms=0, stdin_chunk=b"wait-cancel").encode())
    time.sleep(0.03)
    st_c.cancel()

    # P8: PING
    assert conn.ping() < 2.0

    # P11: unified DataService (RingAppend + structured RingLagged details)
    req_append = struct.pack("<QI", 77, 1) + struct.pack("<I", 5) + b"pydat"
    resp_append = conn.call_unary(rt.data_method_id(0x0101), req_append, durable=True)
    first, last, tail = struct.unpack("<QQQ", resp_append)
    assert tail >= 1
    try:
        conn.call_unary(rt.data_method_id(0x01FF), b"")
        raise AssertionError("expected RING_LAGGED")
    except rt.RvrpError as e:
        assert e.code == rt.StatusCode.RING_LAGGED, e
        earliest, requested = struct.unpack("<QQ", e.details)
        assert (earliest, requested) == (4200, 100), (earliest, requested)

# P6: abrupt drop mid-stream -> UNAVAILABLE
with make_conn() as dconn:
    dcli = edge.EdgeServiceClient(dconn, auth_token=token)
    with dcli.open_stream_exec() as dst:
        dst.send(edge.ExecStreamRequest(job_shard=1, job_seq=1, chunk_count=0, chunk_bytes=0, delay_ms=0, stdin_chunk=b"drop-mid-stream").encode())
        first_chunk = edge.ExecStreamChunk.decode(dst.recv_next())
        assert first_chunk.data == b"partial-before-drop"
        try:
            dst.recv_next()
            raise AssertionError("expected UNAVAILABLE on drop")
        except rt.RvrpError as e:
            assert e.code == rt.StatusCode.UNAVAILABLE, e

# P9: max_message_bytes non-disconnecting
with make_conn(enforce_client_max_send=False) as bconn:
    bcli = edge.EdgeServiceClient(bconn, auth_token=token)
    try:
        bcli.create_sandbox(mk_create("x" * (80 * 1024)))
        raise AssertionError("expected RESOURCE_EXHAUSTED")
    except rt.RvrpError as e:
        assert e.code == rt.StatusCode.RESOURCE_EXHAUSTED, e
    assert bconn.ping() < 2.0

# P10: v2-only version negotiation (v1 & incompatible ranges rejected)
try:
    make_conn(min_version=1, max_version=1)
    raise AssertionError("expected v1 rejection on v2-only server")
except rt.RvrpError as e:
    assert e.code == rt.StatusCode.INVALID_ARGUMENT, e
try:
    make_conn(min_version=9, max_version=10)
    raise AssertionError("expected version mismatch rejection")
except rt.RvrpError as e:
    assert e.code == rt.StatusCode.INVALID_ARGUMENT, e

print("PYTHON_CONFORMANCE_11_OK")
"#;

        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("RVRPC_PY_DIR", &py_dir)
            .env("RVRPC_ADDR", server.addr().to_string())
            .env("RVRPC_TOKEN", AUTH_TOKEN)
            .env("RVRPC_CA_PEM", &ca_pem_str)
            .output()
            .expect("spawn python3 conformance");

        assert!(
            out.status.success(),
            "Python 11-property conformance (tls={use_tls}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("PYTHON_CONFORMANCE_11_OK"),
            "missing sentinel in python stdout"
        );
        let dl = Instant::now() + Duration::from_secs(2);
        while !handler.exec_cancelled_observed.load(Ordering::Acquire) && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handler.exec_cancelled_observed.load(Ordering::Acquire));
        drop(server);
    }
}
