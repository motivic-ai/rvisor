use super::*;
use crate::rollout::{RolloutAction, RolloutConfig, RolloutController};
use rvisor_infra_membership::{
    Locality as MembershipLocality, MembershipConfig, MembershipServer, WorkerStatus,
};
use rvisor_protocol::{HostArch, HostProbe, JoinRequest, PROTOCOL_VERSION};
use std::time::Instant;

#[derive(Default)]
struct NoopDrainInner {
    cordoned: Vec<(WorkerId, LeaseTerm, u64)>,
}

impl DrainBackend for NoopDrainInner {
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError> {
        self.cordoned
            .push((worker_id, lease_term, drain_until_unix_ms));
        Ok(CordonAck {
            accepted: true,
            flushed_exits: 0,
        })
    }

    fn apply_rebalance_cordon(
        &mut self,
        _worker_id: WorkerId,
        _new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn notify_maintenance(
        &mut self,
        _worker_id: WorkerId,
        _job_id: JobId,
        _notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn stop_and_upload_snapshot(
        &mut self,
        _source_worker: WorkerId,
        _job: &HostedJob,
        _cutoff_unix_ms: u64,
        _now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
        Ok(SnapshotUploadOutcome::Committed {
            manifest: BlobId::ZERO,
            duration_ms: 1,
            bytes_uploaded: 0,
        })
    }

    fn commit_and_resume(
        &mut self,
        _job: &HostedJob,
        _target_worker: WorkerId,
        _new_epoch: PlacementEpoch,
        _manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn record_stopped_with_snapshot(
        &mut self,
        _job: &HostedJob,
        _manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }

    fn terminate_job(
        &mut self,
        _source_worker: WorkerId,
        _job: &HostedJob,
    ) -> Result<(), AutoscalerError> {
        Ok(())
    }
}

fn spawn_single_node_c0() -> (Arc<MembershipNode>, MembershipServer) {
    use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};

    let bound = MembershipNode::bind_ephemeral().expect("bind raft");
    let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
            .expect("spawn membership"),
    );
    let dl = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(node.is_leader());
    let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
    (node, server)
}

fn sample_join_req(identity: &str, port: u16, reclaimable: bool) -> JoinRequest {
    JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: identity.into(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [1; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable,
            reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0xAA; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    }
}

#[test]
fn tcp_autoscaler_client_cordons_subscribes_and_confirms_termination() {
    let (node, server) = spawn_single_node_c0();
    let addr = server.local_addr();

    let join = node
        .join_with_locality(
            sample_join_req("spot-w1", 41001, true),
            MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1"),
        )
        .expect("join worker");

    let client = MembershipAutoscalerClient::new(vec![addr]).expect("client");
    let mut events = client.subscribe_events().expect("subscribe");
    let workers = client.list_workers().expect("list workers");
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].worker_id, join.record.worker_id);

    // Pass a real absolute wall-clock Unix epoch deadline (now + 120_000ms) and verify
    // C0 receives a relative remaining duration ~120_000ms (NOT 1.79e12 / 365 days!).
    let abs_deadline = current_unix_ms() + 120_000;
    let mut backend = MembershipDrainBackend::new(client.clone(), NoopDrainInner::default());
    let ack = backend
        .cordon_and_flush(join.record.worker_id, join.record.lease_term, abs_deadline)
        .expect("cordon_and_flush");
    assert!(ack.accepted);
    assert_eq!(
        backend.inner().cordoned,
        vec![(join.record.worker_id, join.record.lease_term, abs_deadline)]
    );

    let ev1 = events
        .recv_timeout(Duration::from_secs(2))
        .expect("receive draining event");
    match ev1 {
        MembershipEvent::WorkerDraining {
            worker_id,
            drain_until_ms,
            ..
        } => {
            assert_eq!(worker_id, join.record.worker_id);
            assert!(
                (110_000..=120_000).contains(&drain_until_ms),
                "expected relative ~120_000ms drain duration in C0, got {drain_until_ms}"
            );
        }
        other => panic!("expected WorkerDraining, got {other:?}"),
    }

    let term_rec = backend
        .confirm_worker_terminated(join.record.worker_id, join.record.lease_term)
        .expect("confirm_terminated");
    assert_eq!(
        term_rec.status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated
        }
    );

    let ev2 = events
        .recv_timeout(Duration::from_secs(2))
        .expect("receive departed event");
    assert!(matches!(
        ev2,
        MembershipEvent::WorkerDeparted {
            worker_id,
            reason: DepartureReason::CloudTerminated,
            ..
        } if worker_id == join.record.worker_id
    ));
    assert!(client.list_workers().expect("list after term").is_empty());

    events.close();
    server.shutdown();
    node.shutdown();
}

#[test]
fn confirm_terminated_enforces_strict_lease_term_equality() {
    let (node, server) = spawn_single_node_c0();
    let addr = server.local_addr();

    // Join once and rejoin so the active lease_term is strictly > 1 (allowing < and > checks).
    let j1 = node
        .join_with_locality(
            sample_join_req("fenced-w", 41010, true),
            MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1"),
        )
        .expect("join 1");
    let j2 = node
        .join_with_locality(
            sample_join_req("fenced-w", 41010, true),
            MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1"),
        )
        .expect("rejoin");
    let wid = j2.record.worker_id;
    let current_lt = j2.record.lease_term;
    assert!(current_lt > j1.record.lease_term);

    for client in [
        MembershipAutoscalerClient::new(vec![addr]).expect("tcp client"),
        MembershipAutoscalerClient::from_node(Arc::clone(&node)),
    ] {
        // Stale lower lease_term (< current) MUST be rejected!
        let stale_err = client.confirm_terminated(wid, j1.record.lease_term);
        assert!(
            stale_err.is_err(),
            "stale lease_term must be rejected: {stale_err:?}"
        );
        // Zero lease_term (< current) MUST be rejected!
        assert!(client.confirm_terminated(wid, LeaseTerm(0)).is_err());
        // Bogus higher lease_term (> current) MUST be rejected!
        let future_err = client.confirm_terminated(wid, LeaseTerm(current_lt.0 + 1));
        assert!(
            future_err.is_err(),
            "bogus higher lease_term must be rejected: {future_err:?}"
        );
        // Worker must still be live in C0!
        assert_eq!(client.list_workers().unwrap().len(), 1);
    }

    // Exact matching lease_term succeeds cleanly.
    let tcp_client = MembershipAutoscalerClient::new(vec![addr]).expect("tcp client");
    let rec = tcp_client
        .confirm_terminated(wid, current_lt)
        .expect("exact lease_term must succeed");
    assert!(rec.status.is_departed());
    assert!(tcp_client.list_workers().unwrap().is_empty());

    // Retrying with the exact departed lease_term is idempotent; stale term stays rejected.
    let rec_again = tcp_client
        .confirm_terminated(wid, current_lt)
        .expect("idempotent retry on exact lease_term");
    assert_eq!(rec_again, rec);
    assert!(
        tcp_client
            .confirm_terminated(wid, j1.record.lease_term)
            .is_err()
    );

    // Rejoin bumps LeaseTerm -> replaying old `current_lt` MUST be fenced cleanly!
    let j3 = node
        .join_with_locality(
            sample_join_req("fenced-w", 41010, true),
            MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1"),
        )
        .expect("rejoin after termination");
    assert_eq!(j3.record.worker_id, wid);
    assert!(j3.record.lease_term > current_lt);
    assert!(tcp_client.confirm_terminated(wid, current_lt).is_err());
    assert_eq!(tcp_client.list_workers().unwrap().len(), 1);

    server.shutdown();
    node.shutdown();
}

#[test]
fn rollout_event_conversion_gates_spot_reclaim_on_reclaimable_and_uses_wall_clock() {
    let now_ms = 1_750_000_000_000u64;
    let draining_ev = MembershipEvent::WorkerDraining {
        worker_id: 42,
        lease_term: LeaseTerm(3),
        drain_until_ms: 120_000,
    };

    // Reclaimable spot worker -> SpotReclaimNotice with absolute wall-clock deadline!
    let spot_ev = membership_event_to_rollout_event(&draining_ev, true, now_ms);
    assert_eq!(
        spot_ev,
        Some(WorkerEvent::SpotReclaimNotice {
            worker_id: 42,
            deadline_unix_ms: now_ms + 120_000,
        })
    );

    // Non-reclaimable on-demand worker -> None (never classified as SpotReclaimNotice
    // and never blocks the on-demand worker in RolloutController)!
    let od_ev = membership_event_to_rollout_event(&draining_ev, false, now_ms);
    assert_eq!(od_ev, None);

    let mut rollout =
        RolloutController::new(RolloutConfig::default(), [0xAA; 32], [0xBB; 32]).unwrap();
    if let Some(ev) = od_ev {
        rollout.observe_event(ev);
    }
    assert_eq!(rollout.summary().active_notice_workers, 0);
    let od_state = WorkerRolloutState {
        worker_id: 42,
        current_build: [0xAA; 32],
        reclaimable: false,
        has_reclaim_notice: false,
        has_rebalance_cordon: false,
        draining: false,
        healthy: true,
        in_flight_upgrade: false,
    };
    let actions = rollout.plan_step(&[od_state]);
    assert_eq!(
        actions,
        vec![RolloutAction::StartInPlaceUpgrade {
            worker_id: 42,
            target_build: [0xBB; 32],
        }]
    );

    // Relative drain conversion clamps to [1, MAX_LEASE_DURATION_MS].
    assert_eq!(
        unix_deadline_to_relative_drain_ms(now_ms + 120_000, now_ms),
        120_000
    );
    assert_eq!(unix_deadline_to_relative_drain_ms(now_ms - 500, now_ms), 1);
    assert_eq!(
        unix_deadline_to_relative_drain_ms(u64::MAX, 0),
        MAX_LEASE_DURATION_MS
    );
}

#[test]
fn exponential_retry_backoff_spans_raft_election_window() {
    let base = DEFAULT_RETRY_BACKOFF;
    assert_eq!(exponential_retry_delay(base, 0), Duration::from_millis(25));
    assert_eq!(exponential_retry_delay(base, 1), Duration::from_millis(50));
    assert_eq!(exponential_retry_delay(base, 2), Duration::from_millis(100));
    assert_eq!(exponential_retry_delay(base, 3), Duration::from_millis(200));
    assert_eq!(exponential_retry_delay(base, 4), Duration::from_millis(250));
    assert_eq!(
        exponential_retry_delay(base, 10),
        Duration::from_millis(250)
    );
    let total: Duration = (0..DEFAULT_MAX_LEADER_ATTEMPTS.saturating_sub(1))
        .map(|p| exponential_retry_delay(base, p))
        .sum();
    assert!(
        total >= Duration::from_secs(2),
        "retry budget {total:?} must cover Raft election + check_quorum window"
    );
}

#[test]
fn cordoned_worker_emits_no_drain_triggers_and_is_not_treated_as_draining_or_departed() {
    let now_ms = 1_750_000_000_000u64;

    // Ops-only WorkerCordoned / WorkerUncordoned NEVER emit a rollout/drain trigger,
    // even for reclaimable spot workers.
    let cordon_ev = MembershipEvent::WorkerCordoned {
        worker_id: 77,
        lease_term: LeaseTerm(4),
    };
    let uncordon_ev = MembershipEvent::WorkerUncordoned {
        worker_id: 77,
        lease_term: LeaseTerm(4),
    };
    assert_eq!(
        membership_event_to_rollout_event(&cordon_ev, true, now_ms),
        None
    );
    assert_eq!(
        membership_event_to_rollout_event(&cordon_ev, false, now_ms),
        None
    );
    assert_eq!(
        membership_event_to_rollout_event(&uncordon_ev, true, now_ms),
        None
    );
    assert_eq!(
        membership_event_to_rollout_event(&uncordon_ev, false, now_ms),
        None
    );

    let rec = WorkerRecord {
        worker_id: 77,
        identity: "ops-cordoned-spot".into(),
        listen_addr: "127.0.0.1:41077".into(),
        tunnel_addr: String::new(),
        probe: sample_join_req("ops-cordoned-spot", 41077, true).probe,
        locality: MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1"),
        lease_term: LeaseTerm(4),
        lease_renewal_seq: 2,
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0u8; 32],
        telemetry_interval_ms: 5_000,
        status: WorkerStatus::Cordoned,
    };

    // Rollout state preserves distinction: healthy (not departed), not draining, no reclaim notice.
    let rollout_state = worker_record_to_rollout_state(&rec, false);
    assert!(rollout_state.healthy);
    assert!(!rollout_state.draining);
    assert!(!rollout_state.has_reclaim_notice);

    // Drain target projection marks rebalance_cordoned = true (do not migrate jobs onto a
    // cordoned host) while keeping draining = false (not evacuating or departed).
    let target = worker_record_to_drain_target(&rec, 1, 4000, 8192, 3);
    assert!(!target.draining);
    assert!(target.rebalance_cordoned);
}

#[test]
fn worker_record_gpu_classes_wire_into_drain_target_hardware_profile() {
    use rvisor_protocol::{GpuClass, GpuSlotClass};

    let mut probe_a100 = sample_join_req("gpu-a100", 41080, false).probe;
    probe_a100.gpu_count = 4;
    probe_a100.gpu_classes = vec![GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x20b2,
            memory_mib: 81_920,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA A100-SXM4-80GB".into(),
        count: 4,
    }];

    let rec_a100 = WorkerRecord {
        worker_id: 80,
        identity: "gpu-a100".into(),
        listen_addr: "127.0.0.1:41080".into(),
        tunnel_addr: String::new(),
        probe: probe_a100,
        locality: MembershipLocality::new("us-west-2", "us-west-2a", "vpc-gpu"),
        lease_term: LeaseTerm(1),
        lease_renewal_seq: 0,
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0u8; 32],
        telemetry_interval_ms: 5_000,
        status: WorkerStatus::Active,
    };

    let specs = gpu_classes_from_worker_record(&rec_a100);
    assert_eq!(
        specs,
        vec![GpuClassSpec::new("NVIDIA A100-SXM4-80GB", 4, true)]
    );
    let target = worker_record_to_drain_target(&rec_a100, 2, 16_000, 65_536, 0);
    assert_eq!(
        target.hardware,
        Some(HardwareProfile::new(
            HostArch::X86_64,
            true,
            Some(GpuClassSpec::new("NVIDIA A100-SXM4-80GB", 4, true)),
        ))
    );

    // MIG-only worker derives non-checkpointable GpuClassSpec.
    let mut rec_mig = rec_a100.clone();
    rec_mig.worker_id = 81;
    rec_mig.probe.gpu_count = 1;
    rec_mig.probe.gpu_classes = vec![GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 10_240,
            driver_version: "580.105.08".into(),
            mig_profile: "1g.10gb".into(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count: 7,
    }];
    let mig_target = worker_record_to_drain_target(&rec_mig, 3, 16_000, 65_536, 0);
    assert_eq!(
        mig_target.hardware.unwrap().gpu,
        Some(GpuClassSpec::new(
            "NVIDIA H100 80GB HBM3 (1g.10gb)",
            7,
            false
        ))
    );

    // Empty gpu_classes keeps hardware = None (backward-compatible legacy behavior).
    let mut rec_empty = rec_a100;
    rec_empty.probe.gpu_classes.clear();
    assert!(gpu_classes_from_worker_record(&rec_empty).is_empty());
    let empty_target = worker_record_to_drain_target(&rec_empty, 1, 16_000, 65_536, 0);
    assert_eq!(empty_target.hardware, None);
}
