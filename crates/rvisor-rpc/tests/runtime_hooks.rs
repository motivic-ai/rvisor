#![forbid(unsafe_code)]

//! Integration tests for additive `rvisor-rpc` runtime hooks:
//! 1. `unix://` listener & client transport (Rust `SyncClientConn`, `ClientConn`, and Python runtime).
//! 2. Zero-alloc `handle_unary_into` + lock-hoisted pipelined `FLAG_DURABLE` `flush_durable_batch`
//!    group-commit coalescing + `SyncClientConn::call_unary_batch`.
//! 3. Non-spawning lazy parking (`handle_unary_async` + `LazyResponder` / `UnaryResponder`),
//!    sibling non-blocking progress, far-end `CANCEL`, drop-guard safety, and `GOAWAY` drain.
//! 4. `RvrpServerConfig::max_connections` admission control and RAII slot reclamation.
//! 5. Adaptive `max_read_bytes_per_tick` scaling on multi-megabyte (4 MiB) payloads.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, LazyResponder, MAX_READ_BYTES_PER_TICK,
    RequestContext, RpcError, RpcHandler, RvrpServer, RvrpServerConfig, StatusCode, SyncClientConn,
    UnaryAction, UnaryCall, UnaryResponder, data_method_id, effective_read_cap_per_tick,
};

const METHOD_ECHO: u16 = data_method_id(0x01);
const METHOD_PARK: u16 = data_method_id(0x02);
const METHOD_DROP_RESPONDER: u16 = data_method_id(0x03);
const METHOD_FORGET_PARK: u16 = data_method_id(0x04);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct HooksTestHandler {
    flush_calls: AtomicUsize,
    fail_flush: AtomicBool,
    parked: Mutex<Vec<UnaryResponder>>,
}

impl HooksTestHandler {
    fn new() -> Arc<Self> {
        Arc::new(Self {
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
