//! Unit and live mTLS integration tests for background worker SVID renewal (`POST /v1/renew`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_svid::{
    ControlPlaneEndpoints, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, EnrollmentConfig,
    EnrollmentHttpConfig, EnrollmentHttpServer, JoinTokenStore, ParsedCert, PemSvidReloader,
    RevocationStore, RotatingSvidStore, ServiceMtlsClientConfig, ServiceMtlsConnector,
    ServiceMtlsListener, ServiceMtlsServerConfig, SvidId, SvidPemPaths, SvidRole, SvidRoleKind,
    TwoLoopAuthority, WorkerEnrollmentService, load_svid_from_pem_files, now_unix_secs,
    write_svid_pem_files,
};

use super::{
    ParsedRenewUrl, SvidRenewConfig, needs_renewal, parse_renew_url, renew_once,
    run_svid_renew_loop_with_wait, time_until_renewal,
};

#[test]
fn parse_renew_url_validates_https_host_port_and_path() {
    assert_eq!(
        parse_renew_url("https://127.0.0.1:8443/v1/renew").unwrap(),
        ParsedRenewUrl {
            host: "127.0.0.1".to_owned(),
            port: 8443,
            path: "/v1/renew".to_owned(),
        }
    );
    assert_eq!(
        parse_renew_url("https://api.us-west.rvisor.internal:8443/internal/v1/workers/svid/renew")
            .unwrap(),
        ParsedRenewUrl {
            host: "api.us-west.rvisor.internal".to_owned(),
            port: 8443,
            path: "/internal/v1/workers/svid/renew".to_owned(),
        }
    );
    assert_eq!(
        parse_renew_url("https://[::1]:9443").unwrap(),
        ParsedRenewUrl {
            host: "::1".to_owned(),
            port: 9443,
            path: "/v1/renew".to_owned(),
        }
    );
    assert_eq!(
        parse_renew_url("https://enroll.rvisor.internal").unwrap(),
        ParsedRenewUrl {
            host: "enroll.rvisor.internal".to_owned(),
            port: 443,
            path: "/v1/renew".to_owned(),
        }
    );

    // Non-HTTPS and malformed URLs fail closed.
    assert!(parse_renew_url("http://127.0.0.1:8443/v1/renew").is_err());
    assert!(parse_renew_url("127.0.0.1:8443/v1/renew").is_err());
    assert!(parse_renew_url("https://").is_err());
    assert!(parse_renew_url("https://127.0.0.1:0/v1/renew").is_err());
    assert!(parse_renew_url("https://[::1/v1/renew").is_err());
    assert!(parse_renew_url("https://127.0.0.1:8443/v1/renew\r\nEvil: 1").is_err());
}

#[test]
fn renewal_window_triggers_at_half_remaining_ttl() {
    // 1000s TTL: [1000, 2000]. 50% remaining threshold is at t = 1500.
    assert!(!needs_renewal(1000, 2000, 1200, 0.5));
    assert_eq!(
        time_until_renewal(1000, 2000, 1200, 0.5),
        Duration::from_secs(300)
    );

    assert!(needs_renewal(1000, 2000, 1500, 0.5));
    assert_eq!(time_until_renewal(1000, 2000, 1500, 0.5), Duration::ZERO);

    assert!(needs_renewal(1000, 2000, 1900, 0.5));
    assert!(needs_renewal(1000, 2000, 2500, 0.5));
}

#[test]
fn live_mtls_renewal_loop_updates_pem_files_atomically_and_reloads_store() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let now = now_unix_secs();

    let authority = Arc::new(RwLock::new(
        TwoLoopAuthority::new(
            "rvisor.test",
            now - 10,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("create authority"),
    ));

    // Issue API server leaf for the enrollment mTLS listener and an initial worker leaf
    // that is already past 50% of its TTL so the renewal loop triggers immediately.
    let (api_leaf, initial_worker_leaf, trust_bundle) = {
        let auth = authority.read().unwrap();
        let api_id = SvidId::from_role("rvisor.test", &SvidRole::api("us-west", "api-1")).unwrap();
        let worker_id =
            SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "worker-1")).unwrap();
        let api_leaf = auth.issue_leaf(&api_id, now - 10, 3600).unwrap();
        // Issued 80s ago with 100s TTL -> 20% remaining (well below 50% threshold).
        let worker_leaf = auth.issue_leaf(&worker_id, now - 80, 100).unwrap();
        let bundle = (*auth.trust_bundle_store().current()).clone();
        (api_leaf, worker_leaf, bundle)
    };

    let mut enroll_cfg = EnrollmentConfig::new("us-west", ControlPlaneEndpoints::default());
    enroll_cfg.leaf_ttl_secs = 3600;
    let service = Arc::new(WorkerEnrollmentService::new(
        Arc::clone(&authority),
        Arc::new(JoinTokenStore::new()),
        Arc::new(RevocationStore::new("rvisor.test")),
        None,
        enroll_cfg,
    ));

    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).unwrap());
    let mtls_listener = ServiceMtlsListener::bind(
        "127.0.0.1:0".parse().unwrap(),
        ServiceMtlsServerConfig::new(
            "rvisor.test",
            "",
            vec![SvidRoleKind::Worker, SvidRoleKind::Api],
            api_resolver,
            service.trust_bundle_store(),
        ),
    )
    .expect("bind enrollment mTLS listener");

    let enroll_server = EnrollmentHttpServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        Some(mtls_listener),
        Arc::clone(&service),
        EnrollmentHttpConfig::default(),
    )
    .expect("start EnrollmentHttpServer");
    let mtls_addr = enroll_server.mtls_addr().expect("mtls addr");

    // Write the initial worker PEM files to disk and initialize PemSvidReloader.
    let paths = SvidPemPaths::new(
        tmp.path().join("worker.pem"),
        tmp.path().join("worker-key.pem"),
        tmp.path().join("trust-bundle.pem"),
        "rvisor.test",
    );
    write_svid_pem_files(&paths, &initial_worker_leaf, &trust_bundle)
        .expect("write initial worker PEMs");

    let loaded = load_svid_from_pem_files(&paths).expect("load initial worker PEMs");
    let initial_serial = ParsedCert::from_der(loaded.leaf.cert_chain_der[0].as_ref())
        .expect("parse initial leaf")
        .serial;
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded)
        .with_expected_role(SvidRoleKind::Worker);

    let renew_cfg = SvidRenewConfig::new(
        format!("https://{mtls_addr}/v1/renew"),
        paths.clone(),
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
    )
    .with_reloader(reloader.clone())
    .with_check_interval(Duration::from_millis(50))
    .with_retry_backoff(Duration::from_millis(25), Duration::from_millis(100));

    // Verify direct single-shot renew_once works and updates files + mode 0600 + reloader.
    let outcome = renew_once(&renew_cfg).expect("renew_once");
    assert_eq!(outcome.worker_id.as_deref(), Some("worker-1"));
    assert!(outcome.reloaded);
    assert_eq!(reloader.reloads_succeeded(), 1);

    let after_once = load_svid_from_pem_files(&paths).expect("load renewed PEMs");
    let after_once_serial = ParsedCert::from_der(after_once.leaf.cert_chain_der[0].as_ref())
        .expect("parse renewed leaf")
        .serial;
    assert_ne!(
        after_once_serial, initial_serial,
        "renewed certificate must have a fresh serial"
    );
    assert!(
        after_once.leaf.not_after_unix_secs > loaded.leaf.not_after_unix_secs,
        "renewed certificate must extend validity window"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key_mode = std::fs::metadata(&paths.private_key)
            .expect("stat private key")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600, "renewed private key must have mode 0600");
    }

    // Re-write a near-expiry leaf and verify the background loop triggers renewal automatically
    // and exits cleanly when shutdown is signaled.
    write_svid_pem_files(&paths, &initial_worker_leaf, &trust_bundle)
        .expect("restore near-expiry worker PEMs");
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_sync = Arc::new((Mutex::new(false), Condvar::new()));
    let bg_shutdown = Arc::clone(&shutdown);
    let bg_sync = Arc::clone(&shutdown_sync);
    let bg_cfg = renew_cfg.clone();

    let handle = thread::spawn(move || {
        run_svid_renew_loop_with_wait(
            bg_cfg,
            || bg_shutdown.load(Ordering::Acquire),
            |dur| {
                let (mu, cv) = &*bg_sync;
                let guard = mu.lock().unwrap();
                if *guard {
                    return true;
                }
                let (guard, _) = cv.wait_timeout(guard, dur).unwrap();
                *guard
            },
        );
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while reloader.reloads_succeeded() < 2 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background SVID renewal loop"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Signal shutdown and verify immediate clean exit.
    shutdown.store(true, Ordering::Release);
    {
        let (mu, cv) = &*shutdown_sync;
        *mu.lock().unwrap() = true;
        cv.notify_all();
    }
    handle.join().expect("join svid-renew thread");

    // Verify the reloaded in-memory resolver can still complete an mTLS handshake cleanly.
    let connector = ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
        "rvisor.test",
        None,
        vec![SvidRoleKind::Api],
        loaded.resolver,
        loaded.trust_bundle,
    ))
    .expect("build verification connector");
    let (_stream, peer) = connector
        .connect(mtls_addr)
        .expect("mTLS handshake with reloaded worker SVID must succeed");
    assert_eq!(peer.role_kind, SvidRoleKind::Api);

    drop(enroll_server);
}
