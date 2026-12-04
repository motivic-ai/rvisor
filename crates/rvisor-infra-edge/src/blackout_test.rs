use std::net::Ipv4Addr;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{ClusterConfig, NodeId, RaftConfig, WalDurability};

use crate::port_blocks::{PoolConfig, PoolId};

use super::*;

#[test]
fn region_status_json_roundtrip_single_and_list() {
    let ev = RegionStatusEvent {
        region_id: 7,
        state: RegionState::Blackout,
        epoch: 42,
        updated_at_unix_ms: 1_700_000_012_345,
    };
    let encoded = ev.to_json();
    let decoded = RegionStatusEvent::from_json_str(&encoded).expect("decode single event");
    assert_eq!(decoded, ev);

    // Case-insensitive state parsing & envelope object matching GET /v1/internal/regions/status
    let envelope = br#"{
        "regions": [
            {"region_id": 1, "state": "Healthy", "epoch": 3, "updated_at_unix_ms": 1000},
            {"region_id": 2, "state": "blackout", "epoch": 10, "updated_at_unix_ms": 2000},
            {"region_id": 3, "state": "Recovering", "epoch": 11, "updated_at_unix_ms": 3000},
            {"region_id": 4, "state": "DEGRADED", "epoch": 5, "updated_at_unix_ms": 4000}
        ]
    }"#;
    let list = parse_region_status_list_json(envelope).expect("parse envelope");
    assert_eq!(list.len(), 4);
    assert_eq!(list[0].state, RegionState::Healthy);
    assert_eq!(list[1].state, RegionState::Blackout);
    assert_eq!(list[2].state, RegionState::Recovering);
    assert_eq!(list[3].state, RegionState::Degraded);

    // Bare JSON array form
    let bare =
        br#"[{"region_id": 9, "state": "blackout", "epoch": 99, "updated_at_unix_ms": 555}]"#;
    let bare_list = parse_region_status_list_json(bare).expect("parse bare array");
    assert_eq!(bare_list.len(), 1);
    assert_eq!(bare_list[0].region_id, 9);
    assert_eq!(bare_list[0].epoch, 99);
}

#[test]
fn region_status_json_rejects_malformed_missing_fields_and_unknown_status() {
    // Malformed JSON
    assert!(RegionStatusEvent::from_json_bytes(b"").is_err());
    assert!(RegionStatusEvent::from_json_bytes(b"{not json").is_err());
    assert!(RegionStatusEvent::from_json_bytes(b"[]").is_err());

    // Missing required fields
    assert!(
        RegionStatusEvent::from_json_bytes(
            br#"{"state": "healthy", "epoch": 1, "updated_at_unix_ms": 10}"#
        )
        .is_err()
    );
    assert!(
        RegionStatusEvent::from_json_bytes(
            br#"{"region_id": 1, "epoch": 1, "updated_at_unix_ms": 10}"#
        )
        .is_err()
    );
    assert!(
        RegionStatusEvent::from_json_bytes(
            br#"{"region_id": 1, "state": "healthy", "updated_at_unix_ms": 10}"#
        )
        .is_err()
    );

    // Unknown status string
    assert!(
        RegionStatusEvent::from_json_bytes(
            br#"{"region_id": 1, "state": "offline", "epoch": 1, "updated_at_unix_ms": 10}"#
        )
        .is_err()
    );

    // List parser rejects malformed JSON, missing `regions` key, and bad element status
    assert!(parse_region_status_list_json(b"not-json").is_err());
    assert!(parse_region_status_list_json(br#"{"other": []}"#).is_err());
    assert!(
        parse_region_status_list_json(
            br#"{"regions": [{"region_id": 1, "state": "bogus", "epoch": 1, "updated_at_unix_ms": 0}]}"#
        )
        .is_err()
    );
    assert!(parse_region_status_list_json(br#"[{"region_id": 1, "state": "healthy"}]"#).is_err());
}

#[test]
fn region_health_tracker_enforces_strict_monotonic_epochs_and_blackout_fence() {
    let mut tracker = RegionHealthTracker::new();

    // Initial Healthy at epoch 5
    let t1 = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Healthy,
            epoch: 5,
            updated_at_unix_ms: 100,
        })
        .unwrap();
    assert_eq!(
        t1,
        RegionTransition::Updated {
            region_id: 1,
            previous_state: None,
            new_state: RegionState::Healthy,
            epoch: 5,
        }
    );

    // Duplicate Healthy at same epoch 5 is Unchanged
    let t_dup_healthy = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Healthy,
            epoch: 5,
            updated_at_unix_ms: 100,
        })
        .unwrap();
    assert_eq!(
        t_dup_healthy,
        RegionTransition::Unchanged {
            region_id: 1,
            state: RegionState::Healthy,
            epoch: 5,
        }
    );

    // Stale epoch 4 rejected
    let err = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Degraded,
            epoch: 4,
            updated_at_unix_ms: 101,
        })
        .unwrap_err();
    assert_eq!(
        err,
        BlackoutError::StaleEpoch {
            region_id: 1,
            current_epoch: 5,
            event_epoch: 4,
        }
    );

    // Enter Blackout at epoch 10
    let t2 = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 10,
            updated_at_unix_ms: 200,
        })
        .unwrap();
    assert_eq!(
        t2,
        RegionTransition::EnteredBlackout {
            region_id: 1,
            previous_state: Some(RegionState::Healthy),
            epoch: 10,
        }
    );
    assert!(tracker.is_blacked_out(1));
    assert_eq!(tracker.active_blackout_epoch(1), Some(10));

    // Duplicate Blackout at same epoch 10 is idempotent
    let t_dup = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 10,
            updated_at_unix_ms: 201,
        })
        .unwrap();
    assert_eq!(
        t_dup,
        RegionTransition::Unchanged {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 10,
        }
    );

    // Recovery at epoch == 10 MUST be rejected
    for state in [
        RegionState::Recovering,
        RegionState::Healthy,
        RegionState::Degraded,
    ] {
        let err = tracker
            .apply(RegionStatusEvent {
                region_id: 1,
                state,
                epoch: 10,
                updated_at_unix_ms: 202,
            })
            .unwrap_err();
        assert_eq!(
            err,
            BlackoutError::RecoveryRequiresHigherEpoch {
                region_id: 1,
                blackout_epoch: 10,
                event_epoch: 10,
            }
        );
    }
    assert!(tracker.is_blacked_out(1));

    // Recovery at strictly higher epoch 11 succeeds
    let t3 = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Recovering,
            epoch: 11,
            updated_at_unix_ms: 300,
        })
        .unwrap();
    assert_eq!(
        t3,
        RegionTransition::Recovered {
            region_id: 1,
            new_state: RegionState::Recovering,
            epoch: 11,
        }
    );
    assert!(!tracker.is_blacked_out(1));
    assert_eq!(
        tracker.region_record(1).unwrap().last_blackout_epoch,
        Some(10)
    );

    // Recovering(11) -> Healthy(11) at same epoch is allowed
    let t4 = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Healthy,
            epoch: 11,
            updated_at_unix_ms: 310,
        })
        .unwrap();
    assert_eq!(
        t4,
        RegionTransition::Updated {
            region_id: 1,
            previous_state: Some(RegionState::Recovering),
            new_state: RegionState::Healthy,
            epoch: 11,
        }
    );

    // Late stale blackout from epoch 10 rejected
    let err = tracker
        .apply(RegionStatusEvent {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 10,
            updated_at_unix_ms: 315,
        })
        .unwrap_err();
    assert_eq!(
        err,
        BlackoutError::StaleEpoch {
            region_id: 1,
            current_epoch: 11,
            event_epoch: 10,
        }
    );
}

#[test]
fn job_id_region_partition_bijective_ipv6_across_all_valid_splits() {
    assert!(JobIdRegionPartition::new(0).is_none());
    assert!(JobIdRegionPartition::new(16).is_none());

    for region_bits in 1u8..=15 {
        let part = JobIdRegionPartition::new(region_bits).expect("valid split");
        assert_eq!(part.region_bits() + part.local_shard_bits(), 16);

        let test_regions = [0u16, 1, part.max_region_id() / 2, part.max_region_id()];
        let test_shards = [0u16, 1, part.max_local_shard() / 2, part.max_local_shard()];
        let test_seqs = [0u64, 1, 0x0123_4567_89ab_cdef, u64::MAX];

        // Out-of-bounds components rejected
        assert!(part.pack_shard(part.max_region_id() + 1, 0).is_none());
        assert!(part.pack_shard(0, part.max_local_shard() + 1).is_none());

        for &r in &test_regions {
            for &s in &test_shards {
                for &seq in &test_seqs {
                    let job_id = part.encode_job_id(r, s, seq).expect("encode job_id");
                    assert_eq!(part.decode_job_id(job_id), (r, s, seq));
                    assert_eq!(part.home_region_of_job(job_id), r);

                    // Data prefix round-trip
                    let data_ip = derive_data_ipv6(job_id);
                    assert_eq!(extract_job_id_from_data_ipv6(data_ip), Some(job_id));
                    assert_eq!(
                        extract_home_region_from_ipv6(DEFAULT_DATA_PREFIX_48, part, data_ip),
                        Some(r)
                    );
                    assert_eq!(extract_home_region_default_prefixes(part, data_ip), Some(r));

                    // Control prefix round-trip
                    let ctrl_ip = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, job_id);
                    assert_ne!(data_ip, ctrl_ip);
                    assert_eq!(
                        extract_job_id_from_ipv6(DEFAULT_CONTROL_PREFIX_48, ctrl_ip),
                        Some(job_id)
                    );
                    assert_eq!(
                        extract_home_region_from_ipv6(DEFAULT_CONTROL_PREFIX_48, part, ctrl_ip),
                        Some(r)
                    );
                    assert_eq!(extract_home_region_default_prefixes(part, ctrl_ip), Some(r));

                    // Cross-prefix isolation
                    assert!(extract_job_id_from_data_ipv6(ctrl_ip).is_none());
                    assert!(extract_job_id_from_ipv6(DEFAULT_CONTROL_PREFIX_48, data_ip).is_none());
                }
            }
        }
    }
}

#[test]
fn drain_blackout_region_in_allocator_excludes_blacked_out_region_ips() {
    let mut alloc = PortBlockAllocator::new(PoolConfig {
        port_start: 1024,
        port_end: 1024 + 64 * 2,
        block_size: 64,
        quarantine_ms: 5_000,
    })
    .unwrap();
    let ip_r1 = Ipv4Addr::new(198, 51, 100, 1);
    let ip_r2 = Ipv4Addr::new(203, 0, 113, 2);
    alloc.register_address(PoolId::Shared, ip_r1, 1).unwrap();
    alloc.register_address(PoolId::Shared, ip_r2, 2).unwrap();

    let statuses = drain_blackout_region_in_allocator(
        &mut alloc,
        RegionStatusEvent {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 10,
            updated_at_unix_ms: 1_000,
        },
    );
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].public_ip, ip_r1);
    assert!(statuses[0].draining);

    // New allocations must only pick Region 2's healthy IP.
    let b1 = alloc
        .allocate_block(PoolId::Shared, JobId::new(2, 1), 1_001)
        .unwrap();
    let b2 = alloc
        .allocate_block(PoolId::Shared, JobId::new(2, 2), 1_002)
        .unwrap();
    assert_eq!(b1.public_ip, ip_r2);
    assert_eq!(b2.public_ip, ip_r2);
    assert!(
        alloc
            .allocate_block(PoolId::Shared, JobId::new(2, 3), 1_003)
            .is_err()
    );
}

#[test]
fn drain_blackout_region_in_group_handles_empty_non_blackout_and_partial_groups() {
    let id: NodeId = 1;
    let bound = ReplicatedPortBlockGroup::bind_ephemeral().expect("bind raft ephemeral");
    let cluster_cfg = ClusterConfig::voters_only(vec![(id, bound.addr)]);
    let raft_cfg = RaftConfig::new(id, cluster_cfg, WalDurability::InMemory, None);
    let pool_cfg = PoolConfig {
        port_start: 1024,
        port_end: 1024 + 64 * 2,
        block_size: 64,
        quarantine_ms: 5_000,
    };
    let group = ReplicatedPortBlockGroup::spawn(pool_cfg, raft_cfg, Some(bound))
        .expect("spawn ReplicatedPortBlockGroup");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !group.is_leader() {
        assert!(Instant::now() < deadline, "raft leader election timed out");
        thread::sleep(Duration::from_millis(5));
    }

    let mut req_seq = 1u64;
    let mut next_req = || {
        let r: RequestId = u128::from(req_seq).to_be_bytes();
        req_seq += 1;
        r
    };

    // 1. Empty group returns empty drain list.
    let empty = drain_blackout_region_in_group(
        &group,
        RegionStatusEvent {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 1,
            updated_at_unix_ms: 100,
        },
        100,
        &mut next_req,
    )
    .unwrap();
    assert!(empty.is_empty());

    // Register IPs in regions 1 and 2.
    let ip_r1 = Ipv4Addr::new(198, 51, 100, 10);
    let ip_r2 = Ipv4Addr::new(203, 0, 113, 20);
    group
        .register_address(next_req(), PoolId::Shared, ip_r1, 1)
        .unwrap();
    group
        .register_address(next_req(), PoolId::Shared, ip_r2, 2)
        .unwrap();

    // 2. Non-blackout event (Healthy/Degraded) returns empty without draining anything.
    let non_blackout = drain_blackout_region_in_group(
        &group,
        RegionStatusEvent {
            region_id: 1,
            state: RegionState::Degraded,
            epoch: 2,
            updated_at_unix_ms: 200,
        },
        200,
        &mut next_req,
    )
    .unwrap();
    assert!(non_blackout.is_empty());

    // 3. Partial group: blackout on region 1 drains only ip_r1; region 2 remains allocatable.
    let drained = drain_blackout_region_in_group(
        &group,
        RegionStatusEvent {
            region_id: 1,
            state: RegionState::Blackout,
            epoch: 3,
            updated_at_unix_ms: 300,
        },
        300,
        &mut next_req,
    )
    .unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].public_ip, ip_r1);
    assert!(drained[0].draining);

    // Region 3 (not present) returns empty.
    let absent = drain_blackout_region_in_group(
        &group,
        RegionStatusEvent {
            region_id: 3,
            state: RegionState::Blackout,
            epoch: 4,
            updated_at_unix_ms: 400,
        },
        400,
        &mut next_req,
    )
    .unwrap();
    assert!(absent.is_empty());

    group.shutdown();
}
