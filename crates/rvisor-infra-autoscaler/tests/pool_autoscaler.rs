#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use rvisor_infra_autoscaler::{
    CapacityPool, ClassSignals, FleetSignals, MAX_POOL_WINDOW, PoolAutoscaler, PoolLoad,
    PoolReason, PoolScaler, PoolScalerConfig, PoolSignals, PoolSpec, ScaleAction, ScalePolicy,
    ShapeClassSpec, TargetBandScalePolicy,
};
use rvisor_protocol::{HostArch, ShapeClassId};

const SECOND: Duration = Duration::from_secs(1);

fn service(in_flight: u64, held: u64, rejected_auth: u64) -> PoolLoad {
    PoolLoad::Service {
        in_flight_requests: in_flight,
        held_requests: held,
        rejected_auth,
    }
}

fn function(queued: u64, in_flight: u64, age: Option<Duration>) -> PoolLoad {
    PoolLoad::Function {
        queued,
        in_flight,
        oldest_queued_age: age,
    }
}

fn sample(load: PoolLoad, ready: u32, at: Instant) -> PoolSignals {
    PoolSignals {
        load,
        ready_replicas: ready,
        starting_replicas: 0,
        draining_replicas: 0,
        sampled_at: at,
    }
}

fn scaler(config: PoolScalerConfig) -> PoolScaler {
    PoolScaler::new(config).unwrap()
}

fn class_spec(id: ShapeClassId) -> ShapeClassSpec {
    ShapeClassSpec {
        id,
        name: "x86-small".to_owned(),
        arch: HostArch::X86_64,
        requires_kvm: false,
        gpu: None,
        pool: CapacityPool::OnDemand,
        worker_cpu_millis: 4_000,
        worker_memory_mib: 8_192,
        default_notice_ms: 0,
        instance_type: "c7i.xlarge".to_owned(),
        min_workers: 0,
        max_workers: 8,
    }
}

fn fleet_with(id: ShapeClassId) -> FleetSignals {
    let mut fleet = FleetSignals::new(0);
    fleet.insert_class(class_spec(id), ClassSignals::empty(id));
    fleet
}

fn pool_spec(config: PoolScalerConfig, class: ShapeClassId) -> PoolSpec {
    PoolSpec {
        config,
        shape_class: class,
        replica_cpu_millis: 1_000,
        replica_memory_mib: 2_048,
    }
}

#[test]
fn auth_rejected_flood_keeps_pool_at_zero() {
    let class = 1;
    let config = PoolScalerConfig {
        buffer_replicas: 2,
        ..PoolScalerConfig::default()
    };
    let mut pools = PoolAutoscaler::new();
    pools.upsert_pool("svc", pool_spec(config, class)).unwrap();
    let policy = TargetBandScalePolicy::default();
    let t0 = Instant::now();

    for i in 0..=100u32 {
        let now = t0 + SECOND * i;
        let rejected = u64::from(i) * 10_000;
        let signals = BTreeMap::from([("svc".to_owned(), sample(service(0, 0, rejected), 0, now))]);
        let mut fleet = fleet_with(class);
        let decisions = pools.tick(now, &signals, &mut fleet);
        let d = decisions["svc"];
        assert_eq!(d.desired_replicas, 0, "tick {i}");
        assert_eq!(d.replicas_to_start(), 0);
        assert_eq!(fleet.classes[&class].queue_depth, 0);
        assert!(policy.scale(&fleet).actions.is_empty());
    }

    let mut one = scaler(PoolScalerConfig {
        buffer_replicas: 2,
        ..PoolScalerConfig::default()
    });
    let d = one.step(&sample(service(0, 0, 1_000_000), 0, t0), t0);
    assert_eq!(d.desired_replicas, 0);
    assert_eq!(d.reason, PoolReason::Steady);
}

#[test]
fn scale_from_zero_on_first_held_request() {
    let class = 2;
    let config = PoolScalerConfig {
        scaleup_window: Duration::from_secs(30),
        ..PoolScalerConfig::default()
    };
    let mut pools = PoolAutoscaler::new();
    pools.upsert_pool("svc", pool_spec(config, class)).unwrap();
    let now = Instant::now();
    let signals = BTreeMap::from([("svc".to_owned(), sample(service(0, 1, 0), 0, now))]);
    let mut fleet = fleet_with(class);

    let d = pools.tick(now, &signals, &mut fleet)["svc"];
    assert_eq!(d.desired_replicas, 1);
    assert_eq!(d.replicas_to_start(), 1);
    assert_eq!(d.reason, PoolReason::ScaleFromZero);

    let sig = &fleet.classes[&class];
    assert_eq!(sig.queue_depth, 1);
    assert_eq!(sig.pending_cpu_millis, 1_000);
    assert_eq!(sig.pending_memory_mib, 2_048);
    let actions = TargetBandScalePolicy::default().scale(&fleet).actions;
    assert!(matches!(
        actions.as_slice(),
        [ScaleAction::Launch { shape_class, count: 1, .. }] if *shape_class == class
    ));
}

#[test]
fn scale_from_zero_starts_all_held_demand_at_once() {
    let mut s = scaler(PoolScalerConfig {
        target_concurrency: 4,
        scaleup_window: Duration::from_secs(30),
        ..PoolScalerConfig::default()
    });
    let now = Instant::now();
    let d = s.step(&sample(service(0, 10, 0), 0, now), now);
    assert_eq!(d.desired_replicas, 3);
    assert_eq!(d.reason, PoolReason::ScaleFromZero);
}

#[test]
fn function_queue_depth_scales_from_zero_and_tracks_backlog() {
    let mut s = scaler(PoolScalerConfig {
        target_concurrency: 2,
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    let d = s.step(&sample(function(5, 0, None), 0, t0), t0);
    assert_eq!(d.desired_replicas, 3);
    assert_eq!(d.reason, PoolReason::ScaleFromZero);

    let t1 = t0 + SECOND;
    let d = s.step(&sample(function(7, 6, None), 3, t1), t1);
    assert_eq!(d.desired_replicas, 7);
    assert_eq!(d.replicas_to_start(), 4);
    assert_eq!(d.reason, PoolReason::ScaleUp);
}

#[test]
fn function_queue_age_over_target_adds_a_replica() {
    let config = PoolScalerConfig {
        target_concurrency: 4,
        queue_age_target: Some(SECOND),
        ..PoolScalerConfig::default()
    };
    let mut s = scaler(config.clone());
    let now = Instant::now();
    let d = s.step(&sample(function(1, 3, Some(SECOND * 5)), 1, now), now);
    assert_eq!(d.desired_replicas, 2);

    let mut young = scaler(config);
    let d = young.step(&sample(function(1, 3, Some(SECOND / 2)), 1, now), now);
    assert_eq!(d.desired_replicas, 1);
    assert_eq!(d.reason, PoolReason::Steady);
}

#[test]
fn queue_age_does_not_stack_replicas_during_a_cold_start() {
    let mut s = scaler(PoolScalerConfig {
        target_concurrency: 10,
        queue_age_target: Some(SECOND),
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    let mut starting = 0;
    for i in 0..30u32 {
        let now = t0 + SECOND * i;
        let signals = PoolSignals {
            starting_replicas: starting,
            ..sample(function(1, 10, Some(SECOND * (5 + i))), 1, now)
        };
        let d = s.step(&signals, now);
        assert!(d.desired_replicas <= 2, "tick {i}: {d:?}");
        if i > 0 {
            assert_eq!(d.replicas_to_start(), 0, "tick {i}");
        }
        starting += d.replicas_to_start();
    }
    assert_eq!(starting, 1);

    for i in 30..60u32 {
        let now = t0 + SECOND * i;
        let ready = if i == 30 { 2 } else { 3 };
        let d = s.step(&sample(function(1, 10, Some(SECOND * i)), ready, now), now);
        assert!(
            d.desired_replicas <= 3,
            "poison input bounded at target + 1: {d:?}"
        );
    }
}

#[test]
fn scale_down_waits_its_window() {
    let mut s = scaler(PoolScalerConfig {
        scaledown_window: Duration::from_secs(60),
        stale_after: Duration::from_secs(120),
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    assert_eq!(
        s.step(&sample(service(4, 0, 0), 4, t0), t0)
            .desired_replicas,
        4
    );

    for secs in [1u32, 30, 60] {
        let now = t0 + SECOND * secs;
        let d = s.step(&sample(service(0, 0, 0), 4, now), now);
        assert_eq!(d.desired_replicas, 4, "at {secs}s");
        assert_eq!(d.demand_replicas, 0);
        assert_eq!(d.reason, PoolReason::HeldByScaleDownWindow);
    }

    let now = t0 + SECOND * 61;
    let d = s.step(&sample(service(0, 0, 0), 4, now), now);
    assert_eq!(d.desired_replicas, 0);
    assert_eq!(d.replicas_to_stop(), 4);
    assert_eq!(d.reason, PoolReason::ScaleDown);
}

#[test]
fn scale_down_lands_on_the_window_peak() {
    let mut s = scaler(PoolScalerConfig {
        scaledown_window: Duration::from_secs(10),
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    s.step(&sample(service(6, 0, 0), 6, t0), t0);
    let t5 = t0 + SECOND * 5;
    s.step(&sample(service(3, 0, 0), 6, t5), t5);
    let t11 = t0 + SECOND * 11;
    let d = s.step(&sample(service(1, 0, 0), 6, t11), t11);
    assert_eq!(d.desired_replicas, 6, "6 was in effect until t5");
    let t16 = t0 + SECOND * 16;
    let d = s.step(&sample(service(1, 0, 0), 6, t16), t16);
    assert_eq!(d.desired_replicas, 3);
    assert_eq!(d.reason, PoolReason::ScaleDown);
}

#[test]
fn fresh_scaler_does_not_scale_down_before_a_full_window() {
    let mut s = scaler(PoolScalerConfig::default());
    let t0 = Instant::now();
    let d = s.step(&sample(service(0, 0, 0), 5, t0), t0);
    assert_eq!(d.desired_replicas, 5);
    assert_eq!(d.reason, PoolReason::HeldByScaleDownWindow);
}

#[test]
fn scale_up_waits_its_window_and_ignores_a_spike() {
    let mut s = scaler(PoolScalerConfig {
        scaleup_window: Duration::from_secs(10),
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    s.step(&sample(service(1, 0, 0), 1, t0), t0);
    let t1 = t0 + SECOND;
    let d = s.step(&sample(service(3, 0, 0), 1, t1), t1);
    assert_eq!(d.desired_replicas, 1);
    assert_eq!(d.reason, PoolReason::HeldByScaleUpWindow);

    let t2 = t0 + SECOND * 2;
    s.step(&sample(service(1, 0, 0), 1, t2), t2);
    let t12 = t0 + SECOND * 12;
    let d = s.step(&sample(service(3, 0, 0), 1, t12), t12);
    assert_eq!(d.desired_replicas, 1, "spike at t2 still in window");

    let t13 = t0 + SECOND * 13;
    let d = s.step(&sample(service(3, 0, 0), 1, t13), t13);
    assert_eq!(d.desired_replicas, 1, "1 was in effect until t12");

    let t22 = t0 + SECOND * 22;
    let d = s.step(&sample(service(3, 0, 0), 1, t22), t22);
    assert_eq!(d.desired_replicas, 3);
    assert_eq!(d.reason, PoolReason::ScaleUp);
}

#[test]
fn scale_up_window_holds_a_fresh_scaler_and_sparse_samples() {
    let config = PoolScalerConfig {
        scaleup_window: Duration::from_secs(30),
        stale_after: Duration::from_secs(200),
        ..PoolScalerConfig::default()
    };
    let t0 = Instant::now();
    let d = scaler(config.clone()).step(&sample(service(50, 0, 0), 1, t0), t0);
    assert_eq!(d.desired_replicas, 1);
    assert_eq!(d.reason, PoolReason::HeldByScaleUpWindow);

    let mut sparse = scaler(config);
    sparse.step(&sample(service(1, 0, 0), 1, t0), t0);
    let t100 = t0 + SECOND * 100;
    let d = sparse.step(&sample(service(50, 0, 0), 1, t100), t100);
    assert_eq!(
        d.desired_replicas, 1,
        "low sample still in effect at window start"
    );
    let t130 = t0 + SECOND * 130;
    let d = sparse.step(&sample(service(50, 0, 0), 1, t130), t130);
    assert_eq!(d.desired_replicas, 16);
    assert_eq!(d.reason, PoolReason::ScaleUp);
}

#[test]
fn draining_replicas_are_not_capacity() {
    let mut s = scaler(PoolScalerConfig {
        target_concurrency: 2,
        ..PoolScalerConfig::default()
    });
    let now = Instant::now();
    let signals = PoolSignals {
        draining_replicas: 3,
        ..sample(service(8, 0, 0), 2, now)
    };
    let d = s.step(&signals, now);
    assert_eq!(d.current_replicas, 2);
    assert_eq!(d.desired_replicas, 4);
    assert_eq!(d.replicas_to_start(), 2);

    let only_draining = PoolSignals {
        draining_replicas: 3,
        ..sample(service(0, 1, 0), 0, now)
    };
    let d = scaler(PoolScalerConfig::default()).step(&only_draining, now);
    assert_eq!(d.reason, PoolReason::ScaleFromZero);
    assert_eq!(d.desired_replicas, 1);
}

#[test]
fn starting_replicas_count_as_capacity() {
    let mut s = scaler(PoolScalerConfig::default());
    let now = Instant::now();
    let signals = PoolSignals {
        starting_replicas: 1,
        ..sample(service(0, 1, 0), 0, now)
    };
    let d = s.step(&signals, now);
    assert_eq!(d.desired_replicas, 1);
    assert_eq!(d.replicas_to_start(), 0);
}

#[test]
fn stale_signals_do_not_scale_down_a_busy_pool() {
    let mut s = scaler(PoolScalerConfig {
        scaledown_window: Duration::from_secs(5),
        stale_after: Duration::from_secs(10),
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    s.step(&sample(service(4, 0, 0), 4, t0), t0);

    let t30 = t0 + SECOND * 30;
    let d = s.step(&sample(service(0, 0, 0), 4, t0 + SECOND), t30);
    assert_eq!(d.desired_replicas, 4);
    assert_eq!(d.reason, PoolReason::StaleSignals);

    let t31 = t0 + SECOND * 31;
    let d = s.step(&sample(service(0, 0, 0), 4, t31), t31);
    assert_eq!(d.desired_replicas, 4, "needs a fresh full window first");
    assert_eq!(d.reason, PoolReason::HeldByScaleDownWindow);

    let t36 = t0 + SECOND * 36;
    let d = s.step(&sample(service(0, 0, 0), 4, t36), t36);
    assert_eq!(d.desired_replicas, 0);
}

#[test]
fn min_max_and_buffer_replicas() {
    let config = PoolScalerConfig {
        target_concurrency: 10,
        min_replicas: 1,
        max_replicas: 8,
        buffer_replicas: 2,
        scaledown_window: Duration::ZERO,
        ..PoolScalerConfig::default()
    };
    let now = Instant::now();

    let d = scaler(config.clone()).step(&sample(service(25, 0, 0), 3, now), now);
    assert_eq!(d.desired_replicas, 5);

    let d = scaler(config.clone()).step(&sample(service(1_000, 0, 0), 3, now), now);
    assert_eq!(d.desired_replicas, 8);

    let d = scaler(config.clone()).step(&sample(service(0, 0, 0), 3, now), now);
    assert_eq!(d.desired_replicas, 1);

    let d = scaler(config).step(&sample(service(0, 0, 0), 12, now), now);
    assert_eq!(d.desired_replicas, 1);
}

#[test]
fn pool_demand_aggregates_into_class_signals() {
    let class = 3;
    let other = 4;
    let mut pools = PoolAutoscaler::new();
    pools
        .upsert_pool("svc", pool_spec(PoolScalerConfig::default(), class))
        .unwrap();
    pools
        .upsert_pool(
            "fn",
            PoolSpec {
                config: PoolScalerConfig::default(),
                shape_class: class,
                replica_cpu_millis: 500,
                replica_memory_mib: 512,
            },
        )
        .unwrap();
    pools
        .upsert_pool("quiet", pool_spec(PoolScalerConfig::default(), other))
        .unwrap();
    let now = Instant::now();
    let signals = BTreeMap::from([
        ("svc".to_owned(), sample(service(3, 1, 0), 1, now)),
        ("fn".to_owned(), sample(function(2, 0, None), 0, now)),
    ]);
    let mut fleet = fleet_with(class);
    fleet.insert_class(class_spec(other), ClassSignals::empty(other));
    fleet.classes.remove(&class);

    let decisions = pools.tick(now, &signals, &mut fleet);
    assert_eq!(
        decisions.len(),
        2,
        "a pool without a sample gets no decision"
    );
    assert_eq!(decisions["svc"].replicas_to_start(), 3);
    assert_eq!(decisions["fn"].replicas_to_start(), 2);

    let sig = &fleet.classes[&class];
    assert_eq!(sig.queue_depth, 5);
    assert_eq!(sig.pending_cpu_millis, 3 * 1_000 + 2 * 500);
    assert_eq!(sig.pending_memory_mib, 3 * 2_048 + 2 * 512);
    assert_eq!(fleet.classes[&other].queue_depth, 0);
}

#[test]
fn upsert_keeps_history_and_rejects_bad_config() {
    let mut pools = PoolAutoscaler::new();
    let class = 5;
    pools
        .upsert_pool("svc", pool_spec(PoolScalerConfig::default(), class))
        .unwrap();
    let t0 = Instant::now();
    let mut fleet = fleet_with(class);
    let busy = BTreeMap::from([("svc".to_owned(), sample(service(4, 0, 0), 4, t0))]);
    pools.tick(t0, &busy, &mut fleet);

    pools
        .upsert_pool(
            "svc",
            pool_spec(
                PoolScalerConfig {
                    max_replicas: 32,
                    ..PoolScalerConfig::default()
                },
                class,
            ),
        )
        .unwrap();
    let t1 = t0 + SECOND;
    let idle = BTreeMap::from([("svc".to_owned(), sample(service(0, 0, 0), 4, t1))]);
    assert_eq!(pools.tick(t1, &idle, &mut fleet)["svc"].desired_replicas, 4);

    for bad in [
        PoolScalerConfig {
            target_concurrency: 0,
            ..PoolScalerConfig::default()
        },
        PoolScalerConfig {
            min_replicas: 3,
            max_replicas: 2,
            ..PoolScalerConfig::default()
        },
        PoolScalerConfig {
            stale_after: Duration::ZERO,
            ..PoolScalerConfig::default()
        },
        PoolScalerConfig {
            scaledown_window: Duration::MAX,
            ..PoolScalerConfig::default()
        },
        PoolScalerConfig {
            scaleup_window: MAX_POOL_WINDOW + SECOND,
            ..PoolScalerConfig::default()
        },
    ] {
        assert!(PoolScaler::new(bad.clone()).is_err());
        assert!(pools.upsert_pool("svc", pool_spec(bad, class)).is_err());
    }
    assert!(pools.remove_pool("svc"));
    assert!(!pools.remove_pool("svc"));
}

#[test]
fn a_gap_in_samples_is_not_observed_time() {
    let mut s = scaler(PoolScalerConfig {
        scaledown_window: Duration::from_secs(60),
        ..PoolScalerConfig::default()
    });
    let t0 = Instant::now();
    s.step(&sample(service(1, 0, 0), 5, t0), t0);
    let back = t0 + Duration::from_secs(600);
    let d = s.step(&sample(service(1, 0, 0), 5, back), back);
    assert_eq!(d.desired_replicas, 5, "the 10-minute gap was not watched");
    assert_eq!(d.reason, PoolReason::HeldByScaleDownWindow);
}
