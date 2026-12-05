use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitReason, GpuAffinitySpec, GpuInterconnectTier, GpuKind, GpuTopologySummary,
    GroupFateSharing, GroupLocality, HostArch, JobGroupSpec, JobId, JobRuntime, JobTier,
};

use crate::table::{WorkerHostMeta, WorkerRow, WorkerTable};

use super::*;

fn nvlink_fabric_topo(domain: u64, island: u16, links: u16) -> GpuTopologySummary {
    GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvLinkFabric,
        flags: GpuTopologySummary::FLAG_HAS_FABRIC_DOMAIN,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: island,
        min_nvlink_links_per_gpu: links,
        fabric_domain_hash: domain,
    }
}

fn nvswitch_topo(island: u16, links: u16) -> GpuTopologySummary {
    GpuTopologySummary {
        interconnect_tier: GpuInterconnectTier::NvSwitch,
        flags: 0,
        numa_node_count: 2,
        nvlink_island_count: 1,
        max_nvlink_island_size: island,
        min_nvlink_links_per_gpu: links,
        fabric_domain_hash: 0,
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

#[test]
fn topology_score_orders_interconnect_and_best_fit_island() {
    let fabric = nvlink_fabric_topo(0xAA, 8, 18);
    let nvsw_8 = nvswitch_topo(8, 18);
    let nvsw_16 = nvswitch_topo(16, 18);
    let pcie = pcie_topo();

    assert!(topology_score(&fabric, 8) > topology_score(&nvsw_8, 8));
    assert!(topology_score(&nvsw_8, 8) > topology_score(&nvsw_16, 8));
    assert!(topology_score(&nvsw_16, 8) > topology_score(&pcie, 8));
    assert!(topology_score(&pcie, 8) > topology_score(&GpuTopologySummary::default(), 8));
}

#[test]
fn fate_sharing_coordinator_handles_all_policies_and_exit_reasons() {
    let peers = [JobId::new(0, 1), JobId::new(0, 2), JobId::new(0, 3)];

    let mut spec = JobGroupSpec::new(1, "indep", 1, 3);
    spec.fate_sharing = GroupFateSharing::Independent;
    assert_eq!(
        evaluate_member_exit(&spec, peers[0], ExitReason::Failed, 1, &peers),
        GangFateAction::None
    );

    spec.fate_sharing = GroupFateSharing::TerminateGroup;
    // Clean exit 0 does not trigger fate-sharing.
    assert_eq!(
        evaluate_member_exit(&spec, peers[0], ExitReason::Exited, 0, &peers),
        GangFateAction::None
    );
    // Non-zero exit triggers TerminatePeers.
    assert_eq!(
        evaluate_member_exit(&spec, peers[0], ExitReason::Exited, 1, &peers),
        GangFateAction::TerminatePeers {
            group_id: 1,
            trigger_job: peers[0],
            reason: ExitReason::Exited,
            peers: vec![peers[1], peers[2]],
        }
    );
    // Moved does not trigger TerminatePeers.
    assert_eq!(
        evaluate_member_exit(&spec, peers[0], ExitReason::Moved, 0, &peers),
        GangFateAction::None
    );

    spec.fate_sharing = GroupFateSharing::CheckpointRestart;
    assert_eq!(
        evaluate_member_exit(&spec, peers[0], ExitReason::Moved, 0, &peers),
        GangFateAction::CheckpointRestartGroup {
            group_id: 1,
            trigger_job: peers[0],
            reason: ExitReason::Moved,
            peers: vec![peers[1], peers[2]],
        }
    );
    assert_eq!(
        evaluate_member_exit(&spec, peers[0], ExitReason::Signaled, 9, &peers),
        GangFateAction::CheckpointRestartGroup {
            group_id: 1,
            trigger_job: peers[0],
            reason: ExitReason::Signaled,
            peers: vec![peers[1], peers[2]],
        }
    );
}

#[test]
fn solver_enforces_unconstrained_atomic_virtual_capacity() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    table.upsert(
        WorkerRow {
            worker_id: 1,
            shape_class: 1,
            az_id: 1,
            free_cpu_millis: 2000,
            free_memory_mib: 4096,
            total_cpu_millis: 2000,
            total_memory_mib: 4096,
            ..Default::default()
        },
        meta,
    );

    let spec = JobGroupSpec::new(5, "tiny-gang", 1, 3);
    let members: Vec<GangMemberReq> = (0..3)
        .map(|rank| GangMemberReq {
            job_id: JobId::new(0, u64::from(rank) + 1),
            rank,
            cpu_millis: 1000,
            memory_mib: 1024,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        })
        .collect();

    // Only 2000m CPU available, 3000m needed -> atomic Pending, zero mutation to WorkerTable.
    let outcome = GangSolver::plan(&table, &GangPlanRequest { spec, members }, now);
    assert_eq!(
        outcome,
        GangPlanOutcome::Pending(GangRejectReason::InsufficientCapacity)
    );
    assert_eq!(table.row_by_id(1).unwrap().free_cpu_millis, 2000);
}

#[test]
fn solver_respects_gpu_affinity_on_worker_table() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    for (wid, topo) in [(10, pcie_topo()), (20, nvswitch_topo(8, 18))] {
        table.upsert(
            WorkerRow {
                worker_id: wid,
                shape_class: 1,
                az_id: 1,
                free_cpu_millis: 16_000,
                free_memory_mib: 65_536,
                total_cpu_millis: 16_000,
                total_memory_mib: 65_536,
                ..Default::default()
            },
            meta,
        );
        table.set_worker_gpu_classes(wid, 8, &[]);
        table.set_worker_gpu_topology(wid, topo);
    }

    let mut spec = JobGroupSpec::new(9, "nvsw-pod", 1, 2);
    spec.locality = GroupLocality::SameHost;
    spec.gpu_affinity = GpuAffinitySpec {
        min_interconnect: GpuInterconnectTier::NvSwitch,
        require_single_nvlink_island: true,
        ..Default::default()
    };

    let members = vec![
        GangMemberReq {
            job_id: JobId::new(0, 1),
            rank: 0,
            cpu_millis: 4_000,
            memory_mib: 16_384,
            gpu_count: 4,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        },
        GangMemberReq {
            job_id: JobId::new(0, 2),
            rank: 1,
            cpu_millis: 4_000,
            memory_mib: 16_384,
            gpu_count: 4,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            shape_class: 1,
        },
    ];

    let outcome = GangSolver::plan(&table, &GangPlanRequest { spec, members }, now);
    match outcome {
        GangPlanOutcome::Placed(assignments) => {
            assert_eq!(assignments.len(), 2);
            assert!(assignments.iter().all(|a| a.worker_id == 20));
        }
        other => panic!("expected Placed on NVSwitch worker 20, got {other:?}"),
    }
}
