use rvisor_infra_membership::{
    RegionCapacitySnapshot, RegionGpuCapacity, RegionState, RegionStatusEvent, RegionStatusRecord,
};
use rvisor_protocol::{GpuKind, JobId, JobTier, MAX_JOB_LOCAL_SHARD, MAX_JOB_REGION_ID};

use crate::blackout::{RegionPeerConfig, ReplicationGroup};

use super::*;

fn peer(region_id: u16, region_name: &str, allow_sensitive_failover: bool) -> RegionPeerConfig {
    RegionPeerConfig {
        region_id,
        region_name: region_name.to_owned(),
        allow_sensitive_failover,
    }
}

fn healthy_snapshot(region_id: &str, allow_sensitive: bool) -> RegionCapacitySnapshot {
    RegionCapacitySnapshot {
        region_id: region_id.to_owned(),
        state: RegionState::Healthy,
        epoch: 1,
        healthy_workers: 4,
        total_workers: 4,
        free_cpu_millis: 32_000,
        free_memory_mib: 65_536,
        on_demand_workers: 2,
        spot_workers: 2,
        gpus: vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA H100 80GB HBM3".into(),
            free_gpus: 4,
            total_gpus: 8,
            available_workers: 2,
        }],
        allow_sensitive,
        updated_at_unix_ms: 1_000,
    }
}

fn test_planner() -> MultiRegionFallbackPlanner {
    let mut planner = MultiRegionFallbackPlanner::new(vec![
        ReplicationGroup {
            group_id: "na".into(),
            members: vec![
                peer(3, "us-central-1", true),
                peer(1, "us-east-1", false),
                peer(2, "us-west-2", true),
            ],
        },
        ReplicationGroup {
            group_id: "eu".into(),
            members: vec![peer(10, "eu-central-1", true)],
        },
    ])
    .expect("valid replication groups");

    assert!(planner.update_region_capacity(healthy_snapshot("us-east-1", false)));
    assert!(planner.update_region_capacity(healthy_snapshot("us-west-2", true)));
    assert!(planner.update_region_capacity(healthy_snapshot("us-central-1", true)));
    assert!(planner.update_region_capacity(healthy_snapshot("eu-central-1", true)));
    planner
}

#[test]
fn region_preference_validation_rejects_empty_duplicates_and_oversized_lists() {
    assert_eq!(
        RegionPreference::with_fallback(Vec::new()).unwrap_err(),
        RegionPreferenceError::EmptyRegions
    );
    assert_eq!(
        RegionPreference::pinned("").unwrap_err(),
        RegionPreferenceError::EmptyRegionName { index: 0 }
    );
    assert_eq!(
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-east-1".into()]).unwrap_err(),
        RegionPreferenceError::DuplicateRegion("us-east-1".into())
    );

    let too_many: Vec<String> = (0..=MAX_ORDERED_REGIONS)
        .map(|i| format!("region-{i}"))
        .collect();
    assert_eq!(
        RegionPreference::with_fallback(too_many).unwrap_err(),
        RegionPreferenceError::TooManyRegions {
            count: MAX_ORDERED_REGIONS + 1,
            max: MAX_ORDERED_REGIONS,
        }
    );

    let valid = RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()])
        .expect("valid preference");
    assert_eq!(valid.primary(), Some("us-east-1"));
    assert!(valid.allow_fallback);
    assert!(!valid.expand_replication_group);
}

#[test]
fn unknown_region_and_missing_capacity_recorded_in_audit_trail_and_stats() {
    let mut planner = test_planner();
    // Register a region without any capacity snapshot by building a fresh planner.
    let mut sparse = MultiRegionFallbackPlanner::new(vec![ReplicationGroup {
        group_id: "na".into(),
        members: vec![peer(1, "us-east-1", true), peer(2, "us-west-2", true)],
    }])
    .unwrap();
    assert!(sparse.update_region_capacity(healthy_snapshot("us-west-2", true)));

    let pref = RegionPreference::with_fallback(vec![
        "ap-nowhere-1".into(),
        "us-east-1".into(),
        "us-west-2".into(),
    ])
    .unwrap();
    let req = RegionPlacementDemand::cpu_only(2_000, 4_096, JobTier::OnDemand);

    let decision = sparse.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-west-2".into(),
            region_id: 2,
            is_primary: false,
            fallback_index: 2,
            skipped: vec![
                FallbackAttempt {
                    region_name: "ap-nowhere-1".into(),
                    region_id: None,
                    reason: RegionSkipReason::UnknownRegion,
                },
                FallbackAttempt {
                    region_name: "us-east-1".into(),
                    region_id: Some(1),
                    reason: RegionSkipReason::InsufficientCapacity,
                },
            ],
        }
    );
    assert_eq!(sparse.resolve_job_region_id(&decision), Some(2));

    let stats = sparse.stats();
    assert_eq!(stats.primary_placements, 0);
    assert_eq!(stats.fallback_placements, 1);
    assert_eq!(stats.exhausted_placements, 0);
    assert_eq!(stats.skip_count(RegionSkipReason::UnknownRegion), 1);
    assert_eq!(stats.skip_count(RegionSkipReason::InsufficientCapacity), 1);
    assert_eq!(stats.total_skips(), 2);

    // Unknown capacity update returns false.
    assert!(!planner.update_region_capacity(healthy_snapshot("ap-nowhere-1", true)));
    assert!(!planner.cordon_region("ap-nowhere-1"));
    assert!(!planner.uncordon_region("ap-nowhere-1"));
}

#[test]
fn epoch_fencing_and_recovering_state_keep_fallback_deterministic() {
    let mut planner = test_planner();
    let pref =
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()]).unwrap();
    let req = RegionPlacementDemand::cpu_only(1_000, 1_024, JobTier::Spot);

    assert!(planner.apply_region_status(&RegionStatusRecord {
        region_id: "us-east-1".into(),
        state: RegionState::Blackout,
        epoch: 3,
        updated_at_unix_ms: 3_000,
        reason: "outage".into(),
    }));
    // Stale epoch 2 Healthy update must be ignored.
    assert!(!planner.apply_region_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: None,
        state: RegionState::Healthy,
        epoch: 2,
        updated_at_unix_ms: 2_000,
        reason: "stale".into(),
    }));

    let dec1 = planner.select_region(&pref, &req);
    assert_eq!(dec1.selected_region_id(), Some(2));
    assert_eq!(dec1.skipped()[0].reason, RegionSkipReason::RegionBlackout);

    // Move to Recovering (epoch 4) -> still skipped with RegionRecovering.
    assert!(planner.apply_region_status(&RegionStatusRecord {
        region_id: "us-east-1".into(),
        state: RegionState::Recovering,
        epoch: 4,
        updated_at_unix_ms: 4_000,
        reason: "validating".into(),
    }));
    let dec2 = planner.select_region(&pref, &req);
    assert_eq!(dec2.selected_region_id(), Some(2));
    assert_eq!(dec2.skipped()[0].reason, RegionSkipReason::RegionRecovering);

    // Return to Healthy (epoch 5) -> primary selected again.
    assert!(planner.apply_region_status(&RegionStatusRecord {
        region_id: "us-east-1".into(),
        state: RegionState::Healthy,
        epoch: 5,
        updated_at_unix_ms: 5_000,
        reason: "recovered".into(),
    }));
    let dec3 = planner.select_region(&pref, &req);
    assert_eq!(
        dec3,
        FallbackDecision::Selected {
            region_name: "us-east-1".into(),
            region_id: 1,
            is_primary: true,
            fallback_index: 0,
            skipped: Vec::new(),
        }
    );
}

#[test]
fn expand_replication_group_deduplicates_explicit_regions_and_sorts_peers_by_id() {
    let mut planner = test_planner();
    assert!(planner.cordon_region("us-east-1"));
    assert!(planner.cordon_region("us-west-2"));

    // Explicit list has us-east-1 and us-west-2; expanding replication group should append
    // us-central-1 (region_id = 3) without duplicating us-west-2, and NOT touch eu-central-1.
    let pref =
        RegionPreference::new(vec!["us-east-1".into(), "us-west-2".into()], true, true).unwrap();
    let req = RegionPlacementDemand::cpu_only(1_000, 1_024, JobTier::OnDemand);

    let decision = planner.select_region(&pref, &req);
    assert_eq!(
        decision,
        FallbackDecision::Selected {
            region_name: "us-central-1".into(),
            region_id: 3,
            is_primary: false,
            fallback_index: 2,
            skipped: vec![
                FallbackAttempt {
                    region_name: "us-east-1".into(),
                    region_id: Some(1),
                    reason: RegionSkipReason::RegionCordoned,
                },
                FallbackAttempt {
                    region_name: "us-west-2".into(),
                    region_id: Some(2),
                    reason: RegionSkipReason::RegionCordoned,
                },
            ],
        }
    );
}

#[test]
fn pack_region_shard_id_respects_protocol_bounds_and_roundtrips_job_id() {
    let shard = pack_region_shard_id(2, 17).expect("valid region + local shard");
    let job_id = JobId::new(shard, 999);
    assert_eq!(job_id.region_id(), 2);
    assert_eq!(job_id.local_shard(), 17);

    assert!(pack_region_shard_id(u16::from(MAX_JOB_REGION_ID), MAX_JOB_LOCAL_SHARD).is_some());
    assert!(pack_region_shard_id(u16::from(MAX_JOB_REGION_ID) + 1, 0).is_none());
    assert!(pack_region_shard_id(1, MAX_JOB_LOCAL_SHARD + 1).is_none());
    assert!(pack_region_shard_id(300, 0).is_none());
}

#[test]
fn gpu_demand_matches_tokens_and_rejects_false_positives() {
    let mut planner = test_planner();
    // Primary has only L40S; secondary has H100.
    let mut east = healthy_snapshot("us-east-1", true);
    east.gpus = vec![RegionGpuCapacity {
        gpu_kind: "NVIDIA L40S".into(),
        free_gpus: 4,
        total_gpus: 4,
        available_workers: 1,
    }];
    planner.update_region_capacity(east);

    let pref =
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()]).unwrap();
    let req = RegionPlacementDemand::cpu_only(4_000, 8_192, JobTier::OnDemand)
        .with_gpu(2, GpuKind::new("H100").unwrap());

    let decision = planner.select_region(&pref, &req);
    assert_eq!(decision.selected_region_name(), Some("us-west-2"));
    assert_eq!(
        decision.skipped(),
        &[FallbackAttempt {
            region_name: "us-east-1".into(),
            region_id: Some(1),
            reason: RegionSkipReason::NoMatchingGpuClass,
        }]
    );
}

#[test]
fn sensitive_demand_enforces_peer_config_even_with_allow_sensitive_snapshot() {
    let mut planner = test_planner();
    // In `test_planner`, `us-east-1` has `allow_sensitive_failover = false`; even if a raw
    // snapshot carries `allow_sensitive = true`, sensitive placement must skip `us-east-1`.
    planner.update_region_capacity(healthy_snapshot("us-east-1", true));
    let pref =
        RegionPreference::with_fallback(vec!["us-east-1".into(), "us-west-2".into()]).unwrap();
    let req = RegionPlacementDemand::cpu_only(1_000, 1_024, JobTier::OnDemand).with_sensitive(true);
    let decision = planner.select_region(&pref, &req);
    assert_eq!(decision.selected_region_name(), Some("us-west-2"));
    assert_eq!(
        decision.skipped(),
        &[FallbackAttempt {
            region_name: "us-east-1".into(),
            region_id: Some(1),
            reason: RegionSkipReason::SensitiveNotPermitted,
        }]
    );
}
