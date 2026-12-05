#![forbid(unsafe_code)]

//! End-to-end integration tests for Wave 2B `#2901`: `JobGroup` gang scheduling,
//! GPU NUMA/PCIe/NVLink topology-aware placement, atomic `ShardLog`/`SharedShardLog`
//! gang commit & rollback, fate-sharing, and deterministic rendezvous env generation.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rvisor_common::id::{ID_PREFIX_GROUP, format_opaque_id_u64};
use rvisor_infra_log::{JobState, LogError, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{
    GangFateAction, GangMemberReq, GangPlanOutcome, GangPlanRequest, GangRejectReason, GangSolver,
    WorkerHostMeta, WorkerRow, WorkerTable, evaluate_member_exit,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, DEFAULT_GROUP_MASTER_PORT,
    ExitReason, ExitRecord, GpuAffinitySpec, GpuClass, GpuInterconnectTier, GpuKind, GpuSlotClass,
    GpuTopologySummary, GroupFateSharing, GroupLocality, HashAlgorithm, HostArch, JobCreateRequest,
    JobGroupSpec, JobId, JobKind, JobRuntime, JobTier, LeaderTerm, PlacementEpoch, PlacementRecord,
    PreemptionOutcome, RECORD_VERSION, group_member_alias, group_mesh_id, group_rendezvous_env,
};

fn create_request(
    req_byte: u8,
    cpu_millis: u32,
    memory_mib: u32,
    gpu_count: u16,
) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        gpu_count,
        gpu_kind: if gpu_count > 0 {
            GpuKind::new("h100").unwrap()
        } else {
            GpuKind::ANY
        },
        shape_class: 1,
        tenant_id: 7,
        request_id: [req_byte; 16],
        manifest_digest: [0x22; 32],
        spec_digest: [0u8; 32],
        cpu_millis,
        memory_mib,
        deadline_unix_ms: 100_000,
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

fn h100_slot(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 81_920,
            driver_version: "550.90.07".to_owned(),
            mig_profile: String::new(),
        },
        model: "NVIDIA H100 80GB HBM3".to_owned(),
        count,
    }
}

fn fabric_topo(domain_hash: u64) -> GpuTopologySummary {
    GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLinkFabric,
        flags: GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: 8,
        min_nvlink_links_per_gpu: 18,
        fabric_domain_hash: domain_hash,
    }
}

fn pcie_topo() -> GpuTopologySummary {
    GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::Pcie,
        flags: 0,
        numa_node_count: 2,
        nvlink_island_count: 0,
        max_nvlink_island_size: 0,
        min_nvlink_links_per_gpu: 0,
        fabric_domain_hash: 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn add_worker(
    table: &mut WorkerTable,
    worker_id: u64,
    az_id: u32,
    cpu: u32,
    mem: u32,
    gpus: u16,
    topo: GpuTopologySummary,
    exp: Instant,
) {
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    table.upsert(
        WorkerRow {
            worker_id,
            lease_term: 1,
            shape_class: 1,
            region_id: 1,
            az_id,
            vpc_id: 1,
            free_cpu_millis: cpu,
            free_memory_mib: mem,
            total_cpu_millis: cpu,
            total_memory_mib: mem,
            ..Default::default()
        },
        meta,
    );
    if gpus > 0 {
        table.set_worker_gpu_classes(worker_id, gpus, &[h100_slot(gpus)]);
        table.set_worker_gpu_topology(worker_id, topo);
    }
}

#[test]
fn same_host_pod_colocation_succeeds_on_big_worker_and_refuses_split_capacity() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);

    let mut spec = JobGroupSpec::new(100, "pod-colocate", 7, 2);
    spec.locality = GroupLocality::SameHost;
    let members = vec![
        GangMemberReq {
            job_id: JobId::new(0, 1),
            rank: 0,
            cpu_millis: 4_000,
            memory_mib: 8_192,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        },
        GangMemberReq {
            job_id: JobId::new(0, 2),
            rank: 1,
            cpu_millis: 4_000,
            memory_mib: 8_192,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        },
    ];
    let req = GangPlanRequest { spec, members };

    // Only 2 half-sized workers exist -> must refuse atomically!
    let mut split_table = WorkerTable::with_capacity(2);
    add_worker(
        &mut split_table,
        1,
        1,
        4_000,
        8_192,
        0,
        GpuTopologySummary::default(),
        exp,
    );
    add_worker(
        &mut split_table,
        2,
        1,
        4_000,
        8_192,
        0,
        GpuTopologySummary::default(),
        exp,
    );
    assert_eq!(
        GangSolver::plan(&split_table, &req, now),
        GangPlanOutcome::Pending(GangRejectReason::InsufficientSameHostCapacity)
    );

    // Add 1 big worker that fits both members together -> succeeds on worker 3.
    add_worker(
        &mut split_table,
        3,
        1,
        8_000,
        16_384,
        0,
        GpuTopologySummary::default(),
        exp,
    );
    match GangSolver::plan(&split_table, &req, now) {
        GangPlanOutcome::Placed(assignments) => {
            assert_eq!(assignments.len(), 2);
            assert!(assignments.iter().all(|a| a.worker_id == 3));
        }
        other => panic!("expected SameHost placement on worker 3, got {other:?}"),
    }
}

#[test]
fn same_az_nvlink_fabric_4x8_gpu_gang_places_and_refuses_3_node_partial() {
    let dir = tempfile::TempDir::new().unwrap();
    let shard = ShardLog::open(dir.path(), 0, LeaderTerm(1)).unwrap();
    let shared_log = SharedShardLog::new(shard);

    let jobs: Vec<JobId> = (1..=4u8)
        .map(|i| {
            shared_log
                .append_create(
                    Some(LeaderTerm(1)),
                    create_request(i, 16_000, 65_536, 8),
                    1_000,
                )
                .unwrap()
                .job_id
        })
        .collect();

    let mut spec = JobGroupSpec::new(200, "llama-4x8", 7, 4);
    spec.locality = GroupLocality::SameAz;
    spec.anti_affinity_host = true;
    spec.fate_sharing = GroupFateSharing::TerminateGroup;
    spec.gpu_affinity = GpuAffinitySpec {
        min_interconnect: GpuInterconnectTier::NvLinkFabric,
        require_same_az: true,
        require_same_nvlink_fabric: true,
        require_single_nvlink_island: true,
        min_nvlink_links_per_gpu: 18,
    };
    shared_log
        .register_group(spec.clone(), jobs.clone())
        .unwrap();

    let members: Vec<GangMemberReq> = jobs
        .iter()
        .enumerate()
        .map(|(rank, &job_id)| GangMemberReq {
            job_id,
            rank: rank as u16,
            cpu_millis: 16_000,
            memory_mib: 65_536,
            gpu_count: 8,
            gpu_kind: GpuKind::new("h100").unwrap(),
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        })
        .collect();
    let req = GangPlanRequest { spec, members };

    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let mut table = WorkerTable::with_capacity(8);

    // AZ 2 has 4 PCIe workers (wrong interconnect) + 2 fabric-B workers.
    for wid in 1..=4 {
        add_worker(&mut table, wid, 2, 32_000, 131_072, 8, pcie_topo(), exp);
    }
    for wid in 5..=6 {
        add_worker(
            &mut table,
            wid,
            2,
            32_000,
            131_072,
            8,
            fabric_topo(0xBBBB),
            exp,
        );
    }

    // AZ 1 initially has ONLY 3 fabric-A workers -> must refuse atomically with 0 placements in ShardLog!
    for wid in 11..=13 {
        add_worker(
            &mut table,
            wid,
            1,
            32_000,
            131_072,
            8,
            fabric_topo(0xAAAA),
            exp,
        );
    }
    assert_eq!(
        GangSolver::plan(&table, &req, now),
        GangPlanOutcome::Pending(GangRejectReason::InsufficientAzOrFabricClique)
    );
    for &job_id in &jobs {
        assert!(shared_log.placement(job_id).is_none());
    }

    // Add 4th fabric-A worker in AZ 1 -> solver picks the 4-node NVLink fabric clique in AZ 1!
    add_worker(
        &mut table,
        14,
        1,
        32_000,
        131_072,
        8,
        fabric_topo(0xAAAA),
        exp,
    );
    let assignments = match GangSolver::plan(&table, &req, now) {
        GangPlanOutcome::Placed(a) => a,
        other => panic!("expected 4x8 fabric placement in AZ 1, got {other:?}"),
    };
    assert_eq!(assignments.len(), 4);
    let distinct_workers: HashSet<u64> = assignments.iter().map(|a| a.worker_id).collect();
    assert_eq!(distinct_workers, HashSet::from([11, 12, 13, 14]));
    assert!(assignments.iter().all(|a| a.az_id == 1));

    // Commit atomically into SharedShardLog.
    let records: Vec<PlacementRecord> = assignments
        .iter()
        .map(|a| {
            PlacementRecord::assigned(
                a.job_id,
                a.worker_id,
                Attempt(1),
                PlacementEpoch(1),
                group_mesh_id(200),
                0,
                2_000,
            )
        })
        .collect();
    let committed = shared_log
        .append_gang_placement(LeaderTerm(1), 200, &records)
        .expect("atomic gang commit succeeds");
    assert_eq!(committed.len(), 4);
    for a in &assignments {
        assert_eq!(
            shared_log.placement(a.job_id).unwrap().worker_id,
            a.worker_id
        );
    }
}

#[test]
fn spread_ha_placement_distributes_across_three_azs_and_distinct_workers() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let mut table = WorkerTable::with_capacity(6);
    for (wid, az) in [(1, 10), (2, 10), (3, 20), (4, 20), (5, 30), (6, 30)] {
        add_worker(
            &mut table,
            wid,
            az,
            8_000,
            16_384,
            0,
            GpuTopologySummary::default(),
            exp,
        );
    }

    let mut spec = JobGroupSpec::new(300, "ha-web", 7, 3);
    spec.locality = GroupLocality::Spread;
    spec.anti_affinity_host = true;

    let members: Vec<GangMemberReq> = (0..3)
        .map(|rank| GangMemberReq {
            job_id: JobId::new(0, u64::from(rank) + 1),
            rank,
            cpu_millis: 2_000,
            memory_mib: 4_096,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        })
        .collect();

    match GangSolver::plan(&table, &GangPlanRequest { spec, members }, now) {
        GangPlanOutcome::Placed(assignments) => {
            assert_eq!(assignments.len(), 3);
            let azs: HashSet<u32> = assignments.iter().map(|a| a.az_id).collect();
            let workers: HashSet<u64> = assignments.iter().map(|a| a.worker_id).collect();
            assert_eq!(azs, HashSet::from([10, 20, 30]));
            assert_eq!(workers.len(), 3);
        }
        other => panic!("expected Spread across 3 AZs, got {other:?}"),
    }
}

#[test]
fn atomic_gang_placement_rolls_back_when_one_member_cancelled() {
    let mut log = ShardLog::in_memory(0, LeaderTerm(1));
    let jobs: Vec<JobId> = (1..=3u8)
        .map(|i| {
            log.append_create(LeaderTerm(1), create_request(i, 1_000, 1_024, 0), 1_000)
                .unwrap()
                .job_id
        })
        .collect();

    // Cancel/exit rank 1 before the gang placement commits.
    log.append_placement(
        LeaderTerm(1),
        PlacementRecord::assigned(jobs[1], 99, Attempt(1), PlacementEpoch(1), 1, 1, 1_500),
    )
    .unwrap();
    log.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: jobs[1],
            reason: ExitReason::Killed,
            worker_id: 99,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 137,
            exited_at_unix_ms: 1_600,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();

    let batch: Vec<PlacementRecord> = jobs
        .iter()
        .enumerate()
        .map(|(i, &job_id)| {
            PlacementRecord::assigned(
                job_id,
                10 + i as u64,
                Attempt(1),
                PlacementEpoch(1),
                1,
                1,
                2_000,
            )
        })
        .collect();
    let err = log
        .append_gang_placement(LeaderTerm(1), 400, &batch)
        .unwrap_err();
    assert!(matches!(err, LogError::JobNotLive(id) if id == jobs[1]));
    assert_eq!(log.job(jobs[0]).unwrap().state, JobState::Pending);
    assert_eq!(log.job(jobs[2]).unwrap().state, JobState::Pending);
    assert!(log.placement(jobs[0]).is_none());
    assert!(log.placement(jobs[2]).is_none());
}

#[test]
fn fate_sharing_and_rendezvous_env_end_to_end() {
    let group_id = 500u64;
    let group_id_str = format_opaque_id_u64(ID_PREFIX_GROUP, group_id);
    assert!(group_id_str.starts_with("group-"));

    let env = group_rendezvous_env(&group_id_str, "train-8b", 1, 4, DEFAULT_GROUP_MASTER_PORT);
    assert_eq!(group_member_alias(0), "rank-0");
    assert_eq!(
        env,
        vec![
            ("RVISOR_GROUP_ID".to_owned(), group_id_str),
            ("RVISOR_RANK".to_owned(), "1".to_owned()),
            ("RVISOR_WORLD_SIZE".to_owned(), "4".to_owned()),
            (
                "RVISOR_MASTER_ADDR".to_owned(),
                "rank-0.train-8b.mesh.rvisor.internal".to_owned()
            ),
            ("RVISOR_MASTER_PORT".to_owned(), "29500".to_owned()),
        ]
    );

    let peers = [
        JobId::new(0, 1),
        JobId::new(0, 2),
        JobId::new(0, 3),
        JobId::new(0, 4),
    ];
    let mut spec = JobGroupSpec::new(group_id, "train-8b", 7, 4);

    spec.fate_sharing = GroupFateSharing::TerminateGroup;
    assert_eq!(
        evaluate_member_exit(&spec, peers[1], ExitReason::Failed, 1, &peers),
        GangFateAction::TerminatePeers {
            group_id,
            trigger_job: peers[1],
            reason: ExitReason::Failed,
            peers: vec![peers[0], peers[2], peers[3]],
        }
    );
    assert_eq!(
        evaluate_member_exit(&spec, peers[1], ExitReason::Exited, 0, &peers),
        GangFateAction::None
    );

    spec.fate_sharing = GroupFateSharing::CheckpointRestart;
    assert_eq!(
        evaluate_member_exit(&spec, peers[1], ExitReason::Moved, 0, &peers),
        GangFateAction::CheckpointRestartGroup {
            group_id,
            trigger_job: peers[1],
            reason: ExitReason::Moved,
            peers: vec![peers[0], peers[2], peers[3]],
        }
    );

    spec.fate_sharing = GroupFateSharing::Independent;
    assert_eq!(
        evaluate_member_exit(&spec, peers[1], ExitReason::Killed, 137, &peers),
        GangFateAction::None
    );
}
