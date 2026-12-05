use super::ingress_model::ReleasedLabels;
use super::*;
use crate::service_auth::ServiceAuthMode;
use rvisor_protocol::JobId;
use rvisor_protocol::ProjectId;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[test]
fn alias_directory_isolates_tenants_and_supports_network_lookup() {
    let dir = TenantAliasDirectory::new();
    let b1 = dir.set(1, 100, "Web-App", JobId::new(0, 100)).unwrap();
    assert_eq!(b1.alias, "web-app");

    let b2 = dir.set(2, 200, "web-app", JobId::new(0, 200)).unwrap();
    assert_eq!(b2.job_id, JobId::new(0, 200));

    assert_eq!(dir.get(1, "WEB-APP").unwrap().job_id, JobId::new(0, 100));
    assert_eq!(dir.get(2, "web-app").unwrap().job_id, JobId::new(0, 200));
    assert_eq!(dir.get(3, "web-app"), None);

    assert_eq!(
        dir.lookup_by_network(100, "web-app"),
        Some(JobId::new(0, 100))
    );
    assert_eq!(
        dir.lookup_by_network(200, "web-app"),
        Some(JobId::new(0, 200))
    );
    assert_eq!(dir.lookup_by_network(100, "missing"), None);

    assert!(dir.delete(1, "web-app").is_some());
    assert_eq!(dir.get(1, "web-app"), None);
    assert_eq!(dir.get(2, "web-app").unwrap().job_id, JobId::new(0, 200));
}

#[test]
fn ingress_directory_enforces_domain_isolation_and_fail_closed_verification() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let v0 = dir.directory_version();

    let single_target = IngressTarget::SingleJob {
        job_id: JobId::new(0, 5),
        network_id: 10,
        port: 8080,
        tls_mode: IngressTlsMode::Terminate,
        auth_mode: Default::default(),
    };

    // 1. Platform wildcard single label accepted and resolves immediately.
    let r = dir
        .upsert_route(
            1,
            false,
            "My-App.Apps.Rvisor.Local",
            ExposureMode::SharedProxy,
            single_target.clone(),
            None,
        )
        .unwrap();
    assert_eq!(r.hostname, "my-app.apps.rvisor.local");
    assert!(dir.directory_version() > v0);

    match dir.lookup("MY-APP.APPS.RVISOR.LOCAL.") {
        IngressLookupOutcome::Resolved(rec) => {
            assert_eq!(rec.hostname, "my-app.apps.rvisor.local");
            assert_eq!(rec.domain_kind, DomainKind::PlatformWildcard);
            assert_eq!(rec.cert_id, PLATFORM_WILDCARD_CERT_ID);
        }
        other => panic!("expected Resolved, got {other:?}"),
    }

    // 2. Multi-label or >63 byte platform label rejected; api.*/console.* strictly rejected!
    assert!(matches!(
        dir.upsert_route(
            1,
            false,
            "nested.sub.apps.rvisor.local",
            ExposureMode::SharedProxy,
            single_target.clone(),
            None,
        ),
        Err(DirectoryError::InvalidPlatformLabel(_))
    ));
    let long_label = format!("{}.apps.rvisor.local", "a".repeat(64));
    assert!(matches!(
        dir.upsert_route(
            1,
            false,
            &long_label,
            ExposureMode::SharedProxy,
            single_target.clone(),
            None,
        ),
        Err(DirectoryError::InvalidHostname(_))
    ));
    // Internal whitespace in hostname must be rejected before label splitting (Minor 2).
    assert!(matches!(
        normalize_hostname("foo . bar.com"),
        Err(DirectoryError::InvalidHostname(_))
    ));

    for forbidden in [
        "api.rvisor.dev",
        "console.rvisor.dev",
        "foo.api.rvisor.dev",
        "api.apps.rvisor.local",
        "console.apps.rvisor.local",
        "api.rvisor.local",
        "console.rvisor.local",
    ] {
        assert!(
            matches!(
                dir.register_custom_domain(1, forbidden),
                Err(DirectoryError::ReservedControlPlaneDomain(_))
            ),
            "expected {forbidden} to be rejected"
        );
        assert!(
            matches!(
                dir.upsert_route(
                    1,
                    false,
                    forbidden,
                    ExposureMode::DedicatedUrl,
                    single_target.clone(),
                    None,
                ),
                Err(DirectoryError::ReservedControlPlaneDomain(_))
            ),
            "expected route on {forbidden} to be rejected"
        );
    }

    // Unrelated customer domains like `api.customer.com` are NOT blocked (Minor 8)
    // unless explicitly added via `add_reserved_domain`.
    assert!(dir.register_custom_domain(1, "api.customer.com").is_ok());
    dir.add_reserved_domain("control.customer.com").unwrap();
    assert!(matches!(
        dir.register_custom_domain(1, "control.customer.com"),
        Err(DirectoryError::ReservedControlPlaneDomain(_))
    ));

    // 3. Custom domain starts PendingOwnership -> FAILS CLOSED even with route attached!
    let pending = dir.register_custom_domain(1, "App.Example.COM").unwrap();
    let txt_token = match &pending.ownership {
        DomainOwnership::PendingOwnership { txt_token } => txt_token.clone(),
        other => panic!("expected PendingOwnership, got {other:?}"),
    };
    dir.upsert_route(
        1,
        false,
        "app.example.com",
        ExposureMode::DedicatedUrl,
        IngressTarget::ReplicaPool {
            service_id: "svc-frontend".into(),
            tenant_id: 1,
            balancing_policy: BalancingPolicy::BoundedConsistentHash {
                key: "session".into(),
                load_bound: 125,
            },
            scale_from_zero: true,
            drain_timeout_ms: 15_000,
            hold_timeout_ms: None,
            max_held: None,
            auth_mode: Default::default(),
            replicas: vec![ReplicaEndpoint {
                job_id: JobId::new(1, 2),
                address: ReplicaAddress::Endpoint("[fd00::1:2]:8443".into()),
                state: ReplicaState::Ready,
                reported_load_score: 12,
            }],
        },
        Some(99),
    )
    .unwrap();

    assert!(matches!(
        dir.lookup("app.example.com"),
        IngressLookupOutcome::BlockedUnverified {
            reason: "domain_pending_ownership",
            ..
        }
    ));

    // ACME HTTP-01 challenge works while PendingOwnership.
    dir.set_acme_http01(1, false, "app.example.com", "tok123", "tok123.thumbprint")
        .unwrap();
    assert_eq!(
        dir.lookup_acme_http01("APP.EXAMPLE.COM", "tok123")
            .unwrap()
            .key_authorization,
        "tok123.thumbprint"
    );

    // Tenant self-verification must be rejected even with the valid TXT token (B7).
    assert!(matches!(
        dir.verify_custom_domain(1, false, "app.example.com", &txt_token),
        Err(DirectoryError::Forbidden(_))
    ));

    // Wrong TXT token fails verification even for admin.
    assert_eq!(
        dir.verify_custom_domain(1, true, "app.example.com", "wrong-token"),
        Err(DirectoryError::InvalidVerificationToken)
    );

    // Correct TXT token from admin transitions to Verified, bumps directory_version, and lookup resolves!
    let v_before_verify = dir.directory_version();
    let verified = dir
        .verify_custom_domain(1, true, "app.example.com", &txt_token)
        .unwrap();
    assert!(matches!(
        verified.ownership,
        DomainOwnership::Verified { tenant_id: 1, .. }
    ));
    let v_after_verify = dir.directory_version();
    assert!(v_after_verify > v_before_verify);

    match dir.lookup("APP.EXAMPLE.COM") {
        IngressLookupOutcome::Resolved(rec) => {
            assert_eq!(rec.directory_version, v_after_verify);
            assert_eq!(rec.exposure_mode, ExposureMode::DedicatedUrl);
            assert_eq!(rec.cert_id, 99);
        }
        other => panic!("expected Resolved after verify, got {other:?}"),
    }

    // Revoking immediately fails closed on both route lookup and ACME token lookup!
    let v_before_revoke = dir.directory_version();
    let revoked = dir
        .revoke_custom_domain(1, false, "app.example.com")
        .unwrap();
    assert_eq!(revoked.ownership, DomainOwnership::Revoked);
    assert!(dir.directory_version() > v_before_revoke);
    assert!(matches!(
        dir.lookup("app.example.com"),
        IngressLookupOutcome::BlockedRevoked { .. }
    ));
    assert!(
        dir.lookup_acme_http01("app.example.com", "tok123")
            .is_none()
    );
}

#[test]
fn certificate_key_source_redacts_private_key_and_gates_signer_access() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let certs = CertificateKeySource::new();

    let secret_key = b"SUPER-SECRET-PRIVATE-KEY-MATERIAL-DO-NOT-LEAK";
    let meta = certs
        .store_wildcard_certificate(
            PLATFORM_WILDCARD_CERT_ID,
            "apps.rvisor.local",
            "-----BEGIN CERTIFICATE-----\nMOCK\n-----END CERTIFICATE-----".into(),
            PrivateKeyBytes::new(secret_key),
            Some(2_000_000_000_000),
        )
        .unwrap();
    assert!(meta.is_wildcard);

    // Unauthorized caller rejected.
    assert_eq!(
        certs.fetch_for_signer(
            false,
            PLATFORM_WILDCARD_TENANT_ID,
            PLATFORM_WILDCARD_CERT_ID
        ),
        Err(DirectoryError::UnauthorizedSigner)
    );

    // Authorized signer receives material, while Debug/Display strictly redact private key bytes!
    let mat = certs
        .fetch_for_signer(true, PLATFORM_WILDCARD_TENANT_ID, PLATFORM_WILDCARD_CERT_ID)
        .unwrap();
    assert_eq!(mat.private_key.as_bytes(), secret_key);

    let dbg_str = format!("{mat:?}");
    assert!(dbg_str.contains("<redacted-private-key>"));
    assert!(!dbg_str.contains("SUPER-SECRET"));
    assert_eq!(format!("{}", mat.private_key), "<redacted-private-key>");

    // Custom domain cert cannot be stored before Verified.
    let pending = dir.register_custom_domain(5, "custom.test.org").unwrap();
    let txt = match pending.ownership {
        DomainOwnership::PendingOwnership { txt_token } => txt_token,
        _ => unreachable!(),
    };
    assert!(matches!(
        certs.store_verified_custom_cert(
            &dir,
            5,
            42,
            "custom.test.org",
            "CERT".into(),
            PrivateKeyBytes::new(b"priv"),
            None,
        ),
        Err(DirectoryError::DomainNotVerified(_))
    ));

    dir.verify_custom_domain(5, true, "custom.test.org", &txt)
        .unwrap();
    certs
        .store_verified_custom_cert(
            &dir,
            5,
            42,
            "custom.test.org",
            "CERT".into(),
            PrivateKeyBytes::new(b"priv-42"),
            None,
        )
        .unwrap();
    dir.upsert_route(
        5,
        false,
        "custom.test.org",
        ExposureMode::DedicatedUrl,
        IngressTarget::SingleJob {
            job_id: JobId::new(0, 1),
            network_id: 5,
            port: 443,
            tls_mode: IngressTlsMode::Terminate,
            auth_mode: Default::default(),
        },
        Some(42),
    )
    .unwrap();

    let fetched = certs
        .fetch_for_sni_signer(true, &dir, "CUSTOM.TEST.ORG")
        .unwrap();
    assert_eq!(fetched.private_key.as_bytes(), b"priv-42");

    // After revocation, SNI signer fetch also fails closed!
    dir.revoke_custom_domain(5, false, "custom.test.org")
        .unwrap();
    assert!(matches!(
        certs.fetch_for_sni_signer(true, &dir, "custom.test.org"),
        Err(DirectoryError::DomainRevoked(_))
    ));

    // B6 regression: Tenant 6 claims & verifies the revoked domain without uploading a cert;
    // SNI signer lookup MUST NOT return Tenant 5's private key!
    let pending_b = dir.register_custom_domain(6, "custom.test.org").unwrap();
    let txt_b = match pending_b.ownership {
        DomainOwnership::PendingOwnership { txt_token } => txt_token,
        _ => unreachable!(),
    };
    dir.verify_custom_domain(6, true, "custom.test.org", &txt_b)
        .unwrap();
    dir.upsert_route(
        6,
        false,
        "custom.test.org",
        ExposureMode::DedicatedUrl,
        IngressTarget::SingleJob {
            job_id: JobId::new(0, 2),
            network_id: 6,
            port: 443,
            tls_mode: IngressTlsMode::Terminate,
            auth_mode: Default::default(),
        },
        None,
    )
    .unwrap();
    assert_eq!(
        certs.fetch_for_sni_signer(true, &dir, "custom.test.org"),
        Err(DirectoryError::CertificateNotFound {
            tenant_id: 6,
            cert_id: 0,
        })
    );

    // Tenant 6 cannot store a wildcard certificate under a non-platform tenant_id (B6).
    assert!(matches!(
        certs.store_certificate(
            6,
            1,
            Some("*.apps.rvisor.local"),
            false,
            "CERT".into(),
            PrivateKeyBytes::new(b"evil-wild"),
            None,
        ),
        Err(DirectoryError::Forbidden(_))
    ));
    assert!(matches!(
        certs.store_certificate(
            6,
            1,
            Some("custom.test.org"),
            true,
            "CERT".into(),
            PrivateKeyBytes::new(b"evil-wild-flag"),
            None,
        ),
        Err(DirectoryError::Forbidden(_))
    ));
}

#[test]
fn service_id_ownership_and_wildcard_cert_rotation() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let certs = CertificateKeySource::new();

    // 1. Service ID ownership: trim whitespace, allow same-tenant multi-host sharing,
    //    and strictly forbid cross-tenant collision.
    let rec_a1 = dir
        .upsert_route(
            10,
            false,
            "shop.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: "  web  ".to_owned(),
                tenant_id: 10,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: true,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![ReplicaEndpoint {
                    job_id: JobId::new(0, 1),
                    address: ReplicaAddress::Endpoint("not-a-valid-sockaddr".to_owned()),
                    state: ReplicaState::Ready,
                    reported_load_score: 0,
                }],
            },
            None,
        )
        .unwrap();
    assert!(matches!(
        rec_a1.target,
        IngressTarget::ReplicaPool { ref service_id, .. } if service_id == "web"
    ));

    // Another tenant cannot claim the same service_id (even with whitespace padding).
    assert!(matches!(
        dir.upsert_route(
            20,
            false,
            "evil.apps.rvisor.local",
            ExposureMode::SharedProxy,
            IngressTarget::ReplicaPool {
                service_id: " web ".to_owned(),
                tenant_id: 20,
                balancing_policy: BalancingPolicy::RoundRobin,
                scale_from_zero: true,
                drain_timeout_ms: 5_000,
                hold_timeout_ms: None,
                max_held: None,
                auth_mode: Default::default(),
                replicas: vec![ReplicaEndpoint {
                    job_id: JobId::new(0, 99),
                    address: ReplicaAddress::Endpoint("127.0.0.1:9999".to_owned()),
                    state: ReplicaState::Ready,
                    reported_load_score: 0,
                }],
            },
            None,
        ),
        Err(DirectoryError::Forbidden(_))
    ));

    // Same tenant can bind a second hostname to the same service_id, and lookup_service
    // skips an unparseable sibling endpoint in favor of the healthy SocketAddr route.
    dir.upsert_route(
        10,
        false,
        "shop-alt.apps.rvisor.local",
        ExposureMode::SharedProxy,
        IngressTarget::ReplicaPool {
            service_id: "web".to_owned(),
            tenant_id: 10,
            balancing_policy: BalancingPolicy::RoundRobin,
            scale_from_zero: true,
            drain_timeout_ms: 5_000,
            hold_timeout_ms: None,
            max_held: None,
            auth_mode: Default::default(),
            replicas: vec![ReplicaEndpoint {
                job_id: JobId::new(0, 2),
                address: ReplicaAddress::Endpoint("127.0.0.1:8082".to_owned()),
                state: ReplicaState::Ready,
                reported_load_score: 0,
            }],
        },
        None,
    )
    .unwrap();
    match dir.lookup_service("web", None) {
        IngressServiceLookup::Found { route, .. } => {
            assert_eq!(route.hostname, "shop-alt.apps.rvisor.local");
        }
        other => panic!("expected Found healthy sibling route, got {other:?}"),
    }

    // 2. Wildcard cert rotation to cert_id != 1 (plus explicit rollback).
    certs
        .store_wildcard_certificate(
            1,
            "apps.rvisor.local",
            "CERT-V1".to_owned(),
            PrivateKeyBytes::new(b"KEY-V1"),
            None,
        )
        .unwrap();
    let mat1 = certs
        .fetch_for_sni_signer(true, &dir, "shop.apps.rvisor.local")
        .unwrap();
    assert_eq!(mat1.cert_id, 1);
    assert_eq!(mat1.private_key.as_bytes(), b"KEY-V1");

    // Rotate to cert_id = 2 without even touching IngressDirectory -> resolves cert_id = 2.
    certs
        .store_wildcard_certificate(
            2,
            "apps.rvisor.local",
            "CERT-V2".to_owned(),
            PrivateKeyBytes::new(b"KEY-V2"),
            None,
        )
        .unwrap();
    assert_eq!(certs.active_wildcard_cert_id("apps.rvisor.local"), Some(2));
    let mat2 = certs
        .fetch_for_sni_signer(true, &dir, "shop.apps.rvisor.local")
        .unwrap();
    assert_eq!(mat2.cert_id, 2);
    assert_eq!(mat2.private_key.as_bytes(), b"KEY-V2");

    // Explicit pin/rotation on IngressDirectory bumps directory_version and updates lookup.
    let v_before = dir.directory_version();
    let v_after = dir.set_active_wildcard_cert_id(2).unwrap();
    assert!(v_after > v_before);
    match dir.lookup("shop.apps.rvisor.local") {
        IngressLookupOutcome::Resolved(rec) => assert_eq!(rec.cert_id, 2),
        other => panic!("expected Resolved, got {other:?}"),
    }

    // Explicit rollback to cert_id = 1 resolves KEY-V1 again.
    dir.set_active_wildcard_cert_id(1).unwrap();
    let mat_rb = certs
        .fetch_for_sni_signer(true, &dir, "shop.apps.rvisor.local")
        .unwrap();
    assert_eq!(mat_rb.cert_id, 1);
    assert_eq!(mat_rb.private_key.as_bytes(), b"KEY-V1");
}

#[test]
fn released_label_hold_expires() {
    let mut held = ReleasedLabels::default();
    let t0 = Instant::now();
    held.release("a.apps.rvisor.local".into(), 1, t0);
    let at = |d: Duration| held.holder("a.apps.rvisor.local", t0 + d);
    assert_eq!(at(Duration::ZERO), Some(1));
    assert_eq!(at(RELEASED_LABEL_HOLD - Duration::from_secs(1)), Some(1));
    assert_eq!(at(RELEASED_LABEL_HOLD), None);
}

#[test]
fn released_label_holds_are_bounded_per_tenant() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let target = |n: u64| IngressTarget::SingleJob {
        job_id: JobId::new(0, n),
        network_id: 1,
        port: 80,
        tls_mode: IngressTlsMode::Terminate,
        auth_mode: Default::default(),
    };
    let host = |i: usize| format!("l{i}.apps.rvisor.local");
    for i in 0..=MAX_RELEASED_LABELS_PER_TENANT {
        dir.upsert_route(
            1,
            false,
            &host(i),
            ExposureMode::SharedProxy,
            target(1),
            None,
        )
        .unwrap();
        dir.delete_route(1, false, &host(i)).unwrap();
    }
    // The oldest hold was dropped to stay within the cap; the newest is still held.
    dir.upsert_route(
        2,
        false,
        &host(0),
        ExposureMode::SharedProxy,
        target(2),
        None,
    )
    .unwrap();
    let last = host(MAX_RELEASED_LABELS_PER_TENANT);
    assert!(matches!(
        dir.upsert_route(2, false, &last, ExposureMode::SharedProxy, target(2), None),
        Err(DirectoryError::DomainAlreadyClaimed(_))
    ));
    dir.upsert_route(1, false, &last, ExposureMode::SharedProxy, target(1), None)
        .unwrap();
    let guard = dir.inner.read().unwrap();
    assert!(guard.released.by_host.len() <= MAX_RELEASED_LABELS_PER_TENANT);
    assert_eq!(
        guard.released.by_host.len(),
        guard
            .released
            .by_tenant
            .values()
            .map(VecDeque::len)
            .sum::<usize>()
    );
}

#[allow(clippy::too_many_arguments)]
fn replica_pool(
    service_id: &str,
    tenant_id: ProjectId,
    balancing_policy: BalancingPolicy,
    scale_from_zero: bool,
    drain_timeout_ms: u32,
    hold_timeout_ms: Option<u64>,
    max_held: Option<u32>,
    replicas: Vec<ReplicaEndpoint>,
    auth_mode: ServiceAuthMode,
) -> IngressTarget {
    IngressTarget::ReplicaPool {
        service_id: service_id.to_owned(),
        tenant_id,
        balancing_policy,
        scale_from_zero,
        drain_timeout_ms,
        hold_timeout_ms,
        max_held,
        replicas,
        auth_mode,
    }
}

fn ready_replica(seq: u64, port: u16) -> ReplicaEndpoint {
    ReplicaEndpoint {
        job_id: JobId::new(0, seq),
        address: ReplicaAddress::Endpoint(format!("127.0.0.1:{port}")),
        state: ReplicaState::Ready,
        reported_load_score: seq as u32,
    }
}

#[test]
fn replica_pool_upsert_syncs_sibling_hostnames_in_one_version() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let r1 = ready_replica(1, 18081);
    let r2 = ready_replica(2, 18082);

    let a_init = replica_pool(
        "svc-sync",
        10,
        BalancingPolicy::RoundRobin,
        false,
        5_000,
        None,
        None,
        vec![r1.clone()],
        ServiceAuthMode::BearerToken,
    );
    let rec_a = dir
        .upsert_route(
            10,
            false,
            "a.apps.rvisor.local",
            ExposureMode::SharedProxy,
            a_init,
            None,
        )
        .unwrap();
    let v_before = rec_a.version;

    let b_updated = replica_pool(
        "svc-sync",
        10,
        BalancingPolicy::LeastInFlight,
        true,
        12_000,
        Some(9_000),
        Some(32),
        vec![r1, r2],
        ServiceAuthMode::Public,
    );
    let rec_b = dir
        .upsert_route(
            10,
            false,
            "b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            b_updated.clone(),
            None,
        )
        .unwrap();
    assert_eq!(
        rec_b.version,
        v_before + 1,
        "syncing sibling hostnames must consume exactly one version bump"
    );

    let (IngressLookupOutcome::Resolved(la), IngressLookupOutcome::Resolved(lb)) = (
        dir.lookup("a.apps.rvisor.local"),
        dir.lookup("b.apps.rvisor.local"),
    ) else {
        panic!("expected both hostnames to resolve");
    };
    assert_eq!(la.directory_version, rec_b.version);
    assert_eq!(lb.directory_version, rec_b.version);
    assert_eq!(la.target, b_updated);
    assert_eq!(lb.target, b_updated);

    let (
        IngressServiceLookup::Found {
            route: sa,
            directory_version: va,
        },
        IngressServiceLookup::Found {
            route: sb,
            directory_version: vb,
        },
    ) = (
        dir.lookup_service("svc-sync", Some("a.apps.rvisor.local")),
        dir.lookup_service("svc-sync", Some("b.apps.rvisor.local")),
    )
    else {
        panic!("expected lookup_service to find both hostnames");
    };
    assert_eq!(va, rec_b.version);
    assert_eq!(vb, rec_b.version);
    assert_eq!(sa.version, rec_b.version);
    assert_eq!(sb.version, rec_b.version);
    assert_eq!(sa.target, b_updated);
    assert_eq!(sb.target, b_updated);
    assert_eq!(
        dir.service_auth("svc-sync"),
        Some((10, ServiceAuthMode::Public, rec_b.version))
    );
}

#[test]
fn replica_pool_each_field_change_propagates_to_sibling_hostname() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let r1 = ready_replica(1, 18101);
    let r2 = ready_replica(2, 18102);

    let mut current = replica_pool(
        "svc-fields",
        10,
        BalancingPolicy::RoundRobin,
        false,
        5_000,
        None,
        None,
        vec![r1.clone()],
        ServiceAuthMode::BearerToken,
    );
    dir.upsert_route(
        10,
        false,
        "a.apps.rvisor.local",
        ExposureMode::SharedProxy,
        current.clone(),
        None,
    )
    .unwrap();
    dir.upsert_route(
        10,
        false,
        "b.apps.rvisor.local",
        ExposureMode::SharedProxy,
        current.clone(),
        None,
    )
    .unwrap();

    let assert_both = |expected: &IngressTarget| {
        let IngressLookupOutcome::Resolved(la) = dir.lookup("a.apps.rvisor.local") else {
            panic!("expected a to resolve");
        };
        let IngressLookupOutcome::Resolved(lb) = dir.lookup("b.apps.rvisor.local") else {
            panic!("expected b to resolve");
        };
        assert_eq!(&la.target, expected);
        assert_eq!(&lb.target, expected);
        assert_eq!(la.directory_version, lb.directory_version);
    };

    let mut step = |host: &str, mutate: &dyn Fn(&mut IngressTarget)| {
        mutate(&mut current);
        dir.upsert_route(
            10,
            false,
            host,
            ExposureMode::SharedProxy,
            current.clone(),
            None,
        )
        .unwrap();
        assert_both(&current);
    };

    step("a.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool {
            balancing_policy, ..
        } = t
        {
            *balancing_policy = BalancingPolicy::BoundedConsistentHash {
                key: "x-key".to_owned(),
                load_bound: 150,
            };
        }
    });
    step("b.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool {
            scale_from_zero, ..
        } = t
        {
            *scale_from_zero = true;
        }
    });
    step("a.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool {
            drain_timeout_ms, ..
        } = t
        {
            *drain_timeout_ms = 22_000;
        }
    });
    step("b.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool {
            hold_timeout_ms, ..
        } = t
        {
            *hold_timeout_ms = Some(7_500);
        }
    });
    step("a.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool { max_held, .. } = t {
            *max_held = Some(48);
        }
    });
    step("b.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool { replicas, .. } = t {
            *replicas = vec![r1.clone(), r2.clone()];
        }
    });
    step("a.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool { auth_mode, .. } = t {
            *auth_mode = ServiceAuthMode::Public;
        }
    });
    step("b.apps.rvisor.local", &|t| {
        if let IngressTarget::ReplicaPool { replicas, .. } = t {
            replicas.clear();
        }
    });
}

#[test]
fn replica_pool_delete_one_keeps_sibling_and_delete_last_clears_service() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let target = replica_pool(
        "svc-del",
        10,
        BalancingPolicy::LeastLoadedReported,
        true,
        9_000,
        Some(4_000),
        Some(16),
        vec![ready_replica(1, 18201)],
        ServiceAuthMode::Public,
    );
    dir.upsert_route(
        10,
        false,
        "a.apps.rvisor.local",
        ExposureMode::SharedProxy,
        target.clone(),
        None,
    )
    .unwrap();
    dir.upsert_route(
        10,
        false,
        "b.apps.rvisor.local",
        ExposureMode::SharedProxy,
        target.clone(),
        None,
    )
    .unwrap();

    // Deleting one hostname leaves the other routable with the same pool state.
    assert!(
        dir.delete_route(10, false, "a.apps.rvisor.local")
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        dir.lookup("a.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));
    match dir.lookup("b.apps.rvisor.local") {
        IngressLookupOutcome::Resolved(rec) => assert_eq!(rec.target, target),
        other => panic!("expected b to stay resolved, got {other:?}"),
    }
    assert!(matches!(
        dir.service_auth("svc-del"),
        Some((10, ServiceAuthMode::Public, _))
    ));

    // Another tenant still cannot use `svc-del` while B exists.
    assert!(matches!(
        dir.upsert_route(
            20,
            false,
            "evil.apps.rvisor.local",
            ExposureMode::SharedProxy,
            replica_pool(
                "svc-del",
                20,
                BalancingPolicy::RoundRobin,
                false,
                10_000,
                None,
                None,
                vec![],
                ServiceAuthMode::BearerToken,
            ),
            None,
        ),
        Err(DirectoryError::Forbidden(_))
    ));

    // Deleting the last hostname removes the service's state completely.
    assert!(
        dir.delete_route(10, false, "b.apps.rvisor.local")
            .unwrap()
            .is_some()
    );
    assert_eq!(dir.service_auth("svc-del"), None);
    assert!(matches!(
        dir.lookup_service("svc-del", None),
        IngressServiceLookup::NotFound { .. }
    ));
}

#[test]
fn replica_pool_concurrent_upserts_never_mix_fields_and_converge() {
    use std::sync::atomic::Ordering;
    use std::thread;

    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let hosts = [
        "c0.apps.rvisor.local",
        "c1.apps.rvisor.local",
        "c2.apps.rvisor.local",
        "c3.apps.rvisor.local",
    ];
    let profiles: Vec<IngressTarget> = (0u64..4)
        .map(|i| {
            let policy = match i {
                0 => BalancingPolicy::RoundRobin,
                1 => BalancingPolicy::LeastInFlight,
                2 => BalancingPolicy::LeastLoadedReported,
                _ => BalancingPolicy::BoundedConsistentHash {
                    key: format!("k{i}"),
                    load_bound: 110 + i as u32,
                },
            };
            let auth = if i % 2 == 0 {
                ServiceAuthMode::Public
            } else {
                ServiceAuthMode::BearerToken
            };
            replica_pool(
                "svc-conc",
                10,
                policy,
                i % 2 == 0,
                1_000 + i as u32,
                Some(2_000 + i),
                Some(10 + i as u32),
                vec![ready_replica(i + 1, 19000 + i as u16)],
                auth,
            )
        })
        .collect();

    for host in hosts {
        dir.upsert_route(
            10,
            false,
            host,
            ExposureMode::SharedProxy,
            profiles[0].clone(),
            None,
        )
        .unwrap();
    }

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let dir_r = dir.clone();
        let done_r = Arc::clone(&done);
        let profiles_r = profiles.clone();
        readers.push(thread::spawn(move || {
            while !done_r.load(Ordering::Acquire) {
                for host in hosts {
                    match dir_r.lookup(host) {
                        IngressLookupOutcome::Resolved(rec) => {
                            assert!(
                                profiles_r.contains(&rec.target),
                                "observed mixed/torn replica pool state on {host}: {:?}",
                                rec.target
                            );
                        }
                        other => panic!("expected Resolved for {host}, got {other:?}"),
                    }
                }
            }
        }));
    }

    let mut writers = Vec::new();
    for (idx, host) in hosts.into_iter().enumerate() {
        let dir_w = dir.clone();
        let profile = profiles[idx].clone();
        writers.push(thread::spawn(move || {
            for _ in 0..200 {
                dir_w
                    .upsert_route(
                        10,
                        false,
                        host,
                        ExposureMode::SharedProxy,
                        profile.clone(),
                        None,
                    )
                    .unwrap();
            }
        }));
    }

    for w in writers {
        w.join().unwrap();
    }
    done.store(true, Ordering::Release);
    for r in readers {
        r.join().unwrap();
    }

    let final_records: Vec<IngressLookupRecord> = hosts
        .into_iter()
        .map(|h| match dir.lookup(h) {
            IngressLookupOutcome::Resolved(rec) => rec,
            other => panic!("expected Resolved for {h}, got {other:?}"),
        })
        .collect();
    for rec in &final_records[1..] {
        assert_eq!(rec.target, final_records[0].target);
        assert_eq!(rec.directory_version, final_records[0].directory_version);
    }
    assert!(profiles.contains(&final_records[0].target));
}

#[test]
fn replica_pool_patch_rejects_stale_pool_version_including_first_write() {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    let make_patch = |drain: Option<u32>| ReplicaPoolPatch {
        service_id: "svc-cas".to_owned(),
        tenant_id: 10,
        balancing_policy: None,
        scale_from_zero: None,
        drain_timeout_ms: drain,
        hold_timeout_ms: None,
        max_held: None,
        replicas: None,
        auth_mode: None,
    };

    // 1. First-write race: read absent token, another writer creates the service first.
    let (existing0, v_absent) = dir.service_pool(10, "svc-cas");
    assert!(existing0.is_none());
    dir.upsert_route(
        10,
        true,
        "a.apps.rvisor.local",
        ExposureMode::SharedProxy,
        replica_pool(
            "svc-cas",
            10,
            BalancingPolicy::RoundRobin,
            false,
            5000,
            None,
            None,
            vec![],
            ServiceAuthMode::BearerToken,
        ),
        None,
    )
    .unwrap();
    let ver_after_a = dir.directory_version();
    let stale_first = dir
        .upsert_route_patch_replacing(
            10,
            false,
            "b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            make_patch(None),
            None,
            Some(v_absent),
        )
        .unwrap();
    assert!(matches!(stale_first, PatchUpsertOutcome::StalePoolVersion));
    assert!(matches!(
        dir.lookup("b.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));
    assert_eq!(dir.directory_version(), ver_after_a);

    // 2. Concurrent modification race: read v1, another writer updates to v2.
    let (existing1, v1) = dir.service_pool(10, "svc-cas");
    assert!(existing1.is_some());
    dir.upsert_route(
        10,
        true,
        "a.apps.rvisor.local",
        ExposureMode::SharedProxy,
        replica_pool(
            "svc-cas",
            10,
            BalancingPolicy::LeastInFlight,
            true,
            8000,
            None,
            None,
            vec![],
            ServiceAuthMode::Public,
        ),
        None,
    )
    .unwrap();
    let ver_after_v2 = dir.directory_version();
    let stale_mid = dir
        .upsert_route_patch_replacing(
            10,
            false,
            "b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            make_patch(Some(9000)),
            None,
            Some(v1),
        )
        .unwrap();
    assert!(matches!(stale_mid, PatchUpsertOutcome::StalePoolVersion));
    assert!(matches!(
        dir.lookup("b.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));
    assert_eq!(dir.directory_version(), ver_after_v2);

    // 3. Re-read current token v2 -> write succeeds and inherits v2's pool.
    let (_, v2) = dir.service_pool(10, "svc-cas");
    let committed = dir
        .upsert_route_patch_replacing(
            10,
            false,
            "b.apps.rvisor.local",
            ExposureMode::SharedProxy,
            make_patch(Some(9000)),
            None,
            Some(v2),
        )
        .unwrap();
    let PatchUpsertOutcome::Committed(rec_b, None) = committed else {
        panic!("expected Committed for current version token");
    };
    assert_eq!(rec_b.hostname, "b.apps.rvisor.local");
    if let IngressTarget::ReplicaPool {
        drain_timeout_ms,
        auth_mode,
        ..
    } = &rec_b.target
    {
        assert_eq!(*drain_timeout_ms, 9000);
        assert_eq!(*auth_mode, ServiceAuthMode::Public);
    } else {
        panic!("expected ReplicaPool");
    }

    // 4. Delete-all race: read v3, all hosts deleted, stale v3 is refused.
    let (_, v3) = dir.service_pool(10, "svc-cas");
    dir.delete_route(10, false, "a.apps.rvisor.local").unwrap();
    dir.delete_route(10, false, "b.apps.rvisor.local").unwrap();
    let stale_deleted = dir
        .upsert_route_patch_replacing(
            10,
            false,
            "c.apps.rvisor.local",
            ExposureMode::SharedProxy,
            make_patch(None),
            None,
            Some(v3),
        )
        .unwrap();
    assert!(matches!(
        stale_deleted,
        PatchUpsertOutcome::StalePoolVersion
    ));
    assert!(matches!(
        dir.lookup("c.apps.rvisor.local"),
        IngressLookupOutcome::NotFound { .. }
    ));
}
