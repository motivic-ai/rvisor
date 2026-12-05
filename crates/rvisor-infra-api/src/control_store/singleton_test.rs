use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    DataServer, DataService, DataServiceConfig, DurabilityMode, ListenEndpoint, LocalWalDataLog,
    SystemClock,
};

use super::super::client::{ControlStore, ControlStoreConfig};
use super::*;

#[test]
fn always_leader_mode_is_leader_until_shutdown() {
    let gate = SingletonLeaseGate::always_leader("lease.test");
    assert!(gate.is_leader());
    assert_eq!(gate.fencing_token(), Some(FencingToken(1)));
    assert_eq!(gate.lease_name(), "lease.test");
    gate.shutdown();
    assert!(!gate.is_leader());
    assert_eq!(gate.fencing_token(), None);
}

#[test]
fn two_gates_enforce_mutual_exclusion_and_failover() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-singleton-unit-")
        .tempdir()
        .expect("tempdir");
    let wal =
        Arc::new(LocalWalDataLog::open(dir.path(), DurabilityMode::InMemory).expect("open wal"));
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            wal,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open service"),
    );
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind")
        .spawn();

    let store = ControlStore::new(ControlStoreConfig::new(vec![
        server.bound_addr().to_string(),
    ]))
    .expect("control store");

    let gate_a = SingletonLeaseGate::start(
        store.clone(),
        SingletonLeaseConfig::new("lease.unit_failover", "front-a", 600),
    )
    .expect("start gate a");
    let gate_b = SingletonLeaseGate::start(
        store,
        SingletonLeaseConfig::new("lease.unit_failover", "front-b", 600),
    )
    .expect("start gate b");

    assert!(gate_a.is_leader(), "front-a should win initial lease");
    assert!(
        !gate_b.is_leader(),
        "front-b must not hold lease while front-a is leader"
    );
    let token_a = gate_a.fencing_token().expect("token a");

    // Shut down front-a -> front-b must take over with a strictly higher fencing token.
    gate_a.shutdown();
    assert!(!gate_a.is_leader());

    let deadline = Instant::now() + Duration::from_secs(2);
    while !gate_b.is_leader() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        gate_b.is_leader(),
        "front-b should acquire leadership after front-a shuts down"
    );
    let token_b = gate_b.fencing_token().expect("token b");
    assert!(
        token_b.0 > token_a.0,
        "fencing token must increase across failover ({} > {})",
        token_b.0,
        token_a.0
    );

    gate_b.shutdown();
    server.shutdown();
}
