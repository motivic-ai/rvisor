use std::sync::Arc;

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    DataServer, DataService, DataServiceConfig, DurabilityMode, ListenEndpoint, LocalWalDataLog,
    SystemClock,
};

use super::*;

#[test]
fn config_rejects_empty_data_addrs() {
    let err = ControlStore::new(ControlStoreConfig::new(Vec::new())).unwrap_err();
    assert!(matches!(err, ControlStoreError::InvalidConfig(_)));
}

#[test]
fn control_store_dict_and_lock_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("rvisor-ctrl-store-unit-")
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

    let cfg = ControlStoreConfig::new(vec![server.bound_addr().to_string()]);
    let store = ControlStore::new(cfg).expect("control store");
    assert_eq!(store.namespace(), CONTROL_NAMESPACE);
    assert!(!store.is_mtls());

    store
        .dict_put_bounded("unit.dict", 16, 60_000, b"k1", b"v1", true)
        .expect("put");
    let got = store
        .dict_get_bounded("unit.dict", 16, 60_000, b"k1")
        .expect("get");
    assert_eq!(got.as_deref(), Some(b"v1".as_slice()));

    store
        .dict_cas("unit.dict", b"k1", Some(b"v1"), Some(b"v2"), true)
        .expect("cas");
    let scanned = store
        .dict_scan_prefix("unit.dict", 16, 60_000, b"k", 10)
        .expect("scan");
    assert_eq!(scanned, vec![(b"k1".to_vec(), b"v2".to_vec())]);

    let acq = store
        .lock_acquire("unit.lock", "holder-a", 5_000, 0)
        .expect("acquire");
    let renewed = store
        .lock_renew("unit.lock", "holder-a", acq.fencing_token, 5_000)
        .expect("renew");
    assert_eq!(renewed.fencing_token, acq.fencing_token);
    store
        .lock_release("unit.lock", "holder-a", acq.fencing_token)
        .expect("release");

    server.shutdown();
}

#[test]
fn dedicated_error_updates_and_clears_preferred_leader() {
    let cfg = ControlStoreConfig::new(vec!["127.0.0.1:1001".into(), "127.0.0.1:1002".into()]);
    let store = ControlStore::new(cfg).expect("control store");

    // NotLeader with an explicit leader hint pins the new leader first.
    store.note_dedicated_error(
        "127.0.0.1:1001",
        &DataError::NotLeader {
            leader_addr: "127.0.0.1:1002".to_owned(),
            msg: "stepped down".to_owned(),
        },
    );
    let candidates = store.candidate_addrs();
    assert_eq!(candidates[0], "127.0.0.1:1002");

    // NotLeader without a hint clears a demoted preferred_leader so rotation tries another seed.
    store.note_dedicated_error(
        "127.0.0.1:1002",
        &DataError::NotLeader {
            leader_addr: String::new(),
            msg: "no leader".to_owned(),
        },
    );
    let first_after_clear = store.candidate_addrs();
    let second_after_clear = store.candidate_addrs();
    assert_ne!(
        first_after_clear[0], second_after_clear[0],
        "clearing preferred_leader must rotate across configured seeds"
    );

    // Transport failure on preferred_leader also clears it.
    store.note_not_leader("127.0.0.1:1001", "127.0.0.1:1002");
    assert_eq!(store.candidate_addrs()[0], "127.0.0.1:1002");
    store.note_dedicated_error(
        "127.0.0.1:1002",
        &DataError::Io("connection reset".to_owned()),
    );
    let after_io_1 = store.candidate_addrs();
    let after_io_2 = store.candidate_addrs();
    assert_ne!(after_io_1[0], after_io_2[0]);
}
