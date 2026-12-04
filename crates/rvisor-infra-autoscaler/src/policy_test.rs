use super::*;

fn sample_spec(id: ShapeClassId, pool: CapacityPool) -> ShapeClassSpec {
    ShapeClassSpec {
        id,
        name: format!("class-{id}"),
        arch: HostArch::Arm64,
        requires_kvm: true,
        gpu: None,
        pool,
        worker_cpu_millis: 8_000,
        worker_memory_mib: 16_384,
        default_notice_ms: if pool.is_reclaimable() { 120_000 } else { 0 },
        instance_type: "c7g.2xlarge".to_owned(),
        min_workers: 1,
        max_workers: 10,
    }
}

#[test]
fn binary_plugin_codec_roundtrip() {
    let mut signals = FleetSignals::new(123_456);
    let mut sig = ClassSignals::empty(7);
    sig.queue_depth = 12;
    sig.refusal_rate_per_sec = 2.5;
    sig.active_workers = 2;
    sig.last_scale_up_ms = Some(100_000);
    signals.insert_class(sample_spec(7, CapacityPool::Spot), sig);

    let encoded = encode_fleet_signals(&signals).unwrap();
    let decoded = decode_fleet_signals(&encoded).unwrap();
    assert_eq!(signals, decoded);

    let policy = TargetBandScalePolicy::default();
    let decision = policy.scale(&signals);
    let enc_dec = encode_scale_decision(&decision).unwrap();
    let dec_dec = decode_scale_decision(&enc_dec).unwrap();
    assert_eq!(decision, dec_dec);
}

#[test]
fn config_rejects_nonpositive_or_nan_refusal_thresholds() {
    assert!(
        TargetBandConfig {
            refusal_rate_threshold: 0.0,
            ..TargetBandConfig::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        TargetBandConfig {
            refusal_rate_threshold: f64::NAN,
            ..TargetBandConfig::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        TargetBandConfig {
            refusal_count_threshold: 0,
            ..TargetBandConfig::default()
        }
        .validate()
        .is_err()
    );
}

#[test]
fn max_workers_cap_clamps_to_active_workers() {
    let policy = TargetBandScalePolicy::default();
    let mut signals = FleetSignals::new(100_000);
    let mut spec = sample_spec(1, CapacityPool::Spot);
    spec.max_workers = 2;
    let mut sig = ClassSignals::empty(1);
    sig.active_workers = 1;
    sig.pending_launches = 5; // effective = 6 > max 2, but only 1 active worker can be terminated
    signals.insert_class(spec, sig);
    let d = policy.scale(&signals);
    assert_eq!(
        d.actions,
        vec![ScaleAction::Terminate {
            shape_class: 1,
            count: 1,
            pool: CapacityPool::Spot,
            reason: ScaleReason::MaxWorkersCap,
        }]
    );
}

#[test]
fn scale_down_respects_hysteresis_and_cooldown() {
    let policy = TargetBandScalePolicy::default();
    let mut signals = FleetSignals::new(200_000);
    let mut sig = ClassSignals::empty(1);
    sig.active_workers = 5;
    sig.cpu_utilization = 0.10;
    sig.memory_utilization = 0.10;
    sig.consecutive_low_util_samples = 2; // below default 3
    signals.insert_class(sample_spec(1, CapacityPool::OnDemand), sig.clone());

    let d1 = policy.scale(&signals);
    assert!(d1.actions.is_empty());
    assert!(d1.trace.entries[0].suppressed_by_hysteresis);

    // Hit hysteresis threshold, but within cooldown of a recent scale-up.
    sig.consecutive_low_util_samples = 3;
    sig.last_scale_up_ms = Some(180_000);
    signals.classes.insert(1, sig.clone());
    let d2 = policy.scale(&signals);
    assert!(d2.actions.is_empty());
    assert!(d2.trace.entries[0].suppressed_by_cooldown);

    // After cooldown expires, shrink happens cleanly.
    signals.timestamp_ms = 250_000;
    let d3 = policy.scale(&signals);
    assert_eq!(d3.actions.len(), 1);
    assert!(matches!(
        d3.actions[0],
        ScaleAction::Terminate {
            shape_class: 1,
            count: 4,
            pool: CapacityPool::OnDemand,
            reason: ScaleReason::LowUtilization
        }
    ));
}
