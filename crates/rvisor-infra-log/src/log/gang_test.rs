use rvisor_protocol::{
    AffinityHint, Attempt, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord, GpuKind,
    GroupFateSharing, HashAlgorithm, JobCreateRequest, JobGroupSpec, JobId, JobKind, JobRuntime,
    JobTier, LeaderTerm, PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

use super::*;
use crate::SharedShardLog;

fn create_req(req_byte: u8) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, rvisor_protocol::BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
        shape_class: 1,
        tenant_id: 7,
        request_id: [req_byte; 16],
        manifest_digest: [0x11; 32],
        spec_digest: [0u8; 32],
        cpu_millis: 1000,
        memory_mib: 1024,
        deadline_unix_ms: 10_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 0,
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

fn create_jobs(log: &mut ShardLog, count: u8) -> Vec<JobId> {
    (1..=count)
        .map(|i| {
            log.append_create(LeaderTerm(1), create_req(i), 1_000)
                .unwrap()
                .job_id
        })
        .collect()
}

fn assigned(job_id: JobId, worker_id: u64) -> PlacementRecord {
    PlacementRecord::assigned(
        job_id,
        worker_id,
        Attempt(1),
        PlacementEpoch(1),
        10,
        20,
        2_000,
    )
}

#[test]
fn gang_placement_commits_all_members_atomically() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut log = ShardLog::open(dir.path(), 0, LeaderTerm(1)).unwrap();
    let jobs = create_jobs(&mut log, 4);

    let placements: Vec<PlacementRecord> = jobs
        .iter()
        .enumerate()
        .map(|(i, &job_id)| assigned(job_id, 100 + i as u64))
        .collect();
    let outcomes = log
        .append_gang_placement(LeaderTerm(1), 55, &placements)
        .expect("all 4 pending jobs place atomically");
    assert_eq!(outcomes.len(), 4);
    for (i, &job_id) in jobs.iter().enumerate() {
        let p = log.placement(job_id).expect("placed");
        assert_eq!(p.worker_id, 100 + i as u64);
        assert_eq!(log.job(job_id).unwrap().state, JobState::Placed);
    }

    // Reopen from durable WAL and verify all 4 placements survived.
    drop(log);
    let recovered = ShardLog::open(dir.path(), 0, LeaderTerm(1)).unwrap();
    for (i, &job_id) in jobs.iter().enumerate() {
        assert_eq!(
            recovered.placement(job_id).unwrap().worker_id,
            100 + i as u64
        );
    }
}

#[test]
fn gang_placement_rolls_back_all_when_one_member_is_exited_or_already_placed() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(1));
    let jobs = create_jobs(&mut log, 4);
    let initial_index = log.log_index();

    // Place and then exit job[2] (simulating a cancelled/failed member before gang commit).
    log.append_placement(LeaderTerm(1), assigned(jobs[2], 999))
        .unwrap();
    log.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: jobs[2],
            reason: ExitReason::Killed,
            worker_id: 999,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 137,
            exited_at_unix_ms: 2_500,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
    let index_before_gang = log.log_index();
    assert!(index_before_gang > initial_index);

    let placements: Vec<PlacementRecord> = jobs
        .iter()
        .enumerate()
        .map(|(i, &job_id)| assigned(job_id, 100 + i as u64))
        .collect();
    let err = log
        .append_gang_placement(LeaderTerm(1), 77, &placements)
        .unwrap_err();
    assert!(matches!(err, LogError::JobNotLive(id) if id == jobs[2]));
    assert_eq!(log.log_index(), index_before_gang);

    // Zero partial placements on jobs[0], jobs[1], jobs[3].
    for &idx in &[0usize, 1, 3] {
        assert!(log.placement(jobs[idx]).is_none());
        assert_eq!(log.job(jobs[idx]).unwrap().state, JobState::Pending);
    }

    // Duplicate job_id in batch also rejects with zero mutations.
    let dup = vec![assigned(jobs[0], 100), assigned(jobs[0], 101)];
    assert!(matches!(
        log.append_gang_placement(LeaderTerm(1), 77, &dup),
        Err(LogError::GangPlacementRejected { group_id: 77, .. })
    ));
    assert!(log.placement(jobs[0]).is_none());

    // Empty batch also rejects cleanly.
    assert!(matches!(
        log.append_gang_placement(LeaderTerm(1), 77, &[]),
        Err(LogError::GangPlacementRejected { group_id: 77, .. })
    ));
}

#[test]
fn group_registration_and_fate_sharing_peer_detection() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(1));
    let jobs = create_jobs(&mut log, 3);

    let mut spec = JobGroupSpec::new(10, "train-4gpu", 7, 3);
    spec.fate_sharing = GroupFateSharing::TerminateGroup;
    log.register_group(spec.clone(), jobs.clone()).unwrap();

    for (rank, &job_id) in jobs.iter().enumerate() {
        assert_eq!(log.group_of_job(job_id), Some((10, rank as u16)));
    }
    let state = log.group_members(10).unwrap();
    assert_eq!(state.spec, spec);
    assert_eq!(state.members.len(), 3);
    assert!(state.members.iter().all(|m| m.state == JobState::Pending));

    // Place all 3 via gang placement.
    let placements: Vec<PlacementRecord> = jobs
        .iter()
        .enumerate()
        .map(|(i, &job_id)| assigned(job_id, 200 + i as u64))
        .collect();
    log.append_gang_placement(LeaderTerm(1), 10, &placements)
        .unwrap();

    // Normal exit (0) does NOT trigger fate-sharing.
    assert_eq!(log.peers_to_act_on_exit(jobs[0], ExitReason::Exited), None);

    // Failure on rank 0 triggers TerminateGroup for surviving peers [rank 1, rank 2].
    let (policy, peers) = log
        .peers_to_act_on_exit(jobs[0], ExitReason::Failed)
        .expect("failure triggers terminate_group");
    assert_eq!(policy, GroupFateSharing::TerminateGroup);
    assert_eq!(peers, vec![jobs[1], jobs[2]]);

    // Moved does not trigger TerminateGroup.
    assert_eq!(log.peers_to_act_on_exit(jobs[0], ExitReason::Moved), None);
}

#[test]
fn shared_shard_log_gang_placement_and_checkpoint_restart_fate() {
    let dir = tempfile::TempDir::new().unwrap();
    let shard = ShardLog::open(dir.path(), 0, LeaderTerm(1)).unwrap();
    let shared = SharedShardLog::new(shard);

    let j0 = shared
        .append_create(Some(LeaderTerm(1)), create_req(1), 1_000)
        .unwrap()
        .job_id;
    let j1 = shared
        .append_create(Some(LeaderTerm(1)), create_req(2), 1_000)
        .unwrap()
        .job_id;

    let mut spec = JobGroupSpec::new(22, "ckpt-group", 7, 2);
    spec.fate_sharing = GroupFateSharing::CheckpointRestart;
    shared.register_group(spec, vec![j0, j1]).unwrap();

    let outcomes = shared
        .append_gang_placement(LeaderTerm(1), 22, &[assigned(j0, 11), assigned(j1, 12)])
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(shared.placement(j0).unwrap().worker_id, 11);
    assert_eq!(shared.placement(j1).unwrap().worker_id, 12);

    // Preemption / stop (`ExitReason::Moved`) triggers CheckpointRestart for surviving peer j1.
    let (policy, peers) = shared
        .peers_to_act_on_exit(j0, ExitReason::Moved)
        .expect("moved triggers checkpoint_restart");
    assert_eq!(policy, GroupFateSharing::CheckpointRestart);
    assert_eq!(peers, vec![j1]);
}

#[test]
fn job_group_persists_across_wal_replay_and_snapshot_compaction() {
    let dir = tempfile::TempDir::new().unwrap();
    let term = LeaderTerm(1);
    let (j0, j1) = {
        let mut log = ShardLog::open(dir.path(), 0, term).unwrap();
        let j0 = log
            .append_create(term, create_req(10), 1_000)
            .unwrap()
            .job_id;
        let j1 = log
            .append_create(term, create_req(11), 1_000)
            .unwrap()
            .job_id;
        let spec = JobGroupSpec::new(77, "durable-gang", 9, 2);
        log.register_group_at(spec, vec![j0, j1], 1_234).unwrap();
        assert_eq!(log.list_groups(Some(9)).len(), 1);
        assert_eq!(log.list_groups(Some(10)).len(), 0);
        (j0, j1)
    };

    // Reopen from WAL only (before compaction): group must survive.
    let mut reopened = ShardLog::open(dir.path(), 0, term).unwrap();
    let state = reopened
        .group_members(77)
        .expect("group recovered from WAL");
    assert_eq!(state.spec.name, "durable-gang");
    assert_eq!(state.member_job_ids, vec![j0, j1]);
    assert_eq!(state.created_unix_ms, 1_234);
    assert_eq!(reopened.group_of_job(j0), Some((77, 0)));
    assert_eq!(reopened.group_of_job(j1), Some((77, 1)));

    // Compact into snapshot.bin and reopen: group must survive snapshot restore.
    reopened.compact(2_000).unwrap();
    drop(reopened);
    let mut after_snap = ShardLog::open(dir.path(), 0, term).unwrap();
    let state2 = after_snap
        .group_members(77)
        .expect("group recovered from snapshot");
    assert_eq!(state2.spec.name, "durable-gang");
    assert_eq!(state2.member_job_ids, vec![j0, j1]);
    assert_eq!(state2.created_unix_ms, 1_234);

    // Durably remove the group and verify removal survives restart.
    assert!(after_snap.remove_group(77).unwrap());
    assert!(!after_snap.remove_group(77).unwrap());
    drop(after_snap);
    let after_remove = ShardLog::open(dir.path(), 0, term).unwrap();
    assert!(after_remove.group_members(77).is_none());
    assert!(after_remove.group_of_job(j0).is_none());
    assert!(after_remove.list_groups(None).is_empty());
}

#[test]
fn snapshot_vivid_view_persists_across_wal_replay_and_snapshot_compaction() {
    let dir = tempfile::TempDir::new().unwrap();
    let term = LeaderTerm(1);
    let m_tagged = [0xA1; 32];
    let m_untagged = [0xB2; 32];
    let v_tagged = crate::log::VividSnapshotView {
        cpu_tag: Some("intel-sapphire-rapids".to_owned()),
        machine_view_digest: [0x11; 32],
    };
    let v_untagged = crate::log::VividSnapshotView {
        cpu_tag: None,
        machine_view_digest: [0x22; 32],
    };

    {
        let mut log = ShardLog::open(dir.path(), 0, term).unwrap();
        // Zero manifest digest must be rejected.
        assert!(
            log.record_snapshot_vivid_view([0u8; 32], v_tagged.clone())
                .is_err()
        );
        log.record_snapshot_vivid_view(m_tagged, v_tagged.clone())
            .unwrap();
        log.record_snapshot_vivid_view(m_untagged, v_untagged.clone())
            .unwrap();
        assert_eq!(log.snapshot_vivid_view(&m_tagged), Some(&v_tagged));
        assert_eq!(log.snapshot_vivid_view(&m_untagged), Some(&v_untagged));
    }

    // Reopen from WAL only (before compaction): both Vivid views must survive.
    let mut reopened = ShardLog::open(dir.path(), 0, term).unwrap();
    assert_eq!(reopened.snapshot_vivid_view(&m_tagged), Some(&v_tagged));
    assert_eq!(reopened.snapshot_vivid_view(&m_untagged), Some(&v_untagged));

    // Compact into snapshot.bin (with empty manifest_owners and empty groups) and reopen.
    reopened.compact(2_000).unwrap();
    drop(reopened);
    let after_snap = ShardLog::open(dir.path(), 0, term).unwrap();
    assert_eq!(after_snap.snapshot_vivid_view(&m_tagged), Some(&v_tagged));
    assert_eq!(
        after_snap.snapshot_vivid_view(&m_untagged),
        Some(&v_untagged)
    );
}
