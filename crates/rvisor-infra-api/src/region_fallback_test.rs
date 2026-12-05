use super::*;

fn two_region_router() -> RegionFallbackRouter {
    RegionFallbackRouter::new(vec![
        RegionEndpointEntry {
            region_id: 1,
            region_name: "us-east-1".to_owned(),
            allow_sensitive_failover: true,
        },
        RegionEndpointEntry {
            region_id: 2,
            region_name: "us-west-2".to_owned(),
            allow_sensitive_failover: true,
        },
    ])
    .expect("valid router")
}

fn capacity(region: &str, free_cpu_millis: u64, free_memory_mib: u64) -> RegionCapacitySnapshot {
    RegionCapacitySnapshot {
        region_id: region.to_owned(),
        state: RegionState::Healthy,
        epoch: 1,
        healthy_workers: 4,
        total_workers: 4,
        free_cpu_millis,
        free_memory_mib,
        on_demand_workers: 4,
        spot_workers: 2,
        gpus: Vec::new(),
        allow_sensitive: true,
        updated_at_unix_ms: 1_000,
    }
}

#[test]
fn primary_healthy_fast_path_selects_primary() {
    let router = two_region_router();
    let regions = vec!["us-east-1".to_owned(), "us-west-2".to_owned()];
    let decision = router.select_region(&regions, true, &RegionFallbackDemand::default());
    assert_eq!(
        decision,
        RegionFallbackDecision::Selected {
            region_name: "us-east-1".to_owned(),
            region_id: 1,
            is_primary: true,
            fallback_index: 0,
            skipped: Vec::new(),
        }
    );
    assert_eq!(router.stats().primary_placements, 1);
}

#[test]
fn primary_blackout_fails_over_to_secondary() {
    let router = two_region_router();
    assert!(router.apply_region_event(&RegionStatusEvent {
        region_id: "us-east-1".to_owned(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 2,
        reason: "az power loss".to_owned(),
        updated_at_unix_ms: 2_000,
    }));
    let regions = vec!["us-east-1".to_owned(), "us-west-2".to_owned()];
    let decision = router.select_region(&regions, true, &RegionFallbackDemand::default());
    match decision {
        RegionFallbackDecision::Selected {
            region_name,
            region_id,
            is_primary,
            fallback_index,
            skipped,
        } => {
            assert_eq!(region_name, "us-west-2");
            assert_eq!(region_id, 2);
            assert!(!is_primary);
            assert_eq!(fallback_index, 1);
            assert_eq!(skipped.len(), 1);
            assert_eq!(skipped[0].reason, RegionSkipReason::RegionBlackout);
        }
        other => panic!("expected secondary selection, got {other:?}"),
    }
    assert_eq!(router.stats().fallback_placements, 1);
}

#[test]
fn primary_capacity_exhausted_fails_over_to_secondary() {
    let router = two_region_router();
    assert!(router.update_region_capacity(capacity("us-east-1", 250, 128)));
    assert!(router.update_region_capacity(capacity("us-west-2", 8_000, 16_384)));

    let regions = vec!["us-east-1".to_owned(), "us-west-2".to_owned()];
    let decision = router.select_region(&regions, true, &RegionFallbackDemand::default());
    assert_eq!(decision.selected_region_name(), Some("us-west-2"));
    assert_eq!(decision.selected_region_id(), Some(2));
}

#[test]
fn all_regions_unavailable_returns_exhausted() {
    let router = two_region_router();
    assert!(router.cordon_region("us-east-1"));
    assert!(router.apply_region_event(&RegionStatusEvent {
        region_id: "us-west-2".to_owned(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Blackout,
        epoch: 3,
        reason: "outage".to_owned(),
        updated_at_unix_ms: 3_000,
    }));
    let regions = vec!["us-east-1".to_owned(), "us-west-2".to_owned()];
    let decision = router.select_region(&regions, true, &RegionFallbackDemand::default());
    match decision {
        RegionFallbackDecision::Exhausted { skipped } => {
            assert_eq!(skipped.len(), 2);
            assert_eq!(skipped[0].reason, RegionSkipReason::RegionCordoned);
            assert_eq!(skipped[1].reason, RegionSkipReason::RegionBlackout);
        }
        other => panic!("expected exhausted, got {other:?}"),
    }
    assert_eq!(router.stats().exhausted_placements, 1);
}
