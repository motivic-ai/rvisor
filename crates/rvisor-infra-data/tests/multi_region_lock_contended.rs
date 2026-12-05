#![forbid(unsafe_code)]

//! Multi-region integration test verifying that a forwarded `LockAcquire` with `wait_ms > 0`
//! that times out on a held `Global` lock returns `DataError::LockContended` (status `7`)
//! carrying the active holder's metadata rather than `DataError::Timeout`.

use std::collections::HashMap;
use std::sync::Arc;

use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BoundAddress, Consistency, CreateOrOpenReq, DataClient, DataError, DataServer, DataService,
    DataServiceConfig, ListenEndpoint, LocalWalDataLog, LockMode, ObjectKind, StatusCode,
    SystemClock,
};

#[test]
fn forwarded_lock_acquire_wait_expiry_returns_lock_contended_not_timeout() {
    let svc_us = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "us-west".into(),
                region_id: 1,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open us-west service"),
    );
    let srv_us = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_us),
    )
    .expect("bind us-west")
    .spawn();
    let BoundAddress::Tcp(addr_us) = *srv_us.bound_addr() else {
        panic!("expected TCP address for us-west");
    };

    let mut eu_remotes = HashMap::new();
    eu_remotes.insert("us-west".into(), addr_us.to_string());
    let svc_eu = Arc::new(
        DataService::open(
            DataServiceConfig {
                region_name: "eu-west".into(),
                region_id: 2,
                remote_regions: eu_remotes,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open eu-west service"),
    );
    let srv_eu = DataServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_eu),
    )
    .expect("bind eu-west")
    .spawn();
    let BoundAddress::Tcp(addr_eu) = *srv_eu.bound_addr() else {
        panic!("expected TCP address for eu-west");
    };

    let mut client_us = DataClient::connect_tcp(addr_us).expect("connect us-west");
    let mut client_eu = DataClient::connect_tcp(addr_eu).expect("connect eu-west");

    let mut req = CreateOrOpenReq::named(ObjectKind::Lock, "multi.lock", "global-mutex");
    req.consistency = Consistency::Global;
    req.home_region = "us-west".into();
    let lock_us = client_us.create_or_open(&req).expect("create lock on us");
    let lock_eu = client_eu.create_or_open(&req).expect("open lock on eu");

    let grant = client_us
        .lock_acquire(
            lock_us.object_id,
            "holder-us",
            LockMode::Exclusive,
            30_000,
            0,
        )
        .expect("us-west acquires global lock");

    // Forwarded LockAcquire with wait_ms > 0 from eu-west waits on us-west and, upon wait
    // expiry, must surface DataError::LockContended (status 7) with the active holder's token,
    // expiry, and holder id — NOT DataError::Timeout.
    let err = client_eu
        .lock_acquire(
            lock_eu.object_id,
            "holder-eu",
            LockMode::Exclusive,
            30_000,
            50,
        )
        .expect_err("contended forwarded acquire must fail");
    assert_eq!(
        err.status_code(),
        StatusCode::LockContended,
        "expected LockContended (status 7), got {err:?}"
    );
    match err {
        DataError::LockContended {
            current_token,
            expires_at_ms,
            msg,
        } => {
            assert_eq!(current_token, grant.fencing_token);
            assert_eq!(expires_at_ms, grant.expires_at_ms);
            assert!(
                msg.contains("holder-us"),
                "LockContended message should name active holder: {msg}"
            );
        }
        other => panic!("expected DataError::LockContended, got {other:?}"),
    }

    // Releasing on the home region allows a subsequent forwarded acquire to succeed.
    client_us
        .lock_release(lock_us.object_id, "holder-us", grant.fencing_token)
        .expect("release global lock on us");
    let eu_grant = client_eu
        .lock_acquire(
            lock_eu.object_id,
            "holder-eu",
            LockMode::Exclusive,
            30_000,
            50,
        )
        .expect("eu-west acquires global lock after release");
    assert!(eu_grant.fencing_token > grant.fencing_token);
}
