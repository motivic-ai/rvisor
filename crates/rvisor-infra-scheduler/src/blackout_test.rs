use super::*;

fn peer(region_id: u16, region_name: &str, allow_sensitive_failover: bool) -> RegionPeerConfig {
    RegionPeerConfig {
        region_id,
        region_name: region_name.to_owned(),
        allow_sensitive_failover,
    }
}

#[test]
fn validates_duplicate_region_id_and_name() {
    let dup_id = RegionBlackoutCoordinator::new(vec![
        ReplicationGroup {
            group_id: "g1".into(),
            members: vec![peer(1, "us-east-1", false)],
        },
        ReplicationGroup {
            group_id: "g2".into(),
            members: vec![peer(1, "us-west-2", false)],
        },
    ]);
    assert_eq!(
        dup_id.unwrap_err(),
        BlackoutConfigError::DuplicateRegionId(1)
    );

    let dup_name = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "g1".into(),
        members: vec![peer(1, "us-east-1", false), peer(2, "us-east-1", true)],
    }]);
    assert_eq!(
        dup_name.unwrap_err(),
        BlackoutConfigError::DuplicateRegionName("us-east-1".into())
    );

    let empty_name = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "g1".into(),
        members: vec![peer(1, "", false)],
    }]);
    assert_eq!(
        empty_name.unwrap_err(),
        BlackoutConfigError::EmptyRegionName { region_id: 1 }
    );
}

#[test]
fn epoch_fencing_ignores_stale_and_unknown_events() {
    let mut coord = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
        group_id: "na".into(),
        members: vec![peer(1, "us-east-1", false), peer(2, "us-west-2", true)],
    }])
    .unwrap();

    // Unknown region ignored.
    assert!(!coord.apply_event(&RegionStatusEvent {
        region_id: "ap-south-1".into(),
        previous_state: None,
        state: RegionState::Blackout,
        epoch: 1,
        updated_at_unix_ms: 100,
        reason: "unknown".into(),
    }));
    assert_eq!(coord.stats().events_applied, 0);

    // Apply epoch 2 Blackout.
    assert!(coord.apply_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: Some(RegionState::Degraded),
        state: RegionState::Blackout,
        epoch: 2,
        updated_at_unix_ms: 200,
        reason: "outage".into(),
    }));
    assert_eq!(coord.region_state(1), RegionState::Blackout);
    assert_eq!(coord.stats().blackouts_entered, 1);

    // Stale epoch 1 and duplicate epoch 2 ignored.
    assert!(!coord.apply_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: None,
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 150,
        reason: "stale".into(),
    }));
    assert!(!coord.apply_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: Some(RegionState::Degraded),
        state: RegionState::Degraded,
        epoch: 2,
        updated_at_unix_ms: 200,
        reason: "dup".into(),
    }));
    assert_eq!(coord.region_state(1), RegionState::Blackout);
    assert_eq!(coord.stats().events_applied, 1);

    // Numeric string fallback also resolves configured region_id.
    assert!(coord.apply_event(&RegionStatusEvent {
        region_id: "1".into(),
        previous_state: Some(RegionState::Blackout),
        state: RegionState::Recovering,
        epoch: 3,
        updated_at_unix_ms: 300,
        reason: "recovering".into(),
    }));
    assert_eq!(coord.region_state(1), RegionState::Recovering);
    assert_eq!(coord.stats().events_applied, 2);
}

#[test]
fn healthy_peers_sorted_and_filtered_by_group() {
    let mut coord = RegionBlackoutCoordinator::new(vec![
        ReplicationGroup {
            group_id: "na".into(),
            members: vec![
                peer(3, "us-central-1", false),
                peer(1, "us-east-1", false),
                peer(2, "us-west-2", true),
            ],
        },
        ReplicationGroup {
            group_id: "eu".into(),
            members: vec![peer(10, "eu-west-1", false), peer(11, "eu-central-1", true)],
        },
    ])
    .unwrap();

    let peers: Vec<u16> = coord
        .healthy_peers(1)
        .into_iter()
        .map(|p| p.region_id)
        .collect();
    assert_eq!(peers, vec![2, 3]);

    // Degrading region 2 removes it from healthy_peers(1).
    coord.apply_event(&RegionStatusEvent {
        region_id: "us-west-2".into(),
        previous_state: Some(RegionState::Healthy),
        state: RegionState::Degraded,
        epoch: 1,
        updated_at_unix_ms: 100,
        reason: "packet loss".into(),
    });
    let peers_after: Vec<u16> = coord
        .healthy_peers(1)
        .into_iter()
        .map(|p| p.region_id)
        .collect();
    assert_eq!(peers_after, vec![3]);
}
