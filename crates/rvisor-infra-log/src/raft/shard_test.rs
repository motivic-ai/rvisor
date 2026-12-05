use super::*;
use rvisor_protocol::{
    AffinityHint, BlobTag, CreateFlags, CreateMode, ExitReason, JobKind, JobTier, PreemptionOutcome,
};

fn make_req(shard: ShardId, seq: u64) -> JobCreateRequest {
    let mut request_id = [0u8; 16];
    request_id[0..2].copy_from_slice(&shard.to_le_bytes());
    request_id[2..10].copy_from_slice(&seq.to_le_bytes());
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag(0),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 1,
        request_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0u8; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 1_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

#[test]
fn shard_sm_preserves_control_ports_rejects_wrong_shard_and_validates_move_commit() {
    let mut sm = ShardStateMachine::new(7);
    let create_cmd = ShardCommand::CreateBatch {
        now_unix_ms: 1000,
        requests: vec![make_req(7, 1)],
    }
    .encode()
    .unwrap();
    let resp = sm.apply(1, LeaderTerm(1), &create_cmd);
    let outcome = decode_create_batch_reply(1, LeaderTerm(1), &resp).unwrap();
    assert_eq!(outcome.created_count, 1);

    let job = JobId::new(7, 1);
    let place_cmd = ShardCommand::Placement(PlacementRecord::assigned(
        job,
        10,
        Attempt(1),
        PlacementEpoch(1),
        42,
        100,
        1_000,
    ))
    .encode()
    .unwrap();
    decode_placement_reply(&sm.apply(2, LeaderTerm(1), &place_cmd)).unwrap();

    // MoveCommit without an open MoveIntent MUST fail with NoOpenMoveIntent.
    let bad_commit = ShardCommand::MoveCommit {
        job_id: job,
        target_worker_id: 20,
        attempt: Attempt(2),
        epoch: PlacementEpoch(2),
        egress_block: 200,
        control_port: 9090,
    }
    .encode()
    .unwrap();
    let err = decode_placement_reply(&sm.apply(3, LeaderTerm(1), &bad_commit))
        .expect_err("move_commit without open intent must fail");
    assert!(
        matches!(err, RaftError::StateMachine(ref s) if s.contains("no open move intent")),
        "unexpected error: {err:?}"
    );
    assert_eq!(sm.control_port(job), None);

    // Open MoveIntent -> leader takeover Noop in term 2 MUST abort open MoveIntent!
    let begin_cmd = ShardCommand::MoveBegin {
        job_id: job,
        source_worker_id: 10,
        target_worker_id: 20,
        attempt: Attempt(2),
        epoch: PlacementEpoch(2),
    }
    .encode()
    .unwrap();
    decode_placement_reply(&sm.apply(4, LeaderTerm(1), &begin_cmd)).unwrap();
    assert!(sm.shard_log().open_move_intent(job).is_some());

    sm.on_leader_noop(LeaderTerm(2));
    assert_eq!(sm.shard_log().leader_term(), LeaderTerm(2));
    assert!(
        sm.shard_log().open_move_intent(job).is_none(),
        "on_leader_noop must abort stale open MoveIntent on leader takeover"
    );

    // Now begin & commit move cleanly in term 2 -> control_port must survive snapshot!
    let begin2 = ShardCommand::MoveBegin {
        job_id: job,
        source_worker_id: 10,
        target_worker_id: 30,
        attempt: Attempt(3),
        epoch: PlacementEpoch(3),
    }
    .encode()
    .unwrap();
    decode_placement_reply(&sm.apply(5, LeaderTerm(2), &begin2)).unwrap();

    let commit2 = ShardCommand::MoveCommit {
        job_id: job,
        target_worker_id: 30,
        attempt: Attempt(3),
        epoch: PlacementEpoch(3),
        egress_block: 300,
        control_port: 8443,
    }
    .encode()
    .unwrap();
    decode_placement_reply(&sm.apply(6, LeaderTerm(2), &commit2)).unwrap();
    assert_eq!(sm.control_port(job), Some(8443));

    let snap = sm.encode_snapshot().expect("encode snap");

    // Restoring into same shard preserves control_ports.
    let mut sm_same = ShardStateMachine::new(7);
    sm_same.restore_snapshot(&snap).expect("restore same shard");
    assert_eq!(sm_same.control_port(job), Some(8443));
    assert_eq!(sm_same.shard_log().placement(job).unwrap().worker_id, 30);

    // Restoring into a DIFFERENT shard MUST fail with shard_id mismatch.
    let mut sm_other = ShardStateMachine::new(9);
    let mismatch = sm_other
        .restore_snapshot(&snap)
        .expect_err("must reject wrong shard_id");
    assert!(mismatch.contains("shard_id mismatch"), "got: {mismatch}");

    // Overflowing create batch count must return error without panicking.
    let mut bad_create = vec![CMD_CREATE_BATCH];
    bad_create.extend_from_slice(&1000u64.to_le_bytes());
    bad_create.extend_from_slice(&u32::MAX.to_le_bytes());
    let resp = sm.apply(7, LeaderTerm(2), &bad_create);
    assert!(decode_create_batch_reply(7, LeaderTerm(2), &resp).is_err());
}

#[test]
fn shard_sm_replicates_manifest_owners_through_apply_and_snapshot() {
    let mut sm = ShardStateMachine::new(7);
    let create = ShardCommand::CreateBatch {
        now_unix_ms: 1000,
        requests: vec![make_req(7, 1)],
    }
    .encode()
    .unwrap();
    sm.apply(1, LeaderTerm(1), &create);

    let owner = |seq| {
        ShardCommand::ManifestOwner {
            job_id: JobId::new(7, seq),
            manifest: [0xA1; 32],
            capture_incarnation: 1,
        }
        .encode()
        .unwrap()
    };
    check_ok_reply(&sm.apply(2, LeaderTerm(1), &owner(1))).unwrap();
    assert!(check_ok_reply(&sm.apply(3, LeaderTerm(1), &owner(2))).is_err());
    assert!(check_ok_reply(&sm.apply(4, LeaderTerm(1), &owner(1)[..20])).is_err());
    assert!(sm.shard_log().manifest_owned(1, &[0xA1; 32]));
    assert!(!sm.shard_log().manifest_owned(2, &[0xA1; 32]));

    let job = JobId::new(7, 1);
    let term = LeaderTerm(1);
    let old_owner = owner(1);
    let reply = sm.apply(5, term, &old_owner[..old_owner.len() - 8]);
    assert!(
        check_ok_reply(&reply)
            .unwrap_err()
            .to_string()
            .contains("invalid manifest owner command length")
    );

    sm.log
        .append_placement(
            term,
            PlacementRecord::assigned(job, 10, Attempt(1), PlacementEpoch(1), 0, 0, 1000),
        )
        .unwrap();
    sm.log
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 2000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    let resume = JobCreateRequest {
        job_id: job,
        blob_tag: BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        manifest_digest: [0xA1; 32],
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        ..make_req(7, 2)
    };
    sm.log.append_create(term, resume, 2001).unwrap();

    let capture = |manifest, capture_incarnation| {
        ShardCommand::ManifestOwner {
            job_id: job,
            manifest,
            capture_incarnation,
        }
        .encode()
        .unwrap()
    };
    let late = [0xAF; 32];
    check_ok_reply(&sm.apply(6, term, &capture(late, 1))).unwrap();
    let mut follower = ShardStateMachine::new(7);
    follower
        .restore_snapshot(&sm.encode_snapshot().unwrap())
        .unwrap();
    for replica in [&sm, &follower] {
        let log = replica.shard_log();
        assert!(log.manifest_owned(1, &[0xA1; 32]));
        assert!(!log.manifest_owned(2, &[0xA1; 32]));
        assert!(log.manifest_owned(1, &late));
        let entry = log.job(job).unwrap();
        assert_eq!(
            (
                entry.incarnation,
                entry.last_snapshot,
                entry.last_snapshot_incarnation
            ),
            (2, Some([0xA1; 32]), 1)
        );
    }
    let current = [0xB2; 32];
    check_ok_reply(&follower.apply(7, term, &capture(current, 2))).unwrap();
    check_ok_reply(&follower.apply(8, term, &capture([0xCE; 32], 1))).unwrap();
    let entry = follower.shard_log().job(job).unwrap();
    assert_eq!(
        (entry.last_snapshot, entry.last_snapshot_incarnation),
        (Some(current), 2)
    );
    assert!(follower.shard_log().manifest_owned(1, &[0xCE; 32]));
}

#[test]
fn shard_sm_create_that_claims_its_manifest_owns_it_as_the_batch_is_applied() {
    let manifest = [0xB1; 32];
    let claim = JobCreateRequest {
        blob_tag: BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        manifest_digest: manifest,
        flags: make_req(7, 2).flags.with_claims_manifest(true),
        ..make_req(7, 2)
    };
    let batch = ShardCommand::CreateBatch {
        now_unix_ms: 1000,
        requests: vec![make_req(7, 1), claim],
    }
    .encode()
    .unwrap();
    let apply = |sm: &mut ShardStateMachine, index| {
        let reply = sm.apply(index, LeaderTerm(1), &batch);
        let made = decode_create_batch_reply(index, LeaderTerm(1), &reply).unwrap();
        (
            made.created_count,
            made.deduplicated_count,
            made.error_count,
        )
    };

    let mut sm = ShardStateMachine::new(7);
    assert_eq!(apply(&mut sm, 1), (2, 0, 0));
    assert!(sm.shard_log().manifest_owned(1, &manifest));
    let other = sm.shard_log().job(JobId::new(7, 1)).unwrap();
    assert_eq!(other.last_snapshot, None);

    let mut follower = ShardStateMachine::new(7);
    follower
        .restore_snapshot(&sm.encode_snapshot().unwrap())
        .unwrap();
    assert!(follower.shard_log().manifest_owned(1, &manifest));

    // The tenant deletes it; the batch again is two deduplicated creates and claims nothing.
    let remove = ShardCommand::RemoveManifestOwner {
        tenant_id: 1,
        manifest,
    }
    .encode()
    .unwrap();
    sm.apply(2, LeaderTerm(1), &remove);
    assert!(!sm.shard_log().manifest_owned(1, &manifest));
    assert_eq!(apply(&mut sm, 3), (0, 2, 0));
    assert!(!sm.shard_log().manifest_owned(1, &manifest));
}

#[test]
fn shard_sm_snapshot_uses_rvsl_magic_and_rejects_legacy_versions_and_tags() {
    let mut sm = ShardStateMachine::new(7);
    let create = ShardCommand::CreateBatch {
        now_unix_ms: 1000,
        requests: vec![make_req(7, 1)],
    }
    .encode()
    .unwrap();
    sm.apply(1, LeaderTerm(1), &create);

    // Legacy CMD_SET_SM_VERSION tag (9) is rejected as unknown.
    let legacy_set_ver = [9u8, 2, 0];
    let err = check_ok_reply(&sm.apply(2, LeaderTerm(1), &legacy_set_ver))
        .expect_err("legacy tag 9 must be rejected");
    assert!(
        matches!(err, RaftError::StateMachine(ref m) if m.contains("unknown shard command tag: 9")),
        "unexpected error: {err:?}"
    );

    let snap = sm.encode_snapshot().unwrap();
    assert_eq!(&snap[0..4], b"RVSL");
    assert_eq!(&snap[6..8], &CURRENT_SHARD_SM_VERSION.to_le_bytes());

    // Old colliding magic "RVSM" is rejected.
    let mut bad_magic = snap.clone();
    bad_magic[0..4].copy_from_slice(b"RVSM");
    let mut target = ShardStateMachine::new(7);
    assert!(
        target
            .restore_snapshot(&bad_magic)
            .unwrap_err()
            .contains("invalid shard state machine snapshot magic")
    );

    // Any snap_sm_version other than CURRENT_SHARD_SM_VERSION (0, 1, 3) is rejected.
    for bad_ver in [0u16, 1u16, CURRENT_SHARD_SM_VERSION + 1] {
        let mut bad_snap = snap.clone();
        bad_snap[6..8].copy_from_slice(&bad_ver.to_le_bytes());
        let err = target
            .restore_snapshot(&bad_snap)
            .expect_err("unsupported sm version must be refused");
        assert!(
            err.contains("unsupported shard state machine version in snapshot"),
            "bad_ver={bad_ver} err={err}"
        );
    }
}

#[test]
fn apply_exit_with_result_stale_duplicate_encoding_bounds_and_snapshot_restore() {
    let tag = rvisor_protocol::BlobTag::new(
        rvisor_protocol::HashAlgorithm::Sha256Leaf,
        rvisor_protocol::BlobClass::Index,
    );
    let r_stale = BlobId::new(tag, [0x90; 32]);
    let r1 = BlobId::new(tag, [0x91; 32]);
    let r2 = BlobId::new(tag, [0x92; 32]);

    let mut build_req = make_req(7, 1);
    build_req.kind = rvisor_protocol::JobKind::ImageBuild;
    let create_cmd = ShardCommand::CreateBatch {
        now_unix_ms: 1_000,
        requests: vec![build_req],
    }
    .encode()
    .unwrap();

    let mut sm = ShardStateMachine::new(7);
    sm.apply(1, LeaderTerm(1), &create_cmd);
    let job_id = JobId::new(7, 1);

    let place_cmd = ShardCommand::Placement(PlacementRecord::assigned(
        job_id,
        10,
        Attempt(2),
        PlacementEpoch(2),
        1,
        100,
        1_000,
    ))
    .encode()
    .unwrap();
    check_ok_reply(&sm.apply(2, LeaderTerm(1), &place_cmd)).unwrap();

    let exit_rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 10,
        epoch: PlacementEpoch(2),
        attempt: Attempt(2),
        exit_code: 0,
        reason: ExitReason::Exited,
        exited_at_unix_ms: 2_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };

    // Strict Raft CMD_EXIT wire lengths: 1 + 64 + 1 for None, 1 + 64 + 1 + 33 for Some.
    let none_cmd = ShardCommand::Exit {
        record: exit_rec,
        result: None,
    }
    .encode()
    .unwrap();
    assert_eq!(none_cmd.len(), 1 + ExitRecord::WIRE_LEN + 1);
    let some_cmd = ShardCommand::Exit {
        record: exit_rec,
        result: Some(r1),
    }
    .encode()
    .unwrap();
    assert_eq!(
        some_cmd.len(),
        1 + ExitRecord::WIRE_LEN + 1 + BlobId::WIRE_LEN
    );

    // Truncated, over-long, and invalid-presence CMD_EXIT payloads are refused.
    assert!(
        decode_exit_reply(&sm.apply(3, LeaderTerm(1), &none_cmd[..none_cmd.len() - 1])).is_err()
    );
    let mut overlong_none = none_cmd.clone();
    overlong_none.push(0);
    assert!(decode_exit_reply(&sm.apply(4, LeaderTerm(1), &overlong_none)).is_err());
    let mut bad_presence = none_cmd.clone();
    *bad_presence.last_mut().unwrap() = 2;
    assert!(decode_exit_reply(&sm.apply(5, LeaderTerm(1), &bad_presence)).is_err());
    assert!(
        decode_exit_reply(&sm.apply(6, LeaderTerm(1), &some_cmd[..1 + ExitRecord::WIRE_LEN + 1]))
            .is_err()
    );
    assert!(
        decode_exit_reply(&sm.apply(7, LeaderTerm(1), &some_cmd[..some_cmd.len() - 1])).is_err()
    );
    let mut overlong_some = some_cmd.clone();
    overlong_some.push(0);
    assert!(decode_exit_reply(&sm.apply(8, LeaderTerm(1), &overlong_some)).is_err());
    assert_eq!(sm.log.job(job_id).unwrap().result, None);

    // Stale exit carrying a result is rejected and leaves no result.
    let stale_cmd = ShardCommand::Exit {
        record: ExitRecord {
            worker_id: 9,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            ..exit_rec
        },
        result: Some(r_stale),
    }
    .encode()
    .unwrap();
    assert!(decode_exit_reply(&sm.apply(9, LeaderTerm(1), &stale_cmd)).is_err());
    assert_eq!(sm.log.job(job_id).unwrap().result, None);

    // Current placement exit records r1; duplicate exit with r2 keeps r1.
    assert!(matches!(
        decode_exit_reply(&sm.apply(10, LeaderTerm(1), &some_cmd)).unwrap(),
        ExitOutcome::Recorded { .. }
    ));
    assert_eq!(sm.log.job(job_id).unwrap().result, Some(r1));

    let dup_cmd = ShardCommand::Exit {
        record: exit_rec,
        result: Some(r2),
    }
    .encode()
    .unwrap();
    assert!(matches!(
        decode_exit_reply(&sm.apply(11, LeaderTerm(1), &dup_cmd)).unwrap(),
        ExitOutcome::Deduplicated { .. }
    ));
    assert_eq!(sm.log.job(job_id).unwrap().result, Some(r1));

    let snap = sm.encode_snapshot().unwrap();
    let mut restored = ShardStateMachine::new(7);
    restored.restore_snapshot(&snap).unwrap();
    assert_eq!(restored.log.job(job_id).unwrap().result, Some(r1));
}

#[test]
fn shard_sm_snapshot_rejects_v1_and_round_trips_full_v2_create_fields() {
    use rvisor_protocol::MESH_ID_BIT;

    let mut req = make_req(7, 1);
    req.environment_id = 55;
    req.mesh_ids = [
        MESH_ID_BIT | 0x10,
        MESH_ID_BIT | 0x20,
        MESH_ID_BIT | 0x30,
        MESH_ID_BIT | 0x40,
    ];
    req.attribution_id = [0x9E; 16];

    let mut sm = ShardStateMachine::new(7);
    let cmd = ShardCommand::CreateBatch {
        now_unix_ms: 1_000,
        requests: vec![req],
    }
    .encode()
    .unwrap();
    let reply = sm.apply(1, LeaderTerm(1), &cmd);
    let out = decode_create_batch_reply(1, LeaderTerm(1), &reply).unwrap();
    assert_eq!(out.created_count, 1);

    let snap = sm.encode_snapshot().unwrap();
    assert_eq!(
        u16::from_le_bytes(snap[4..6].try_into().unwrap()),
        SHARD_SM_SNAP_VERSION
    );
    assert_eq!(SHARD_SM_SNAP_VERSION, 2);

    let mut old_snap = snap.clone();
    old_snap[4..6].copy_from_slice(&1u16.to_le_bytes());
    let mut target = ShardStateMachine::new(7);
    let err = target
        .restore_snapshot(&old_snap)
        .expect_err("v1 RVSL snapshot must be refused");
    assert!(
        err.contains("unsupported shard state machine snapshot version: 1"),
        "unexpected error: {err}"
    );

    let mut restored = ShardStateMachine::new(7);
    restored.restore_snapshot(&snap).unwrap();
    assert_eq!(
        restored
            .shard_log()
            .job(JobId::new(7, 1))
            .unwrap()
            .create_request,
        req
    );
}

#[test]
fn record_snapshot_vivid_view_replicates_and_survives_raft_snapshot() {
    let mut sm = ShardStateMachine::new(7);
    let m1 = [0xC1; 32];
    let m2 = [0xD2; 32];
    let v1 = crate::log::VividSnapshotView {
        cpu_tag: Some("amd-epyc-genoa".to_owned()),
        machine_view_digest: [0x33; 32],
    };
    let v2 = crate::log::VividSnapshotView {
        cpu_tag: None,
        machine_view_digest: [0x44; 32],
    };

    let cmd1 = ShardCommand::RecordSnapshotVividView {
        manifest: m1,
        cpu_tag: v1.cpu_tag.clone(),
        machine_view_digest: v1.machine_view_digest,
    }
    .encode()
    .unwrap();
    let cmd2 = ShardCommand::RecordSnapshotVividView {
        manifest: m2,
        cpu_tag: v2.cpu_tag.clone(),
        machine_view_digest: v2.machine_view_digest,
    }
    .encode()
    .unwrap();

    check_ok_reply(&sm.apply(1, LeaderTerm(1), &cmd1)).unwrap();
    check_ok_reply(&sm.apply(2, LeaderTerm(1), &cmd2)).unwrap();
    assert_eq!(sm.shard_log().snapshot_vivid_view(&m1), Some(&v1));
    assert_eq!(sm.shard_log().snapshot_vivid_view(&m2), Some(&v2));

    let snap = sm.encode_snapshot().unwrap();
    let mut follower = ShardStateMachine::new(7);
    follower.restore_snapshot(&snap).unwrap();
    assert_eq!(follower.shard_log().snapshot_vivid_view(&m1), Some(&v1));
    assert_eq!(follower.shard_log().snapshot_vivid_view(&m2), Some(&v2));
}
