use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::service_domains::{ServiceUrlSpec, format_service_label};

mod scale_from_zero_edge_cases;

use super::*;

#[test]
fn label_derivation_and_wildcard_domain_isolation() {
    let cfg = DomainConfig::new("rvisorapps.dev", "api.rvisor.dev", "console.rvisor.dev")
        .expect("valid separate domains");

    // Reject overlapping domains.
    assert!(DomainConfig::new("apps.api.rvisor.dev", "api.rvisor.dev", "c.rvisor.dev").is_err());
    assert!(DomainConfig::new("rvisor.dev", "api.rvisor.dev", "console.rvisor.dev").is_err());

    // Short canonical label (`tenant--app--member`, unified with `service_domains`).
    let short = cfg
        .wildcard_hostname_for(Some("infer"), "chat", "acme")
        .unwrap();
    assert_eq!(short, "acme--chat--infer.rvisorapps.dev");
    assert_eq!(
        derive_service_label(Some("infer"), "chat", "acme").unwrap(),
        format_service_label(&ServiceUrlSpec::new("acme", None, "chat", "infer")).unwrap(),
    );
    let short_no_member = cfg.wildcard_hostname_for(None, "chat", "acme").unwrap();
    assert_eq!(short_no_member, "acme--chat.rvisorapps.dev");

    // > 63 byte label deterministically truncated + hashed, matching `service_domains`.
    let long_a = derive_service_label(
        Some("very-long-inference-middleware-member-name"),
        "production-chat-application",
        "enterprise-tenant-organization-alpha",
    )
    .unwrap();
    let long_b = derive_service_label(
        Some("very-long-inference-middleware-member-name"),
        "production-chat-application",
        "enterprise-tenant-organization-beta",
    )
    .unwrap();
    assert!(long_a.len() <= 63 && is_valid_dns_label(&long_a));
    assert!(long_b.len() <= 63 && is_valid_dns_label(&long_b));
    assert_ne!(long_a, long_b);
    assert_eq!(
        long_a,
        format_service_label(&ServiceUrlSpec::new(
            "enterprise-tenant-organization-alpha",
            None,
            "production-chat-application",
            "very-long-inference-middleware-member-name",
        ))
        .unwrap(),
    );
    assert_eq!(
        long_b,
        format_service_label(&ServiceUrlSpec::new(
            "enterprise-tenant-organization-beta",
            None,
            "production-chat-application",
            "very-long-inference-middleware-member-name",
        ))
        .unwrap(),
    );
    assert_eq!(
        long_a,
        derive_service_label(
            Some("very-long-inference-middleware-member-name"),
            "production-chat-application",
            "enterprise-tenant-organization-alpha",
        )
        .unwrap()
    );

    // `member: None` > 63 bytes uses the same truncation/hash rules cleanly.
    let long_no_member_a = derive_service_label(
        None,
        "production-chat-application-service-alpha",
        "enterprise-tenant-organization-alpha",
    )
    .unwrap();
    let long_no_member_b = derive_service_label(
        None,
        "production-chat-application-service-beta",
        "enterprise-tenant-organization-alpha",
    )
    .unwrap();
    assert!(long_no_member_a.len() <= 63 && is_valid_dns_label(&long_no_member_a));
    assert!(long_no_member_b.len() <= 63 && is_valid_dns_label(&long_no_member_b));
    assert_ne!(long_no_member_a, long_no_member_b);

    // Multi-label under wildcard rejected.
    assert!(matches!(
        cfg.validate_wildcard_hostname("a.b.rvisorapps.dev"),
        Err(DomainError::MultiLabelNotCoveredByWildcard(_))
    ));
    // Platform API / console rejected.
    assert!(matches!(
        cfg.validate_wildcard_hostname("api.rvisor.dev"),
        Err(DomainError::ReservedPlatformDomain(_))
    ));
    assert!(matches!(
        cfg.validate_wildcard_hostname("sub.console.rvisor.dev"),
        Err(DomainError::ReservedPlatformDomain(_))
    ));
}

#[test]
fn rfc7239_and_anti_spoofing_headers() {
    let incoming = vec![
        ("Host".into(), "app.example.com".into()),
        ("X-Forwarded-For".into(), "1.2.3.4".into()),
        ("Forwarded".into(), "for=1.2.3.4".into()),
    ];

    // Edge anti-spoofing mode strips untrusted headers.
    let stripped = inject_client_ip_headers(
        &incoming,
        "2001:db8::42".parse().unwrap(),
        "https",
        Some("app.example.com"),
        &ClientIpForwardingConfig::default(),
    );
    assert!(
        stripped
            .iter()
            .any(|(k, v)| k == "X-Forwarded-For" && v == "2001:db8::42")
    );
    assert!(stripped.iter().any(|(k, v)| {
        k == "Forwarded" && v == "for=\"[2001:db8::42]\";proto=https;host=app.example.com"
    }));

    // Trusted chain appends.
    let chained = inject_client_ip_headers(
        &incoming,
        "198.51.100.9".parse().unwrap(),
        "https",
        None,
        &ClientIpForwardingConfig {
            trust_existing_xff: true,
            emit_forwarded: true,
            emit_proxy_v2: false,
        },
    );
    assert!(
        chained
            .iter()
            .any(|(k, v)| k == "X-Forwarded-For" && v == "1.2.3.4, 198.51.100.9")
    );
    assert!(
        chained
            .iter()
            .any(|(k, v)| k == "Forwarded" && v == "for=1.2.3.4, for=198.51.100.9;proto=https")
    );
}

pub(super) struct RecordingWakeup {
    demands: Mutex<Vec<WakeDemand>>,
    fail_after_first: bool,
}

impl RecordingWakeup {
    pub(super) fn new(fail_after_first: bool) -> Self {
        Self {
            demands: Mutex::new(Vec::new()),
            fail_after_first,
        }
    }

    pub(super) fn recorded_queued(&self) -> Vec<usize> {
        self.demands
            .lock()
            .unwrap()
            .iter()
            .map(|d| d.queued)
            .collect()
    }
}

impl ReplicaWakeup for RecordingWakeup {
    fn ensure_replica(&self, _service_id: &str, demand: WakeDemand) -> Result<(), WakeupError> {
        self.demands.lock().unwrap().push(demand);
        if self.fail_after_first && demand.queued > 1 {
            return Err(WakeupError("demand update failed".into()));
        }
        Ok(())
    }
}

pub(super) fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn scale_from_zero_wakes_again_after_a_satisfied_wake_leaves_holds() {
    let pool = Arc::new(ServicePool::new(
        "svc-rewake".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let wakeup = Arc::new(RecordingWakeup::new(false));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout: Duration::from_secs(10),
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
    ));
    let hold = |n: usize, expected_calls: usize| {
        let pool_bg = Arc::clone(&pool);
        let coord_bg = Arc::clone(&coord);
        let h = thread::spawn(move || {
            let ctx = RequestContext::from_client_addr("127.0.0.1:40010".parse().unwrap());
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx)
        });
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == n
                && wakeup.recorded_queued().len() == expected_calls
        });
        h
    };

    let mut handles = vec![hold(1, 1), hold(2, 2)];
    assert_eq!(wakeup.recorded_queued(), vec![1, 2]);

    // The wake is reported satisfied, yet no replica can take the holds.
    coord.notify_replica_ready("svc-rewake");
    handles.push(hold(3, 3));
    assert_eq!(wakeup.recorded_queued(), vec![1, 2, 3]);

    pool.add_replica(JobId::new(1, 1), "127.0.0.1:41010".parse().unwrap());
    coord.notify_replica_ready("svc-rewake");
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    assert_eq!(coord.hold_stats(), HoldStats::default());
}

#[test]
fn scale_from_zero_doubling_rule_sync() {
    let cold_start_timeout = Duration::from_secs(10);
    let pool = Arc::new(ServicePool::new(
        "svc-sync-doubling".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let wakeup = Arc::new(RecordingWakeup::new(false));
    let coord = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout,
            max_held_connections_per_service: 32,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
    ));

    let mut handles = Vec::new();
    let mut expected_calls = 0usize;
    for expected_held in 1usize..=8 {
        if expected_held.is_power_of_two() {
            expected_calls += 1;
        }
        let pool_bg = Arc::clone(&pool);
        let coord_bg = Arc::clone(&coord);
        handles.push(thread::spawn(move || {
            let ctx = RequestContext::from_client_addr("127.0.0.1:40000".parse().unwrap());
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx)
        }));
        wait_until(Duration::from_secs(10), || {
            coord.hold_stats().global_held_conns == expected_held
                && wakeup.recorded_queued().len() == expected_calls
        });
    }

    {
        let recorded = wakeup.demands.lock().unwrap();
        let depths: Vec<usize> = recorded.iter().map(|d| d.queued).collect();
        assert_eq!(depths, vec![1, 2, 4, 8]);
        assert!(recorded.iter().all(|d| d.wait == cold_start_timeout));
    }

    let rep = JobId::new(1, 1);
    let addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
    pool.add_replica(rep, addr);
    coord.notify_replica_ready("svc-sync-doubling");
    for h in handles {
        assert!(h.join().unwrap().is_ok());
    }
    assert_eq!(coord.hold_stats(), HoldStats::default());

    // Second episode after draining to zero starts fresh at queued == 1.
    pool.remove_replica(rep);
    let pool2 = Arc::clone(&pool);
    let coord2 = Arc::clone(&coord);
    let h = thread::spawn(move || {
        let ctx = RequestContext::from_client_addr("127.0.0.1:40001".parse().unwrap());
        coord2.acquire_or_hold(&pool2, 64, &ctx)
    });
    wait_until(Duration::from_secs(10), || {
        coord.hold_stats().global_held_conns == 1 && wakeup.recorded_queued().len() == 5
    });
    assert_eq!(wakeup.recorded_queued(), vec![1, 2, 4, 8, 1]);
    pool.add_replica(rep, addr);
    coord.notify_replica_ready("svc-sync-doubling");
    assert!(h.join().unwrap().is_ok());
    assert_eq!(coord.hold_stats(), HoldStats::default());

    // Demand-update failures on sync path must not fail held waiters.
    let pool_err = Arc::new(ServicePool::new(
        "svc-sync-err".into(),
        1,
        BalancingPolicy::LeastInFlight,
        true,
    ));
    let failing = Arc::new(RecordingWakeup::new(true));
    let coord_err = Arc::new(ScaleFromZeroCoordinator::new(
        ScaleFromZeroConfig {
            cold_start_timeout,
            ..ScaleFromZeroConfig::default()
        },
        Arc::clone(&failing) as Arc<dyn ReplicaWakeup>,
    ));
    let mut err_handles = Vec::new();
    let mut expected_err_calls = 0usize;
    for expected_held in 1usize..=4 {
        if expected_held.is_power_of_two() {
            expected_err_calls += 1;
        }
        let pool_bg = Arc::clone(&pool_err);
        let coord_bg = Arc::clone(&coord_err);
        err_handles.push(thread::spawn(move || {
            let ctx = RequestContext::from_client_addr("127.0.0.1:40002".parse().unwrap());
            coord_bg.acquire_or_hold(&pool_bg, 64, &ctx)
        }));
        wait_until(Duration::from_secs(10), || {
            coord_err.hold_stats().global_held_conns == expected_held
                && failing.recorded_queued().len() == expected_err_calls
        });
    }
    wait_until(Duration::from_secs(10), || {
        coord_err.demand_update_failures() == 2
    });
    assert_eq!(failing.recorded_queued(), vec![1, 2, 4]);
    assert_eq!(coord_err.demand_update_failures(), 2);
    assert_eq!(coord_err.hold_stats().global_held_conns, 4);
    pool_err.add_replica(rep, addr);
    coord_err.notify_replica_ready("svc-sync-err");
    for h in err_handles {
        assert!(h.join().unwrap().is_ok());
    }
}

#[test]
fn scale_from_zero_doubling_rule_async() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build test tokio runtime");

    rt.block_on(async {
        let cold_start_timeout = Duration::from_secs(10);
        let pool = Arc::new(ServicePool::new(
            "svc-async-doubling".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let wakeup = Arc::new(RecordingWakeup::new(false));
        let coord = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout,
                max_held_connections_per_service: 32,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&wakeup) as Arc<dyn ReplicaWakeup>,
        ));

        let mut tasks = Vec::new();
        for expected_held in 1..=16 {
            let pool_bg = Arc::clone(&pool);
            let coord_bg = Arc::clone(&coord);
            tasks.push(tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40010".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            }));
            let deadline = Instant::now() + Duration::from_secs(10);
            while coord.hold_stats().global_held_conns < expected_held {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for hold {expected_held}"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        while wakeup.demands.lock().unwrap().len() < 5 {
            assert!(Instant::now() < deadline, "timed out waiting for 5 wakeups");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        {
            let recorded = wakeup.demands.lock().unwrap();
            let mut depths: Vec<usize> = recorded.iter().map(|d| d.queued).collect();
            depths.sort_unstable();
            assert_eq!(depths, vec![1, 2, 4, 8, 16]);
            assert!(recorded.iter().all(|d| d.wait == cold_start_timeout));
        }

        let rep = JobId::new(1, 2);
        let addr: SocketAddr = "127.0.0.1:41002".parse().unwrap();
        pool.add_replica(rep, addr);
        coord.notify_replica_ready("svc-async-doubling");
        for t in tasks {
            assert!(t.await.unwrap().is_ok());
        }
        assert_eq!(coord.hold_stats(), HoldStats::default());

        // Fresh episode starts at queued == 1.
        pool.remove_replica(rep);
        let pool2 = Arc::clone(&pool);
        let coord2 = Arc::clone(&coord);
        let t = tokio::spawn(async move {
            let ctx = RequestContext::from_client_addr("127.0.0.1:40011".parse().unwrap());
            coord2
                .acquire_or_hold_async(&pool2, 64, &ctx, None, None)
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while wakeup.demands.lock().unwrap().len() < 6 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for episode 2 wake"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(wakeup.demands.lock().unwrap()[5].queued, 1);
        pool.add_replica(rep, addr);
        coord.notify_replica_ready("svc-async-doubling");
        assert!(t.await.unwrap().is_ok());

        // Demand-update failure on async path must not fail held waiters.
        let pool_err = Arc::new(ServicePool::new(
            "svc-async-err".into(),
            1,
            BalancingPolicy::LeastInFlight,
            true,
        ));
        let failing = Arc::new(RecordingWakeup::new(true));
        let coord_err = Arc::new(ScaleFromZeroCoordinator::new(
            ScaleFromZeroConfig {
                cold_start_timeout,
                ..ScaleFromZeroConfig::default()
            },
            Arc::clone(&failing) as Arc<dyn ReplicaWakeup>,
        ));
        let mut err_tasks = Vec::new();
        for expected_held in 1..=4 {
            let pool_bg = Arc::clone(&pool_err);
            let coord_bg = Arc::clone(&coord_err);
            err_tasks.push(tokio::spawn(async move {
                let ctx = RequestContext::from_client_addr("127.0.0.1:40012".parse().unwrap());
                coord_bg
                    .acquire_or_hold_async(&pool_bg, 64, &ctx, None, None)
                    .await
            }));
            let deadline = Instant::now() + Duration::from_secs(10);
            while coord_err.hold_stats().global_held_conns < expected_held {
                assert!(Instant::now() < deadline, "timed out waiting for err hold");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while coord_err.demand_update_failures() < 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for 2 demand update failures"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(coord_err.hold_stats().global_held_conns, 4);
        pool_err.add_replica(rep, addr);
        coord_err.notify_replica_ready("svc-async-err");
        for t in err_tasks {
            assert!(t.await.unwrap().is_ok());
        }
    });
}

#[test]
fn mark_replica_reset_preserves_eligibility_and_in_flight_while_bumping_generations() {
    let pool = ServicePool::new("svc-rollback".into(), 7, BalancingPolicy::RoundRobin, true);
    let r1 = JobId::new(1, 501);
    let missing = JobId::new(1, 999);
    let addr1: SocketAddr = "127.0.0.1:4501".parse().unwrap();

    pool.add_replica(r1, addr1);
    let topo_before = pool.topology_generation();
    let ctx = RequestContext::from_client_addr("127.0.0.1:50000".parse().unwrap());
    let lease_before = pool.acquire_replica(&ctx).expect("lease before rollback");
    assert_eq!(lease_before.reset_gen(), 0);
    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(pool.total_in_flight(), 1);

    // Unknown replica returns None without bumping topology generation.
    assert_eq!(pool.mark_replica_reset(missing), None);
    assert_eq!(pool.topology_generation(), topo_before);

    // Known replica bumps reset_gen and topology_gen while preserving eligibility and in_flight.
    assert_eq!(pool.mark_replica_reset(r1), Some(1));
    assert_eq!(pool.eligible_replica_count(), 1);
    assert_eq!(pool.total_in_flight(), 1);
    assert!(pool.topology_generation() > topo_before);
    assert_eq!(pool.replica_reset_generations(), vec![(r1, addr1, 1)]);

    let lease_after = pool.acquire_replica(&ctx).expect("lease after rollback");
    assert_eq!(lease_after.reset_gen(), 1);
    assert_eq!(pool.total_in_flight(), 2);

    drop(lease_before);
    drop(lease_after);
    assert_eq!(pool.total_in_flight(), 0);
    assert_eq!(pool.eligible_replica_count(), 1);
}
