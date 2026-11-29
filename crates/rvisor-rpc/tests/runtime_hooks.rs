#![forbid(unsafe_code)]

//! Integration tests for additive `rvisor-rpc` runtime hooks:
//! 1. `unix://` listener & client transport (Rust `SyncClientConn`, `ClientConn`, and Python runtime).
//! 2. Zero-alloc `handle_unary_into` + lock-hoisted pipelined `FLAG_DURABLE` `flush_durable_batch`
//!    group-commit coalescing + `SyncClientConn::call_unary_batch`.
//! 3. Non-spawning lazy parking (`handle_unary_async` + `LazyResponder` / `UnaryResponder`),
//!    sibling non-blocking progress, far-end `CANCEL`, drop-guard safety, and `GOAWAY` drain.
//! 4. `RvrpServerConfig::max_connections` admission control and RAII slot reclamation.
//! 5. Adaptive `max_read_bytes_per_tick` scaling on multi-megabyte (4 MiB) payloads.

#[cfg(unix)]
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use rvisor_rpc::{
    CURRENT_PROTOCOL_VERSION, CallOptions, ClientConn, ClientConnectConfig, DEFAULT_CONN_WINDOW,
    DEFAULT_STREAM_WINDOW, FLAG_ACK, FLAG_DURABLE, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_DATA,
    FRAME_END_STREAM, FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FRAME_PING, FrameHeader,
    HelloPayload, LazyResponder, MAX_READ_BYTES_PER_TICK, MIN_PROTOCOL_VERSION, RecvItem,
    RequestContext, RpcError, RpcHandler, RvrpServer, RvrpServerConfig, StatusCode, SyncClientConn,
    UnaryAction, UnaryCall, UnaryResponder, data_method_id, effective_read_cap_per_tick,
};

const METHOD_ECHO: u16 = data_method_id(0x01);
const METHOD_PARK: u16 = data_method_id(0x02);
const METHOD_DROP_RESPONDER: u16 = data_method_id(0x03);
const METHOD_FORGET_PARK: u16 = data_method_id(0x04);
const METHOD_OVERSIZED_REPLY: u16 = data_method_id(0x05);
const METHOD_GATE: u16 = data_method_id(0x06);

#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct HooksTestHandler {
    echo_calls: AtomicUsize,
    flush_calls: AtomicUsize,
    fail_flush: AtomicBool,
    parked: Mutex<Vec<UnaryResponder>>,
}

impl HooksTestHandler {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            echo_calls: AtomicUsize::new(0),
            flush_calls: AtomicUsize::new(0),
            fail_flush: AtomicBool::new(false),
            parked: Mutex::new(Vec::new()),
        })
    }

    fn take_parked(&self) -> Option<UnaryResponder> {
        self.parked.lock().unwrap().pop()
    }
}

impl RpcHandler for HooksTestHandler {
    fn handle_unary(&self, _ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        Ok(req_body.to_vec())
    }

    fn handle_unary_into(
        &self,
        _ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
    ) -> Result<(), RpcError> {
        self.echo_calls.fetch_add(1, Ordering::AcqRel);
        reply_out.extend_from_slice(b"ok:");
        reply_out.extend_from_slice(req_body);
        Ok(())
    }

    fn handle_unary_async(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
        responder: &LazyResponder<'_>,
    ) -> Result<UnaryAction, RpcError> {
        match ctx.method_id {
            METHOD_ECHO => {
                self.handle_unary_into(ctx, req_body, reply_out)?;
                Ok(UnaryAction::Ready)
            }
            METHOD_PARK => {
                if req_body == b"fast" {
                    reply_out.extend_from_slice(b"fast-inline");
                    return Ok(UnaryAction::Ready);
                }
                let ticket = responder.park()?;
                self.parked.lock().unwrap().push(ticket);
                Ok(UnaryAction::Pending)
            }
            METHOD_DROP_RESPONDER => {
                let _dropped = responder.park()?;
                Ok(UnaryAction::Pending)
            }
            METHOD_FORGET_PARK => Ok(UnaryAction::Pending),
            METHOD_OVERSIZED_REPLY => {
                reply_out.resize(128 * 1024, 0xCC);
                Ok(UnaryAction::Ready)
            }
            other => Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown method {other}"),
            )),
        }
    }

    fn flush_durable_batch(&self) -> Result<(), RpcError> {
        self.flush_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_flush.load(Ordering::Acquire) {
            return Err(RpcError::new(
                StatusCode::DataLoss,
                "injected durable group-commit failure",
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
#[test]
fn unix_domain_socket_rust_sync_mux_and_python_client() {
    let tmp = TempDir::new("rvrpc-unix-test");
    let sock_path = tmp.0.join("data.sock");

    let handler = HooksTestHandler::new();
    let mut server = RvrpServer::start_unix(
        &sock_path,
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start_unix");
    assert_eq!(server.unix_path(), Some(sock_path.as_path()));
    assert!(server.listen_addr().is_none());

    // 1. SyncClientConn over unix://
    let mut sync_cli = SyncClientConn::connect_unix(&sock_path, ClientConnectConfig::default())
        .expect("sync unix");
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let reply = sync_cli
        .call_unary_slice(METHOD_ECHO, b"hello-unix-sync", &opts)
        .expect("sync call");
    assert_eq!(reply, b"ok:hello-unix-sync");

    // 2. Multiplexed ClientConn over unix://
    let mux_cli =
        ClientConn::connect_unix(&sock_path, ClientConnectConfig::default()).expect("mux unix");
    let reply2 = mux_cli
        .call_unary(METHOD_ECHO, b"hello-unix-mux", &opts)
        .expect("mux call");
    assert_eq!(reply2, b"ok:hello-unix-mux");

    // 3. Python RvrpClientConn("unix:///path") interoperability check.
    let py_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python");
    let py_code = r#"
import sys
from rvrpc_runtime import RvrpClientConn, StatusCode, RvrpError
sock_url = sys.argv[1]
method_id = int(sys.argv[2])
conn = RvrpClientConn(sock_url)
try:
    out = conn.call_unary(method_id, b"hello-unix-py", deadline_ms=5000)
    assert out == b"ok:hello-unix-py", f"unexpected reply: {out!r}"
finally:
    conn.close()
try:
    RvrpClientConn(sock_url, ca_cert_pem=b"dummy")
    raise AssertionError("expected TLS over unix:// to fail")
except RvrpError as exc:
    assert exc.code == StatusCode.INVALID_ARGUMENT, exc
"#;
    let status = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONPATH", &py_dir)
        .args([
            "-c",
            py_code,
            &format!("unix://{}", sock_path.display()),
            &METHOD_ECHO.to_string(),
        ])
        .status()
        .expect("invoke python3 for unix:// check");
    assert!(status.success(), "python unix:// RVRP check failed");

    drop(sync_cli);
    drop(mux_cli);
    server.shutdown();
    // Socket file must be cleaned up on shutdown/drop.
    assert!(
        !sock_path.exists(),
        "unix socket file should be removed on RvrpServer::shutdown"
    );
}

#[test]
fn pipelined_durable_batch_coalescing_and_sync_client_call_unary_batch() {
    let handler = HooksTestHandler::new();
    let mut server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start server");

    let mut cli = SyncClientConn::connect(server.addr(), ClientConnectConfig::default())
        .expect("connect sync");

    // 1. Non-durable batch must NOT invoke flush_durable_batch().
    let fast_opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let payloads: Vec<Vec<u8>> = (0..16)
        .map(|i| format!("nondur-{i}").into_bytes())
        .collect();
    let calls: Vec<UnaryCall<'_>> = payloads
        .iter()
        .map(|p| UnaryCall::new(METHOD_ECHO, p, &fast_opts))
        .collect();
    let res = cli.call_unary_batch(&calls).expect("non-durable batch");
    assert_eq!(res.len(), 16);
    for (i, item) in res.into_iter().enumerate() {
        assert_eq!(item.unwrap(), format!("ok:nondur-{i}").into_bytes());
    }
    assert_eq!(handler.flush_calls.load(Ordering::Acquire), 0);

    // 2. Durable pipelined burst of 32 calls must coalesce into far fewer than 32 flushes.
    let dur_opts = CallOptions::default()
        .with_deadline(Duration::from_secs(5))
        .with_durable(true);
    let dur_payloads: Vec<Vec<u8>> = (0..32).map(|i| format!("dur-{i}").into_bytes()).collect();
    let dur_calls: Vec<UnaryCall<'_>> = dur_payloads
        .iter()
        .map(|p| UnaryCall::new(METHOD_ECHO, p, &dur_opts))
        .collect();
    let res = cli.call_unary_batch(&dur_calls).expect("durable batch");
    assert_eq!(res.len(), 32);
    for (i, item) in res.into_iter().enumerate() {
        assert_eq!(item.unwrap(), format!("ok:dur-{i}").into_bytes());
    }
    let flushes = handler.flush_calls.load(Ordering::Acquire);
    assert!(
        (1..=4).contains(&flushes),
        "expected 32 pipelined durable calls to coalesce into <=4 flushes, got {flushes}"
    );

    // 3. Injected durable flush failure must fail ONLY durable calls while non-durable calls succeed.
    handler.fail_flush.store(true, Ordering::Release);
    let mixed_calls = vec![
        UnaryCall::new(METHOD_ECHO, b"safe-0", &fast_opts),
        UnaryCall::new(METHOD_ECHO, b"dur-1", &dur_opts),
        UnaryCall::new(METHOD_ECHO, b"safe-2", &fast_opts),
        UnaryCall::new(METHOD_ECHO, b"dur-3", &dur_opts),
    ];
    let mixed_res = cli.call_unary_batch(&mixed_calls).expect("mixed batch");
    assert_eq!(mixed_res[0].as_ref().unwrap(), b"ok:safe-0");
    assert_eq!(
        mixed_res[1].as_ref().unwrap_err().code,
        StatusCode::DataLoss
    );
    assert_eq!(mixed_res[2].as_ref().unwrap(), b"ok:safe-2");
    assert_eq!(
        mixed_res[3].as_ref().unwrap_err().code,
        StatusCode::DataLoss
    );

    drop(cli);
    server.shutdown();
}

#[test]
fn non_spawning_lazy_parking_sibling_progress_cancel_drop_and_goaway_drain() {
    let handler = HooksTestHandler::new();
    let mut server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start server");

    let cli = ClientConn::connect(server.addr(), ClientConnectConfig::default()).expect("connect");
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    // 1. Start a long-poll parked RPC on thread 1.
    let cli_t = cli.clone();
    let parked_call = thread::spawn(move || {
        cli_t.call_unary(
            METHOD_PARK,
            b"wait",
            &CallOptions::default().with_deadline(Duration::from_secs(5)),
        )
    });

    // Wait until the handler parked the responder.
    let ticket = loop {
        if let Some(t) = handler.take_parked() {
            break t;
        }
        thread::sleep(Duration::from_millis(2));
    };

    // 2. While stream 1 is parked, sibling inline call on the SAME connection completes immediately!
    let fast_out = cli
        .call_unary(METHOD_PARK, b"fast", &opts)
        .expect("sibling fast call must not be blocked by parked call");
    assert_eq!(fast_out, b"fast-inline");

    // 3. Drop-guard safety and forgotten-park guard both return Internal without hanging.
    let err_drop = cli
        .call_unary(METHOD_DROP_RESPONDER, b"x", &opts)
        .unwrap_err();
    assert_eq!(err_drop.code, StatusCode::Internal);
    let err_forget = cli.call_unary(METHOD_FORGET_PARK, b"x", &opts).unwrap_err();
    assert_eq!(err_forget.code, StatusCode::Internal);

    // 4. Resolve the parked call from another thread.
    assert!(!ticket.is_cancelled());
    ticket.finish_ok(b"woken-from-waiter");
    assert_eq!(parked_call.join().unwrap().unwrap(), b"woken-from-waiter");

    // 5. Far-end CANCEL propagates into UnaryResponder::is_cancelled().
    let cli_cancel = cli.clone();
    let cancel_thread = thread::spawn(move || {
        cli_cancel.call_unary(
            METHOD_PARK,
            b"wait-cancel",
            &CallOptions::default().with_deadline(Duration::from_millis(60)),
        )
    });
    let cancel_ticket = loop {
        if let Some(t) = handler.take_parked() {
            break t;
        }
        thread::sleep(Duration::from_millis(2));
    };
    let cancel_err = cancel_thread.join().unwrap().unwrap_err();
    assert_eq!(cancel_err.code, StatusCode::DeadlineExceeded);
    let wait_start = Instant::now();
    while !cancel_ticket.is_cancelled() && wait_start.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cancel_ticket.is_cancelled(),
        "far-end CANCEL must mark parked UnaryResponder as cancelled"
    );
    cancel_ticket.finish_err(RpcError::new(StatusCode::Cancelled, "cancelled"));

    // 6. GOAWAY graceful drain waits for an active parked UnaryResponder to complete.
    let cli_drain = cli.clone();
    let drain_call = thread::spawn(move || {
        cli_drain.call_unary(
            METHOD_PARK,
            b"wait-drain",
            &CallOptions::default().with_deadline(Duration::from_secs(5)),
        )
    });
    let drain_ticket = loop {
        if let Some(t) = handler.take_parked() {
            break t;
        }
        thread::sleep(Duration::from_millis(2));
    };
    server.initiate_graceful_drain();
    thread::sleep(Duration::from_millis(30));
    drain_ticket.finish_ok(b"drained-ok");
    assert_eq!(drain_call.join().unwrap().unwrap(), b"drained-ok");

    drop(cli);
    server.shutdown();
}

#[test]
fn max_connections_enforced_and_adaptive_4mib_frame_round_trip() {
    assert_eq!(
        effective_read_cap_per_tick(MAX_READ_BYTES_PER_TICK, 8 * 1024 * 1024),
        4 * 1024 * 1024
    );

    let handler = HooksTestHandler::new();
    let cfg = RvrpServerConfig {
        max_message_bytes: 8 * 1024 * 1024,
        max_connections: Some(2),
        ..Default::default()
    };
    let mut server =
        RvrpServer::start(cfg, Arc::clone(&handler) as Arc<dyn RpcHandler>).expect("start server");

    let ccfg = ClientConnectConfig {
        max_message_bytes: 8 * 1024 * 1024,
        connect_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let mut c1 = SyncClientConn::connect(server.addr(), ccfg.clone()).expect("c1");
    let c2 = ClientConn::connect(server.addr(), ccfg.clone()).expect("c2");
    assert_eq!(server.active_connections(), 2);

    // 3rd concurrent connection exceeds max_connections=2 and must be rejected.
    let c3 = SyncClientConn::connect(server.addr(), ccfg.clone());
    assert!(
        c3.is_err(),
        "3rd connection should be rejected when max_connections == Some(2)"
    );

    // Large 4 MiB payload round-trip on both SyncClientConn and ClientConn.
    let big = vec![0xABu8; 4 * 1024 * 1024];
    let opts = CallOptions::default().with_deadline(Duration::from_secs(10));
    let out_mux = c2.call_unary(METHOD_ECHO, &big, &opts).expect("4 MiB mux");
    assert_eq!(out_mux.len(), 3 + big.len());
    assert_eq!(&out_mux[..3], b"ok:");
    assert_eq!(&out_mux[3..], &big[..]);

    let out_sync = c1
        .call_unary_slice(METHOD_ECHO, &big, &opts)
        .expect("4 MiB sync");
    assert_eq!(out_sync.len(), 3 + big.len());

    // Dropping c1 frees a slot so a fresh connection succeeds.
    drop(c1);
    let wait_t = Instant::now();
    while server.active_connections() >= 2 && wait_t.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.active_connections(), 1);
    let mut c4 = SyncClientConn::connect(server.addr(), ccfg).expect("c4 after slot freed");
    assert_eq!(
        c4.call_unary_slice(METHOD_ECHO, b"reclaimed", &opts)
            .unwrap(),
        b"ok:reclaimed"
    );

    drop(c4);
    drop(c2);
    server.shutdown();
}

#[test]
fn pr231_review_regressions_non_inline_durable_dup_stream_ordering_and_sync_poisoning() {
    let handler = HooksTestHandler::new();
    let cfg = RvrpServerConfig {
        max_message_bytes: 32 * 1024,
        ..Default::default()
    };
    let mut server =
        RvrpServer::start(cfg, Arc::clone(&handler) as Arc<dyn RpcHandler>).expect("start server");

    // 1. Non-inline unary RPC (`open_stream` without HALF_CLOSE) with FLAG_DURABLE MUST invoke
    //    `flush_durable_batch()` and surface flush errors cleanly.
    let mux = ClientConn::connect(
        server.addr(),
        ClientConnectConfig {
            max_message_bytes: 32 * 1024,
            ..Default::default()
        },
    )
    .expect("connect mux");
    let dur_opts = CallOptions::default()
        .with_deadline(Duration::from_secs(5))
        .with_durable(true);
    let mut st = mux
        .open_stream(METHOD_ECHO, &dur_opts)
        .expect("open_stream");
    st.send(b"chunked-durable").expect("send");
    st.close_send().expect("close_send");
    let mut acc = Vec::new();
    loop {
        match st.recv_next().expect("recv_next") {
            RecvItem::Data(b) => acc.extend_from_slice(&b),
            RecvItem::DataAndEndOk(b) => {
                acc.extend_from_slice(&b);
                break;
            }
            RecvItem::EndOk => break,
        }
    }
    assert_eq!(acc, b"ok:chunked-durable");
    assert_eq!(handler.flush_calls.load(Ordering::Acquire), 1);

    handler.fail_flush.store(true, Ordering::Release);
    let mut st_fail = mux
        .open_stream(METHOD_ECHO, &dur_opts)
        .expect("open_stream fail");
    st_fail.send(b"will-fail").expect("send");
    st_fail.close_send().expect("close_send");
    let err = st_fail.recv_next().unwrap_err();
    assert_eq!(err.code, StatusCode::DataLoss);
    handler.fail_flush.store(false, Ordering::Release);

    // 2. Oversized inline reply is rejected immediately with ResourceExhausted.
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let ov_err = mux
        .call_unary(METHOD_OVERSIZED_REPLY, b"", &opts)
        .unwrap_err();
    assert_eq!(ov_err.code, StatusCode::ResourceExhausted);

    // 3. Raw TCP wire check: pipelined [OPEN(sid=1, durable), PING(aux=42)] MUST emit
    //    DATA(sid=1) BEFORE PING(ACK, aux=42) (no reordering behind PING).
    {
        let mut raw = TcpStream::connect(server.addr()).expect("raw connect");
        raw.set_nodelay(true).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hp = HelloPayload {
            min_version: MIN_PROTOCOL_VERSION,
            max_version: CURRENT_PROTOCOL_VERSION,
            max_message_bytes: 32 * 1024,
            initial_stream_window: DEFAULT_STREAM_WINDOW,
            initial_conn_window: DEFAULT_CONN_WINDOW,
        }
        .encode();
        let hello_hdr = FrameHeader {
            frame_type: FRAME_HELLO,
            flags: 0,
            method_id: 0,
            stream_id: 0,
            payload_len: hp.len() as u32,
            aux: 0,
        };
        raw.write_all(&hello_hdr.encode()).unwrap();
        raw.write_all(&hp).unwrap();
        let mut rh = [0u8; FRAME_HEADER_LEN];
        raw.read_exact(&mut rh).unwrap();
        let ack = FrameHeader::decode(&rh);
        assert_eq!(ack.frame_type, FRAME_HELLO);
        let mut hbody = vec![0u8; ack.payload_len as usize];
        raw.read_exact(&mut hbody).unwrap();

        let body = b"order-check";
        let open_hdr = FrameHeader {
            frame_type: FRAME_OPEN,
            flags: FLAG_HALF_CLOSE | FLAG_NO_META | FLAG_DURABLE,
            method_id: METHOD_ECHO,
            stream_id: 1,
            payload_len: body.len() as u32,
            aux: 5000,
        };
        let ping_hdr = FrameHeader {
            frame_type: FRAME_PING,
            flags: 0,
            method_id: 0,
            stream_id: 0,
            payload_len: 0,
            aux: 42,
        };
        let mut burst = Vec::new();
        burst.extend_from_slice(&open_hdr.encode());
        burst.extend_from_slice(body);
        burst.extend_from_slice(&ping_hdr.encode());
        raw.write_all(&burst).unwrap();

        raw.read_exact(&mut rh).unwrap();
        let f1 = FrameHeader::decode(&rh);
        let mut b1 = vec![0u8; f1.payload_len as usize];
        raw.read_exact(&mut b1).unwrap();
        assert_eq!(
            f1.frame_type, FRAME_DATA,
            "DATA(1) must precede PING(ACK) in wire order"
        );
        assert_eq!(f1.stream_id, 1);
        assert_eq!(b1, b"ok:order-check");

        raw.read_exact(&mut rh).unwrap();
        let f2 = FrameHeader::decode(&rh);
        assert_eq!(f2.frame_type, FRAME_PING);
        assert_eq!(f2.flags & FLAG_ACK, FLAG_ACK);
        assert_eq!(f2.aux, 42);

        // 4. Duplicate active stream_id (inline OPEN reusing a live parked stream_id) MUST NOT
        //    execute handler side effects and MUST reject via connection protocol violation.
        let calls_before = handler.echo_calls.load(Ordering::Acquire);
        let park_open = FrameHeader {
            frame_type: FRAME_OPEN,
            flags: FLAG_HALF_CLOSE | FLAG_NO_META,
            method_id: METHOD_PARK,
            stream_id: 3,
            payload_len: 4,
            aux: 5000,
        };
        let dup_echo = FrameHeader {
            frame_type: FRAME_OPEN,
            flags: FLAG_HALF_CLOSE | FLAG_NO_META,
            method_id: METHOD_ECHO,
            stream_id: 3,
            payload_len: 3,
            aux: 5000,
        };
        let mut dup_burst = Vec::new();
        dup_burst.extend_from_slice(&park_open.encode());
        dup_burst.extend_from_slice(b"wait");
        dup_burst.extend_from_slice(&dup_echo.encode());
        dup_burst.extend_from_slice(b"dup");
        raw.write_all(&dup_burst).unwrap();
        // Server closes connection on duplicate active stream_id without invoking METHOD_ECHO.
        let mut eof_buf = [0u8; 16];
        let n = raw.read(&mut eof_buf).unwrap_or(0);
        assert_eq!(
            n, 0,
            "duplicate active stream_id must close connection cleanly"
        );
        assert_eq!(
            handler.echo_calls.load(Ordering::Acquire),
            calls_before,
            "duplicate active stream_id must not invoke handler side effects"
        );
        if let Some(t) = handler.take_parked() {
            t.finish_err(RpcError::new(StatusCode::Cancelled, "cleanup"));
        }
    }

    // 5. SyncClientConn poisons itself on timeout (`is_healthy() == false`) and refuses reuse.
    let mut sync_cli = SyncClientConn::connect(server.addr(), ClientConnectConfig::default())
        .expect("sync connect");
    assert!(sync_cli.is_healthy());
    let short_opts = CallOptions::default().with_deadline(Duration::from_millis(40));
    let timeout_err = sync_cli
        .call_unary_slice(METHOD_PARK, b"wait-timeout", &short_opts)
        .unwrap_err();
    assert_eq!(timeout_err.code, StatusCode::DeadlineExceeded);
    assert!(!sync_cli.is_healthy());
    let reuse_err = sync_cli
        .call_unary_slice(METHOD_ECHO, b"after-poison", &opts)
        .unwrap_err();
    assert_eq!(reuse_err.code, StatusCode::Unavailable);
    if let Some(t) = handler.take_parked() {
        t.finish_err(RpcError::new(StatusCode::DeadlineExceeded, "timed out"));
    }

    drop(sync_cli);
    drop(mux);
    server.shutdown();
}

/// Parks `METHOD_PARK` calls and finishes them inside `flush_durable_batch`.
#[derive(Default)]
struct ParkedBurstHandler {
    pending: Mutex<Vec<(UnaryResponder, Vec<u8>)>>,
    flush_sizes: Mutex<Vec<usize>>,
    call_threads: Mutex<Vec<ThreadId>>,
    flush_threads: Mutex<Vec<ThreadId>>,
    fail_flush: AtomicBool,
    hold_parked: AtomicBool,
    gate: Option<Barrier>,
}

impl RpcHandler for ParkedBurstHandler {
    fn handle_unary(&self, _ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        Ok([b"ok:", req_body].concat())
    }

    fn handle_unary_async(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
        responder: &LazyResponder<'_>,
    ) -> Result<UnaryAction, RpcError> {
        self.call_threads
            .lock()
            .unwrap()
            .push(thread::current().id());
        if ctx.method_id == METHOD_GATE
            && let Some(gate) = &self.gate
        {
            gate.wait();
            gate.wait();
        }
        if ctx.method_id != METHOD_PARK {
            self.handle_unary_into(ctx, req_body, reply_out)?;
            return Ok(UnaryAction::Ready);
        }
        let ticket = responder.park()?;
        self.pending
            .lock()
            .unwrap()
            .push((ticket, req_body.to_vec()));
        Ok(UnaryAction::Pending)
    }

    fn flush_durable_batch(&self) -> Result<(), RpcError> {
        self.flush_threads
            .lock()
            .unwrap()
            .push(thread::current().id());
        let parked = if self.hold_parked.load(Ordering::Acquire) {
            Vec::new()
        } else {
            std::mem::take(&mut *self.pending.lock().unwrap())
        };
        self.flush_sizes.lock().unwrap().push(parked.len());
        for (ticket, body) in parked {
            ticket.finish_ok(&[b"done:", body.as_slice()].concat());
        }
        if self.fail_flush.load(Ordering::Acquire) {
            return Err(RpcError::new(
                StatusCode::DataLoss,
                "injected flush failure",
            ));
        }
        Ok(())
    }
}

const INLINE: u8 = FLAG_HALF_CLOSE | FLAG_NO_META;

fn raw_connect(server: &RvrpServer) -> TcpStream {
    let mut raw = TcpStream::connect(server.addr()).expect("raw connect");
    raw.set_nodelay(true).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let hp = HelloPayload {
        min_version: MIN_PROTOCOL_VERSION,
        max_version: CURRENT_PROTOCOL_VERSION,
        max_message_bytes: 32 * 1024,
        initial_stream_window: DEFAULT_STREAM_WINDOW,
        initial_conn_window: DEFAULT_CONN_WINDOW,
    }
    .encode();
    raw.write_all(&raw_frame(FRAME_HELLO, 0, 0, 0, 0, &hp))
        .unwrap();
    let (ack, _) = read_raw_frame(&mut raw);
    assert_eq!(ack.frame_type, FRAME_HELLO);
    raw
}

fn raw_frame(
    frame_type: u8,
    flags: u8,
    method_id: u16,
    stream_id: u32,
    aux: u32,
    body: &[u8],
) -> Vec<u8> {
    let hdr = FrameHeader {
        frame_type,
        flags,
        method_id,
        stream_id,
        payload_len: body.len() as u32,
        aux,
    };
    [&hdr.encode()[..], body].concat()
}

fn raw_open(flags: u8, method_id: u16, stream_id: u32, body: &[u8]) -> Vec<u8> {
    raw_frame(FRAME_OPEN, flags, method_id, stream_id, 5000, body)
}

fn read_raw_frame(raw: &mut TcpStream) -> (FrameHeader, Vec<u8>) {
    let mut rh = [0u8; FRAME_HEADER_LEN];
    raw.read_exact(&mut rh).expect("read frame header");
    let hdr = FrameHeader::decode(&rh);
    let mut body = vec![0u8; hdr.payload_len as usize];
    raw.read_exact(&mut body).expect("read frame body");
    (hdr, body)
}

fn start_parked_burst_server() -> (Arc<ParkedBurstHandler>, RvrpServer) {
    let handler = Arc::new(ParkedBurstHandler::default());
    let server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start server");
    (handler, server)
}

#[test]
fn parked_durable_burst_gets_one_flush_on_the_connection_thread() {
    let (handler, mut server) = start_parked_burst_server();
    let mut raw = raw_connect(&server);

    let mut burst = Vec::new();
    for i in 0..16u32 {
        let body = format!("d{i}");
        burst.extend(raw_open(
            INLINE | FLAG_DURABLE,
            METHOD_PARK,
            2 * i + 1,
            body.as_bytes(),
        ));
    }
    raw.write_all(&burst).unwrap();

    for i in 0..16u32 {
        let (hdr, body) = read_raw_frame(&mut raw);
        assert_eq!(hdr.frame_type, FRAME_DATA);
        assert_eq!(
            hdr.stream_id,
            2 * i + 1,
            "replies leave in the order finished"
        );
        assert_eq!(body, format!("done:d{i}").into_bytes());
    }
    assert_eq!(
        *handler.flush_sizes.lock().unwrap(),
        [16],
        "one flush for the whole read chunk, after all 16 calls were parked"
    );
    let call_threads = handler.call_threads.lock().unwrap();
    let conn_thread = call_threads[0];
    assert!(call_threads.iter().all(|t| *t == conn_thread));
    assert_eq!(*handler.flush_threads.lock().unwrap(), [conn_thread]);

    drop(raw);
    server.shutdown();
}

#[test]
fn replies_finished_in_the_flush_hook_precede_ready_replies_and_ping_ack() {
    let (handler, mut server) = start_parked_burst_server();
    let mut raw = raw_connect(&server);

    let mut chunk = Vec::new();
    chunk.extend(raw_open(INLINE, METHOD_ECHO, 1, b"a"));
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_PARK, 3, b"b"));
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_ECHO, 5, b"c"));
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_PARK, 7, b"d"));
    chunk.extend(raw_frame(FRAME_PING, 0, 0, 0, 42, &[]));
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_PARK, 9, b"e"));
    raw.write_all(&chunk).unwrap();

    let expect: [(u32, &[u8]); 4] = [(3, b"done:b"), (7, b"done:d"), (1, b"ok:a"), (5, b"ok:c")];
    for (sid, body) in expect {
        let (hdr, got) = read_raw_frame(&mut raw);
        assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, sid));
        assert_eq!(got, body);
    }
    let (ping, _) = read_raw_frame(&mut raw);
    assert_eq!(
        (ping.frame_type, ping.flags & FLAG_ACK, ping.aux),
        (FRAME_PING, FLAG_ACK, 42)
    );
    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 9));
    assert_eq!(got, b"done:e");
    assert_eq!(*handler.flush_sizes.lock().unwrap(), [2, 1]);

    drop(raw);
    server.shutdown();
}

#[test]
fn parked_calls_without_flag_durable_never_run_the_flush_hook() {
    let (handler, mut server) = start_parked_burst_server();
    let mut raw = raw_connect(&server);

    let mut chunk = Vec::new();
    chunk.extend(raw_open(INLINE, METHOD_PARK, 1, b"p"));
    chunk.extend(raw_open(INLINE, METHOD_ECHO, 3, b"q"));
    chunk.extend(raw_frame(FRAME_PING, 0, 0, 0, 7, &[]));
    raw.write_all(&chunk).unwrap();

    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 3));
    assert_eq!(got, b"ok:q");
    let (ping, _) = read_raw_frame(&mut raw);
    assert_eq!((ping.frame_type, ping.aux), (FRAME_PING, 7));
    assert!(handler.flush_sizes.lock().unwrap().is_empty());

    let (ticket, _) = handler.pending.lock().unwrap().pop().expect("parked call");
    ticket.finish_ok(b"late");
    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 1));
    assert_eq!(got, b"late");
    assert!(handler.flush_sizes.lock().unwrap().is_empty());

    drop(raw);
    server.shutdown();
}

#[test]
fn flush_hook_error_fails_ready_durable_replies_but_not_parked_ones() {
    let (handler, mut server) = start_parked_burst_server();
    handler.fail_flush.store(true, Ordering::Release);
    let mut raw = raw_connect(&server);

    let mut chunk = Vec::new();
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_PARK, 1, b"p"));
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_ECHO, 3, b"q"));
    chunk.extend(raw_open(INLINE, METHOD_ECHO, 5, b"r"));
    raw.write_all(&chunk).unwrap();

    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 1));
    assert_eq!(got, b"done:p");
    let (hdr, _) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_END_STREAM, 3));
    assert_eq!(hdr.aux, StatusCode::DataLoss as u32);
    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 5));
    assert_eq!(got, b"ok:r");
    assert_eq!(*handler.flush_sizes.lock().unwrap(), [1]);

    drop(raw);
    server.shutdown();
}

fn assert_closed_by_server(raw: &mut TcpStream) {
    match raw.read(&mut [0u8; 16]) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected the server to close the connection, got {other:?}"),
    }
}

#[test]
fn protocol_error_after_parked_durable_calls_flushes_once_and_closes() {
    // Finished in the hook: the reply is written before the connection closes.
    let (handler, mut server) = start_parked_burst_server();
    let mut raw = raw_connect(&server);
    let mut chunk = raw_open(INLINE | FLAG_DURABLE, METHOD_PARK, 1, b"p");
    chunk.extend(raw_frame(FRAME_HELLO, 0, 0, 0, 0, &[]));
    raw.write_all(&chunk).unwrap();
    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 1));
    assert_eq!(got, b"done:p");
    assert_closed_by_server(&mut raw);
    assert_eq!(*handler.flush_sizes.lock().unwrap(), [1]);
    server.shutdown();

    // Left parked by the hook: the responder outlives the connection and finishes into nothing.
    let (handler, mut server) = start_parked_burst_server();
    handler.hold_parked.store(true, Ordering::Release);
    let mut raw = raw_connect(&server);
    raw.write_all(&chunk).unwrap();
    assert_closed_by_server(&mut raw);
    assert_eq!(*handler.flush_sizes.lock().unwrap(), [0]);
    let (ticket, _) = handler.pending.lock().unwrap().pop().expect("parked call");
    assert!(ticket.is_cancelled());
    ticket.finish_ok(b"too late");
    server.shutdown();
}

/// Lets the gated call go even when the test panics, so the server can shut down.
struct ReleaseOnDrop<'a>(&'a Barrier);

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.wait();
    }
}

/// Holds the connection thread in a `METHOD_GATE` call while `chunk` and a half close are
/// sent, so the server reads both in one read.
fn send_last_chunk_with_eof(chunk: &[u8]) -> (Arc<ParkedBurstHandler>, RvrpServer, TcpStream) {
    let handler = Arc::new(ParkedBurstHandler {
        gate: Some(Barrier::new(2)),
        ..Default::default()
    });
    let server = RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::clone(&handler) as Arc<dyn RpcHandler>,
    )
    .expect("start server");
    let mut raw = raw_connect(&server);
    raw.write_all(&raw_open(INLINE, METHOD_GATE, 1, b"g"))
        .unwrap();
    let gate = handler.gate.as_ref().unwrap();
    gate.wait();
    let release = ReleaseOnDrop(gate);
    raw.write_all(chunk).unwrap();
    raw.shutdown(Shutdown::Write).unwrap();
    drop(release);
    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 1));
    assert_eq!(got, b"ok:g");
    (handler, server, raw)
}

#[test]
fn replies_to_the_chunk_read_with_end_of_stream_reach_a_half_closed_peer() {
    let mut chunk = raw_open(INLINE, METHOD_ECHO, 3, b"a");
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_ECHO, 5, b"b"));
    chunk.extend(raw_open(INLINE | FLAG_DURABLE, METHOD_PARK, 7, b"c"));
    let (handler, mut server, mut raw) = send_last_chunk_with_eof(&chunk);
    let expect: [(u32, &[u8]); 3] = [(7, b"done:c"), (3, b"ok:a"), (5, b"ok:b")];
    for (sid, body) in expect {
        let (hdr, got) = read_raw_frame(&mut raw);
        assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, sid));
        assert_eq!(got, body);
    }
    assert_closed_by_server(&mut raw);
    assert_eq!(*handler.flush_sizes.lock().unwrap(), [1]);
    server.shutdown();

    // Still parked at end of stream: cancelled, as on any disconnect, since a half close and
    // a full close look the same to the server.
    let mut chunk = raw_open(INLINE, METHOD_PARK, 3, b"p");
    chunk.extend(raw_open(INLINE, METHOD_ECHO, 5, b"q"));
    let (handler, mut server, mut raw) = send_last_chunk_with_eof(&chunk);
    let (hdr, got) = read_raw_frame(&mut raw);
    assert_eq!((hdr.frame_type, hdr.stream_id), (FRAME_DATA, 5));
    assert_eq!(got, b"ok:q");
    assert_closed_by_server(&mut raw);
    assert!(handler.flush_sizes.lock().unwrap().is_empty());
    let (ticket, _) = handler.pending.lock().unwrap().pop().expect("parked call");
    assert!(ticket.is_cancelled());
    ticket.finish_ok(b"too late");
    server.shutdown();
}
