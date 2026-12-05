use std::io;

use rvisor_protocol::{
    GpuClass, GpuSlotClass, HostArch, HostProbe, JoinRequest, LeaderTerm, LeaseTerm, WireError,
};

use crate::error::{MembershipError, RpcErrorCode, RpcErrorInfo};
use crate::types::{
    DepartureReason, GroupId, JoinOutcome, Locality, MembershipEvent, RegionState,
    RegionStatusEvent, RegionStatusRecord, RenewLeaseOutcome, ReplicaEndpoint, ReplicaRole,
    WorkerRecord, WorkerStatus,
};

use super::*;

fn sample_record() -> WorkerRecord {
    WorkerRecord {
        worker_id: 7,
        identity: "i-abc123".into(),
        listen_addr: "10.0.0.7:9100".into(),
        tunnel_addr: "10.0.0.7:45000".into(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x33; 32],
            total_memory_mib: 32_768,
            total_cpu_millis: 8_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: true,
            reclaim_notice_ms: 120_000,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x44; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
        locality: Locality::new("us-east-1", "us-east-1c", "vpc-42"),
        lease_term: LeaseTerm(9),
        lease_renewal_seq: 4,
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0x55; 32],
        telemetry_interval_ms: 5_000,
        status: WorkerStatus::Draining {
            drain_until_ms: 95_000,
        },
    }
}

#[test]
fn roundtrip_all_rvmb_messages() {
    let rec = sample_record();
    let join_req = JoinRequest {
        min_protocol_version: 1,
        max_protocol_version: 1,
        identity: rec.identity.clone(),
        listen_addr: rec.listen_addr.clone(),
        tunnel_addr: rec.tunnel_addr.clone(),
        probe: rec.probe.clone(),
    };
    let gid = GroupId::log_shard(3);
    let reps = vec![ReplicaEndpoint {
        node_id: 1,
        raft_addr: "10.0.0.1:7000".into(),
        client_addr: "10.0.0.1:7001".into(),
        region_id: "us-east-1".into(),
        az_id: "us-east-1a".into(),
        role: ReplicaRole::Voter,
    }];
    let err = RpcErrorInfo {
        code: RpcErrorCode::NotLeader,
        leader_hint: Some(2),
        message: "try node 2".into(),
    };
    let region_rec = RegionStatusRecord {
        region_id: "us-east-1".into(),
        state: RegionState::Blackout,
        epoch: 3,
        updated_at_unix_ms: 1_700_000_000_000,
        reason: "regional blackout detected".into(),
    };
    let region_ev_initial = RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: None,
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 1_700_000_000_000,
        reason: "boot".into(),
    };
    let region_ev_transition = RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: Some(RegionState::Blackout),
        state: RegionState::Recovering,
        epoch: 4,
        updated_at_unix_ms: 1_700_000_010_000,
        reason: "probes green".into(),
    };

    let samples = vec![
        MembershipMessage::Ping,
        MembershipMessage::Pong {
            node_id: 1,
            is_leader: true,
            leader_id: Some(1),
            leader_term: LeaderTerm(4),
            commit_index: 99,
        },
        MembershipMessage::Join {
            request: join_req,
            locality: rec.locality.clone(),
        },
        MembershipMessage::JoinReply {
            outcome: Some(JoinOutcome {
                response: rec.to_join_response(1),
                record: rec.clone(),
                raft_index: 12,
                leader_term: LeaderTerm(2),
            }),
            error: None,
        },
        MembershipMessage::RenewLease {
            worker_id: 7,
            lease_term: LeaseTerm(9),
            draining: true,
            drain_until_ms: 60_000,
        },
        MembershipMessage::RenewLeaseReply {
            outcome: Some(RenewLeaseOutcome {
                worker_id: 7,
                lease_term: LeaseTerm(9),
                lease_renewal_seq: 5,
                lease_duration_ms: 30_000,
                fence_margin_ms: 5_000,
                status: WorkerStatus::Draining {
                    drain_until_ms: 60_000,
                },
                raft_index: 13,
                leader_term: LeaderTerm(2),
            }),
            error: None,
        },
        MembershipMessage::MarkDraining {
            worker_id: 7,
            lease_term: LeaseTerm(9),
            drain_until_ms: 45_000,
        },
        MembershipMessage::MarkDrainingReply {
            record: Some(rec.clone()),
            error: None,
        },
        MembershipMessage::MarkCloudTerminated {
            worker_id: 7,
            expected_lease_term: None,
        },
        MembershipMessage::MarkCloudTerminated {
            worker_id: 7,
            expected_lease_term: Some(LeaseTerm(9)),
        },
        MembershipMessage::MarkCloudTerminatedReply {
            record: None,
            error: Some(err.clone()),
        },
        MembershipMessage::MarkDrainCompleted {
            worker_id: 7,
            lease_term: LeaseTerm(9),
        },
        MembershipMessage::MarkDrainCompletedReply {
            record: Some(rec.clone()),
            error: None,
        },
        MembershipMessage::ListWorkers {
            include_departed: true,
        },
        MembershipMessage::ListWorkersReply {
            workers: vec![rec.clone()],
            error: None,
        },
        MembershipMessage::SubscribeEvents {
            send_initial_workers: false,
        },
        MembershipMessage::SubscribeEventsAck {
            ok: true,
            error: None,
        },
        MembershipMessage::Event(MembershipEvent::WorkerJoined(rec)),
        MembershipMessage::Event(MembershipEvent::WorkerDraining {
            worker_id: 7,
            lease_term: LeaseTerm(9),
            drain_until_ms: 45_000,
        }),
        MembershipMessage::Event(MembershipEvent::WorkerDeparted {
            worker_id: 7,
            lease_term: LeaseTerm(9),
            reason: DepartureReason::CloudTerminated,
        }),
        MembershipMessage::Event(MembershipEvent::GroupReplicasUpdated {
            group_id: gid,
            replicas: reps.clone(),
        }),
        MembershipMessage::Event(MembershipEvent::RegionStatusChanged(region_ev_initial)),
        MembershipMessage::Event(MembershipEvent::RegionStatusChanged(region_ev_transition)),
        MembershipMessage::GetGroupReplicas { group_id: gid },
        MembershipMessage::GetGroupReplicasReply {
            replicas: Some(reps.clone()),
            error: None,
        },
        MembershipMessage::SetGroupReplicas {
            group_id: gid,
            replicas: reps,
        },
        MembershipMessage::SetGroupReplicasReply {
            raft_index: 25,
            error: Some(err.clone()),
        },
        MembershipMessage::UpdateRegionStatus {
            region_id: "us-east-1".into(),
            state: RegionState::Blackout,
            expected_epoch: Some(2),
            updated_at_unix_ms: 1_700_000_000_000,
            reason: "regional blackout detected".into(),
        },
        MembershipMessage::UpdateRegionStatus {
            region_id: "eu-west-1".into(),
            state: RegionState::Healthy,
            expected_epoch: None,
            updated_at_unix_ms: 1_700_000_000_001,
            reason: String::new(),
        },
        MembershipMessage::UpdateRegionStatusReply {
            record: Some(region_rec.clone()),
            error: None,
        },
        MembershipMessage::UpdateRegionStatusReply {
            record: None,
            error: Some(RpcErrorInfo {
                code: RpcErrorCode::RegionEpochConflict,
                leader_hint: None,
                message: "epoch mismatch".into(),
            }),
        },
        MembershipMessage::UpdateRegionStatusReply {
            record: None,
            error: Some(RpcErrorInfo {
                code: RpcErrorCode::InvalidRegionTransition,
                leader_hint: None,
                message: "blackout -> healthy disallowed".into(),
            }),
        },
        MembershipMessage::ListRegionStatuses,
        MembershipMessage::ListRegionStatusesReply {
            regions: vec![region_rec],
            error: None,
        },
        MembershipMessage::ListRegionStatusesReply {
            regions: Vec::new(),
            error: Some(err),
        },
    ];

    for (i, msg) in samples.iter().enumerate() {
        let cid = (i as u64) + 100;
        let mut buf = Vec::new();
        write_membership_frame(&mut buf, cid, msg).unwrap();
        let mut slice = buf.as_slice();
        let (hdr, decoded) = read_membership_frame(&mut slice).unwrap();
        assert_eq!(hdr.correlation_id, cid);
        assert_eq!(decoded, *msg);
        assert!(slice.is_empty());
    }
}

#[test]
fn spoofed_large_headers_never_allocate_and_reject_cleanly() {
    let mut oversized = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];
    oversized[0..4].copy_from_slice(&MEMBERSHIP_FRAME_MAGIC);
    oversized[4..6].copy_from_slice(&MEMBERSHIP_PROTOCOL_VERSION.to_le_bytes());
    oversized[6..8].copy_from_slice(&MembershipMessage::MSG_PING.to_le_bytes());
    oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut r1 = oversized.as_slice();
    assert!(matches!(
        read_membership_frame(&mut r1),
        Err(MembershipError::FrameTooLarge {
            len: u32::MAX,
            max: MAX_MEMBERSHIP_FRAME_PAYLOAD
        })
    ));

    let mut truncated = Vec::new();
    let hdr = MembershipFrameHeader {
        version: MEMBERSHIP_PROTOCOL_VERSION,
        msg_type: MembershipMessage::MSG_PING,
        payload_len: 15 * 1024 * 1024,
        correlation_id: 7,
    };
    truncated.extend_from_slice(&hdr.encode());
    truncated.extend_from_slice(&[0u8; 10]);
    let mut r2 = truncated.as_slice();
    match read_membership_frame(&mut r2) {
        Err(MembershipError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
        other => panic!("expected UnexpectedEof, got {other:?}"),
    }

    let mut bad_magic = oversized;
    bad_magic[0..4].copy_from_slice(b"NOPE");
    bad_magic[8..12].copy_from_slice(&0u32.to_le_bytes());
    let mut r3 = bad_magic.as_slice();
    assert!(matches!(
        read_membership_frame(&mut r3),
        Err(MembershipError::Wire(WireError::InvalidMagic(_)))
    ));

    let manual_hdr = MembershipFrameHeader {
        version: MEMBERSHIP_PROTOCOL_VERSION,
        msg_type: MembershipMessage::MSG_PING,
        payload_len: MAX_MEMBERSHIP_FRAME_PAYLOAD + 1,
        correlation_id: 1,
    };
    let mut empty: &[u8] = &[];
    assert!(matches!(
        read_membership_payload(&mut empty, manual_hdr),
        Err(MembershipError::FrameTooLarge {
            len,
            max: MAX_MEMBERSHIP_FRAME_PAYLOAD
        }) if len == MAX_MEMBERSHIP_FRAME_PAYLOAD + 1
    ));
}

#[test]
fn mark_cloud_terminated_wire_explicit_tag_and_validation() {
    // Legacy 8-byte payload (worker_id only, missing explicit optional lease_term tag) is rejected.
    let legacy_payload = 77u64.to_le_bytes();
    assert!(matches!(
        MembershipMessage::decode_payload(
            MEMBERSHIP_PROTOCOL_VERSION,
            MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
            &legacy_payload,
        ),
        Err(WireError::BufferTooShort { .. })
    ));

    // Encoding expected_lease_term: None emits 9 bytes (8B worker_id + 1B tag 0).
    let frame_none = MembershipMessage::MarkCloudTerminated {
        worker_id: 77,
        expected_lease_term: None,
    }
    .encode_frame(1)
    .unwrap();
    assert_eq!(frame_none.len(), MEMBERSHIP_FRAME_HEADER_LEN + 9);
    assert_eq!(
        MembershipMessage::decode_payload(
            MEMBERSHIP_PROTOCOL_VERSION,
            MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
            &frame_none[MEMBERSHIP_FRAME_HEADER_LEN..],
        )
        .unwrap(),
        MembershipMessage::MarkCloudTerminated {
            worker_id: 77,
            expected_lease_term: None,
        }
    );

    // Fenced payload encodes as 17 bytes (8B worker_id + 1B tag 1 + 8B lease_term).
    let frame_some = MembershipMessage::MarkCloudTerminated {
        worker_id: 77,
        expected_lease_term: Some(LeaseTerm(12)),
    }
    .encode_frame(2)
    .unwrap();
    assert_eq!(frame_some.len(), MEMBERSHIP_FRAME_HEADER_LEN + 17);

    // Invalid tag, truncated term, and extra trailing bytes are rejected cleanly.
    let mut bad_tag = Vec::from(legacy_payload);
    bad_tag.push(9);
    assert!(matches!(
        MembershipMessage::decode_payload(
            MEMBERSHIP_PROTOCOL_VERSION,
            MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
            &bad_tag,
        ),
        Err(WireError::InvalidDiscriminant { .. })
    ));

    let mut truncated = Vec::from(legacy_payload);
    truncated.extend_from_slice(&[1, 0, 0, 0]);
    assert!(matches!(
        MembershipMessage::decode_payload(
            MEMBERSHIP_PROTOCOL_VERSION,
            MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
            &truncated,
        ),
        Err(WireError::BufferTooShort { .. })
    ));

    let mut extra = Vec::from(legacy_payload);
    extra.extend_from_slice(&[0, 0xAA]);
    assert!(matches!(
        MembershipMessage::decode_payload(
            MEMBERSHIP_PROTOCOL_VERSION,
            MembershipMessage::MSG_MARK_CLOUD_TERMINATED,
            &extra,
        ),
        Err(WireError::TrailingBytes(1))
    ));
}

#[test]
fn gpu_classes_wire_roundtrip() {
    let classes = vec![
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 10_240,
                driver_version: "580.105.08".into(),
                mig_profile: "1g.10gb".into(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 4,
        },
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: 81_920,
                driver_version: "580.105.08".into(),
                mig_profile: String::new(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count: 8,
        },
    ];

    let mut rec = sample_record();
    rec.probe.gpu_count = 8;
    rec.probe.gpu_classes = classes;

    let req = JoinRequest {
        min_protocol_version: 1,
        max_protocol_version: 3,
        identity: rec.identity.clone(),
        listen_addr: rec.listen_addr.clone(),
        tunnel_addr: rec.tunnel_addr.clone(),
        probe: rec.probe.clone(),
    };

    let join_msg = MembershipMessage::Join {
        request: req,
        locality: Locality::new("us-east-1", "use1-az1", "vpc-gpu"),
    };
    let frame = join_msg.encode_frame(101).unwrap();
    let mut cursor = std::io::Cursor::new(frame);
    let (hdr, decoded) = read_membership_frame(&mut cursor).unwrap();
    assert_eq!(hdr.correlation_id, 101);
    assert_eq!(decoded, join_msg);

    let cpu_rec = WorkerRecord {
        worker_id: 99,
        ..sample_record()
    };

    let messages = vec![
        MembershipMessage::JoinReply {
            outcome: Some(JoinOutcome {
                response: rec.to_join_response(3),
                record: rec.clone(),
                raft_index: 5,
                leader_term: LeaderTerm(2),
            }),
            error: None,
        },
        MembershipMessage::ListWorkersReply {
            workers: vec![cpu_rec.clone(), rec.clone()],
            error: None,
        },
        MembershipMessage::Event(MembershipEvent::WorkerJoined(rec.clone())),
        MembershipMessage::MarkDrainingReply {
            record: Some(rec.clone()),
            error: None,
        },
        MembershipMessage::MarkCordonedReply {
            record: Some(rec.clone()),
            error: None,
        },
        MembershipMessage::UncordonWorkerReply {
            record: Some(rec.clone()),
            error: None,
        },
        MembershipMessage::MarkDrainCompletedReply {
            record: Some(rec.clone()),
            error: None,
        },
        MembershipMessage::MarkCloudTerminatedReply {
            record: Some(rec),
            error: None,
        },
    ];

    for (i, msg) in messages.into_iter().enumerate() {
        let bytes = msg.encode_frame(200 + i as u64).unwrap();
        let mut cur = std::io::Cursor::new(bytes);
        let (_h, got) = read_membership_frame(&mut cur).unwrap();
        assert_eq!(got, msg);
    }

    // Empty gpu_classes encodes and decodes cleanly with explicit inline 0 count.
    let cpu_event = MembershipMessage::Event(MembershipEvent::WorkerJoined(cpu_rec));
    let cpu_bytes = cpu_event.encode_frame(300).unwrap();
    let mut cur = std::io::Cursor::new(cpu_bytes);
    let (_h, decoded_cpu) = read_membership_frame(&mut cur).unwrap();
    assert_eq!(decoded_cpu, cpu_event);
}

#[test]
fn unsupported_rvmb_versions_are_refused() {
    for bad_ver in [1u16, 2, MEMBERSHIP_PROTOCOL_VERSION + 1] {
        let mut frame = MembershipMessage::Ping.encode_frame(1).unwrap();
        frame[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        let mut cur = std::io::Cursor::new(frame);
        let err =
            read_membership_frame(&mut cur).expect_err("unsupported RVMB version must be refused");
        assert!(
            matches!(err, MembershipError::Wire(WireError::UnsupportedVersion(v)) if v == bad_ver),
            "expected UnsupportedVersion({bad_ver}), got {err:?}"
        );
    }
}
