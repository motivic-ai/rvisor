use rvisor_protocol::{GpuClass, GpuKind, GpuSlotClass, HostArch, HostProbe, JobTier, LeaseTerm};

use super::*;
use crate::types::{DepartureReason, Locality, WorkerStatus};

fn sample_probe(
    cpu_millis: u32,
    memory_mib: u32,
    reclaimable: bool,
    gpu_classes: Vec<GpuSlotClass>,
) -> HostProbe {
    let gpu_count = gpu_classes
        .iter()
        .map(|slot| slot.count)
        .fold(0u16, u16::saturating_add);
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0u8; 32],
        total_memory_mib: memory_mib,
        total_cpu_millis: cpu_millis,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count,
        kernel_major: 6,
        kernel_minor: 10,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0u8; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes,
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn gpu_slot(model: &str, count: u16, device_id: u16, mig_profile: &str) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: device_id,
            memory_mib: 81_920,
            driver_version: "580.105.08".into(),
            mig_profile: mig_profile.into(),
        },
        model: model.into(),
        count,
    }
}

fn worker(id: u64, region: &str, status: WorkerStatus, probe: HostProbe) -> WorkerRecord {
    WorkerRecord {
        worker_id: id,
        identity: format!("worker-{id}"),
        listen_addr: format!("10.0.0.{id}:9000"),
        tunnel_addr: String::new(),
        probe,
        locality: Locality::new(region, format!("{region}a"), "vpc-1"),
        lease_term: LeaseTerm(1),
        lease_renewal_seq: 0,
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0u8; 32],
        telemetry_interval_ms: 5_000,
        status,
    }
}

#[test]
fn summarize_region_capacity_aggregates_only_active_workers_in_region() {
    let workers = vec![
        // Active on-demand worker with two H100 MIG/slot entries of the same model.
        worker(
            1,
            "us-east-1",
            WorkerStatus::Active,
            sample_probe(
                16_000,
                65_536,
                false,
                vec![
                    gpu_slot("NVIDIA H100 80GB HBM3", 2, 0x2330, "1g.10gb"),
                    gpu_slot("NVIDIA H100 80GB HBM3", 2, 0x2330, "2g.20gb"),
                ],
            ),
        ),
        // Active spot worker with L40S GPUs.
        worker(
            2,
            "us-east-1",
            WorkerStatus::Active,
            sample_probe(
                8_000,
                32_768,
                true,
                vec![gpu_slot("NVIDIA L40S", 4, 0x26b9, "")],
            ),
        ),
        // Draining worker: counts in total_workers, NOT in healthy/free capacity.
        worker(
            3,
            "us-east-1",
            WorkerStatus::Draining {
                drain_until_ms: 60_000,
            },
            sample_probe(
                32_000,
                131_072,
                false,
                vec![gpu_slot("NVIDIA H100 80GB HBM3", 8, 0x2330, "")],
            ),
        ),
        // Cordoned worker: counts in total_workers, NOT in healthy/free capacity.
        worker(
            4,
            "us-east-1",
            WorkerStatus::Cordoned,
            sample_probe(16_000, 65_536, false, Vec::new()),
        ),
        // Departed worker: excluded from both total_workers and healthy_workers.
        worker(
            5,
            "us-east-1",
            WorkerStatus::Departed {
                reason: DepartureReason::LeaseExpired,
            },
            sample_probe(16_000, 65_536, false, Vec::new()),
        ),
        // Active worker in another region: ignored.
        worker(
            6,
            "us-west-2",
            WorkerStatus::Active,
            sample_probe(
                64_000,
                262_144,
                false,
                vec![gpu_slot("NVIDIA H100 80GB HBM3", 8, 0x2330, "")],
            ),
        ),
    ];

    let snap = summarize_region_capacity("us-east-1", RegionState::Healthy, 7, &workers, 12_345);
    assert_eq!(snap.region_id, "us-east-1");
    assert_eq!(snap.state, RegionState::Healthy);
    assert_eq!(snap.epoch, 7);
    assert_eq!(snap.healthy_workers, 2);
    assert_eq!(snap.total_workers, 4);
    assert_eq!(snap.free_cpu_millis, 24_000);
    assert_eq!(snap.free_memory_mib, 98_304);
    assert_eq!(snap.on_demand_workers, 1);
    assert_eq!(snap.spot_workers, 1);
    assert!(snap.allow_sensitive);
    assert_eq!(snap.updated_at_unix_ms, 12_345);

    assert_eq!(
        snap.gpus,
        vec![
            RegionGpuCapacity {
                gpu_kind: "NVIDIA H100 80GB HBM3".into(),
                free_gpus: 4,
                total_gpus: 4,
                available_workers: 1,
            },
            RegionGpuCapacity {
                gpu_kind: "NVIDIA L40S".into(),
                free_gpus: 4,
                total_gpus: 4,
                available_workers: 1,
            },
        ]
    );
}

#[test]
fn can_admit_checks_state_sensitivity_tier_capacity_and_gpu_matching() {
    let base = RegionCapacitySnapshot {
        region_id: "us-east-1".into(),
        state: RegionState::Healthy,
        epoch: 1,
        healthy_workers: 2,
        total_workers: 2,
        free_cpu_millis: 8_000,
        free_memory_mib: 16_384,
        on_demand_workers: 1,
        spot_workers: 1,
        gpus: vec![RegionGpuCapacity {
            gpu_kind: "NVIDIA H100 80GB HBM3".into(),
            free_gpus: 2,
            total_gpus: 4,
            available_workers: 1,
        }],
        allow_sensitive: true,
        updated_at_unix_ms: 1_000,
    };

    let h100 = GpuKind::new("H100").unwrap();
    let a100 = GpuKind::new("A100").unwrap();

    // Happy paths: CPU-only, specific GPU, ANY GPU, sensitive, all tiers.
    assert_eq!(
        base.can_admit(4_000, 8_192, 0, GpuKind::ANY, JobTier::OnDemand, true),
        Ok(())
    );
    assert_eq!(
        base.can_admit(4_000, 8_192, 2, h100, JobTier::Spot, false),
        Ok(())
    );
    assert_eq!(
        base.can_admit(4_000, 8_192, 1, GpuKind::ANY, JobTier::Batch, false),
        Ok(())
    );

    // Region health states.
    let mut degraded = base.clone();
    degraded.state = RegionState::Degraded;
    assert_eq!(
        degraded.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Err(RegionSkipReason::RegionDegraded)
    );

    let mut blackout = base.clone();
    blackout.state = RegionState::Blackout;
    assert_eq!(
        blackout.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Err(RegionSkipReason::RegionBlackout)
    );

    let mut recovering = base.clone();
    recovering.state = RegionState::Recovering;
    assert_eq!(
        recovering.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Err(RegionSkipReason::RegionRecovering)
    );

    // Sensitive policy.
    let non_sensitive = base.clone().with_allow_sensitive(false);
    assert_eq!(
        non_sensitive.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, true),
        Err(RegionSkipReason::SensitiveNotPermitted)
    );
    assert_eq!(
        non_sensitive.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Ok(())
    );

    // Tier eligibility: spot-only region rejects OnDemand, accepts Spot/Batch.
    let mut spot_only = base.clone();
    spot_only.on_demand_workers = 0;
    assert_eq!(
        spot_only.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Err(RegionSkipReason::InsufficientCapacity)
    );
    assert_eq!(
        spot_only.can_admit(1_000, 1_024, 0, GpuKind::ANY, JobTier::Spot, false),
        Ok(())
    );

    // CPU & RAM bounds.
    assert_eq!(
        base.can_admit(9_000, 1_024, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Err(RegionSkipReason::InsufficientCapacity)
    );
    assert_eq!(
        base.can_admit(1_000, 20_000, 0, GpuKind::ANY, JobTier::OnDemand, false),
        Err(RegionSkipReason::InsufficientCapacity)
    );

    // GPU class & count checks.
    assert_eq!(
        base.can_admit(1_000, 1_024, 1, a100, JobTier::OnDemand, false),
        Err(RegionSkipReason::NoMatchingGpuClass)
    );
    assert_eq!(
        base.can_admit(1_000, 1_024, 3, h100, JobTier::OnDemand, false),
        Err(RegionSkipReason::NoMatchingGpuClass)
    );
}

#[test]
fn region_status_directory_enforces_epochs_and_returns_ordered_snapshots() {
    let mut dir = RegionStatusDirectory::new();

    assert!(dir.upsert_status(RegionStatusRecord {
        region_id: "us-east-1".into(),
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 100,
        reason: "init".into(),
    }));
    assert!(dir.upsert_status(RegionStatusRecord {
        region_id: "us-west-2".into(),
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 100,
        reason: "init".into(),
    }));

    let workers = vec![
        worker(
            1,
            "us-east-1",
            WorkerStatus::Active,
            sample_probe(8_000, 16_384, false, Vec::new()),
        ),
        worker(
            2,
            "us-west-2",
            WorkerStatus::Active,
            sample_probe(8_000, 16_384, false, Vec::new()),
        ),
    ];
    dir.refresh_from_workers(&workers, 200);

    // Transition us-east-1 to Blackout at epoch 2 via MembershipEvent.
    assert!(
        dir.apply_membership_event(&MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Healthy),
            state: RegionState::Blackout,
            epoch: 2,
            updated_at_unix_ms: 300,
            reason: "power outage".into(),
        }))
    );

    // Stale epoch 1 and un-epoched (epoch 0) events are fenced out once epoch > 0 is recorded.
    assert!(!dir.apply_event(&RegionStatusEvent {
        region_id: "us-east-1".into(),
        previous_state: None,
        state: RegionState::Healthy,
        epoch: 1,
        updated_at_unix_ms: 250,
        reason: "stale".into(),
    }));
    assert!(!dir.upsert_status(RegionStatusRecord {
        region_id: "us-east-1".into(),
        state: RegionState::Healthy,
        epoch: 0,
        updated_at_unix_ms: 999,
        reason: "unepoched reset attempt".into(),
    }));
    assert_eq!(
        dir.capacity("us-east-1").unwrap().state,
        RegionState::Blackout
    );
    assert_eq!(dir.capacity("us-east-1").unwrap().epoch, 2);

    let order = vec![
        "us-east-1".to_owned(),
        "us-west-2".to_owned(),
        "eu-central-1".to_owned(),
    ];
    let ordered = dir.ordered_snapshots(&order);
    assert_eq!(ordered.len(), 3);
    assert_eq!(ordered[0].0, "us-east-1");
    assert_eq!(ordered[0].1.unwrap().state, RegionState::Blackout);
    assert_eq!(ordered[1].0, "us-west-2");
    assert_eq!(ordered[1].1.unwrap().state, RegionState::Healthy);
    assert_eq!(ordered[2].0, "eu-central-1");
    assert!(ordered[2].1.is_none());

    let healthy = dir.ordered_healthy_snapshots(&order);
    assert_eq!(healthy.len(), 1);
    assert_eq!(healthy[0].region_id, "us-west-2");
}
