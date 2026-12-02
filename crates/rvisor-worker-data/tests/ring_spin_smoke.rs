#![forbid(unsafe_code)]

//! Smoke test exercising `benches/ring_spin.rs` so the spin benchmark stays compiling and green
//! under default `cargo test -p rvisor-worker-data`, plus deterministic verification of the wired
//! time-bounded spin defaults across `WorkerDataDaemon`, `LocalShmQueue`, and `WardenDataClient`.

#[allow(dead_code, unused_imports)]
#[path = "../benches/ring_spin.rs"]
mod ring_spin;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_ring::{RingConfig, SpinPolicy};
use rvisor_worker_data::{
    CliParseOutcome, DEFAULT_DATA_SPIN_BUDGET, DEFAULT_SHM_QUEUE_SPIN_ITERS, UpstreamDataRelay,
    WorkerDataConfig, WorkerDataDaemon, WorkerDataError, create_local_shm_queue,
    default_shm_queue_ring_config, parse_cli_args,
};

use ring_spin::warden_data::{DEFAULT_WARDEN_SPIN_BUDGET, WardenDataClient};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static CTR: AtomicU64 = AtomicU64::new(0);
        let id = CTR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Answers after `0`, as an upstream a network away would.
struct SlowUpstream(Duration);

impl UpstreamDataRelay for SlowUpstream {
    fn forward(
        &self,
        _job_id: JobId,
        _object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError> {
        std::thread::sleep(self.0);
        Ok(payload.to_vec())
    }
}

struct EchoUpstream;

impl UpstreamDataRelay for EchoUpstream {
    fn forward(
        &self,
        _job_id: JobId,
        object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError> {
        if object_id == 0 {
            return Err(WorkerDataError::Upstream("simulated upstream error".into()));
        }
        Ok(payload.to_vec())
    }
}

#[test]
fn ring_spin_bench_smoke() {
    ring_spin::run_smoke();
}

#[test]
fn spin_policy_defaults_and_upstream_restore() {
    // 1. WorkerDataConfig and CLI default to 20 us time-bounded spin; explicit --spin-iters overrides.
    assert_eq!(
        WorkerDataConfig::default().ring_spin_policy,
        SpinPolicy::Duration(DEFAULT_DATA_SPIN_BUDGET)
    );
    let default_cli = parse_cli_args(&[
        "--listen".into(),
        "unix:///nonexistent/ring-spin.sock".into(),
    ])
    .expect("parse default cli");
    match default_cli {
        CliParseOutcome::Run(cli) => {
            assert_eq!(
                cli.spin_policy,
                SpinPolicy::Duration(DEFAULT_DATA_SPIN_BUDGET)
            );
        }
        other => panic!("unexpected cli outcome: {other:?}"),
    }
    let explicit_cli = parse_cli_args(&[
        "--listen".into(),
        "unix:///nonexistent/ring-spin.sock".into(),
        "--spin-iters".into(),
        "256".into(),
    ])
    .expect("parse explicit spin-iters cli");
    match explicit_cli {
        CliParseOutcome::Run(cli) => {
            assert_eq!(cli.spin_iters, 256);
            assert_eq!(cli.spin_policy, SpinPolicy::Iters(256));
        }
        other => panic!("unexpected cli outcome: {other:?}"),
    }

    // 2. LocalShmQueue takes its spin from the `RingConfig` it is given, the default included.
    let (prod, cons) =
        create_local_shm_queue(default_shm_queue_ring_config()).expect("create default shm queue");
    assert_eq!(
        prod.spin_policy(),
        SpinPolicy::Iters(DEFAULT_SHM_QUEUE_SPIN_ITERS)
    );
    assert_eq!(
        cons.spin_policy(),
        SpinPolicy::Iters(DEFAULT_SHM_QUEUE_SPIN_ITERS)
    );

    let custom_cfg = RingConfig::new(64 * 1024, 4096)
        .expect("valid ring config")
        .with_spin_iters(0);
    let (prod0, cons0) = create_local_shm_queue(custom_cfg).expect("create zero-spin shm queue");
    assert_eq!(prod0.spin_policy(), SpinPolicy::Iters(0));
    assert_eq!(cons0.spin_policy(), SpinPolicy::Iters(0));

    // 3. WardenDataClient::connect_unix applies 20 us budget, and upstream_relay restores policy
    // on both Ok and Err responses.
    let dir = TempDirGuard::new("ring-spin-defaults");
    let sock = dir.0.join("relay.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("create daemon")
        .with_upstream_relay(Arc::new(EchoUpstream));
    let handle = daemon.start_unix(&sock).expect("start unix daemon");

    let mut client = WardenDataClient::connect_unix(&sock, JobId::new(0, 1)).expect("connect unix");
    let expected = SpinPolicy::Duration(DEFAULT_WARDEN_SPIN_BUDGET);
    assert_eq!(client.spin_policy(), (expected, expected));

    let reply = client.upstream_relay(7, b"hello").expect("upstream ok");
    assert_eq!(reply, b"hello");
    assert_eq!(client.spin_policy(), (expected, expected));

    assert!(client.upstream_relay(0, b"fail").is_err());
    assert_eq!(client.spin_policy(), (expected, expected));

    let custom = SpinPolicy::Duration(Duration::from_micros(5));
    client.set_spin_policy(custom);
    let _ = client
        .upstream_relay(7, b"custom")
        .expect("upstream custom ok");
    assert_eq!(client.spin_policy(), (custom, custom));

    client.close();
    handle.shutdown();
}

/// Decision 3 of the `ring_spin` record: the warden does not spin for a forwarded reply. With a
/// budget of a second and an upstream a millisecond away, a client that spun would never sleep.
#[test]
fn a_forwarded_request_sleeps_for_its_reply_whatever_the_clients_budget() {
    let dir = TempDirGuard::new("ring-spin-forward-sleeps");
    let sock = dir.0.join("relay.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("create daemon")
        .with_upstream_relay(Arc::new(SlowUpstream(Duration::from_millis(1))));
    let handle = daemon.start_unix(&sock).expect("start unix daemon");

    let mut client = WardenDataClient::connect_unix(&sock, JobId::new(0, 1)).expect("connect unix");
    client.set_spin_policy(SpinPolicy::Duration(Duration::from_secs(1)));
    let before = client.rx_wake_count();
    for _ in 0..5 {
        assert_eq!(client.upstream_relay(7, b"x").expect("forwarded"), b"x");
    }
    assert!(
        client.rx_wake_count() - before >= 5,
        "slept {} times for 5 forwarded replies",
        client.rx_wake_count() - before
    );

    client.close();
    handle.shutdown();
}
