use super::*;
use std::sync::Mutex;

use crate::cloud::{RebalanceRecommendation, ReclaimNotice, TerminationConfirmation};
use crate::signals::{Locality, ShapeClassSpec};

struct MockCloudDriver {
    instances: Mutex<Vec<CloudInstance>>,
    terminated: Mutex<Vec<CloudInstanceId>>,
    fail_ids: HashSet<CloudInstanceId>,
}

impl MockCloudDriver {
    fn new(instances: Vec<CloudInstance>) -> Self {
        Self {
            instances: Mutex::new(instances),
            terminated: Mutex::new(Vec::new()),
            fail_ids: HashSet::new(),
        }
    }

    fn with_fail_ids(mut self, fail_ids: Vec<CloudInstanceId>) -> Self {
        self.fail_ids = fail_ids.into_iter().collect();
        self
    }

    fn terminated_ids(&self) -> Vec<CloudInstanceId> {
        self.terminated.lock().expect("lock").clone()
    }
}

impl CloudDriver for MockCloudDriver {
    fn name(&self) -> &str {
        "mock-reconcile"
    }

    fn launch_instances(
        &self,
        _spec: &ShapeClassSpec,
        _count: u32,
        _locality_hint: Option<&Locality>,
    ) -> Result<Vec<CloudInstance>, AutoscalerError> {
        Ok(Vec::new())
    }

    fn terminate_instances(
        &self,
        instance_ids: &[CloudInstanceId],
    ) -> Result<Vec<CloudInstanceId>, AutoscalerError> {
        let mut accepted = Vec::new();
        for id in instance_ids {
            if self.fail_ids.contains(id) {
                return Err(AutoscalerError::CloudDriver(format!(
                    "simulated EC2 API failure for {}",
                    id.as_str()
                )));
            }
            self.terminated.lock().expect("lock").push(id.clone());
            accepted.push(id.clone());
        }
        Ok(accepted)
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, AutoscalerError> {
        Ok(self.instances.lock().expect("lock").clone())
    }

    fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
        Ok(Vec::new())
    }

    fn confirm_terminated(
        &self,
        instance_id: &CloudInstanceId,
    ) -> Result<TerminationConfirmation, AutoscalerError> {
        Ok(TerminationConfirmation {
            instance_id: instance_id.clone(),
            confirmed_terminated: false,
            state: InstanceState::Running,
            checked_at_unix_ms: 0,
            reason: None,
        })
    }
}

fn sample_instance(
    id: &str,
    shape_class: ShapeClassId,
    state: InstanceState,
    launched_at_ms: u64,
) -> CloudInstance {
    CloudInstance {
        instance_id: CloudInstanceId::new(id),
        shape_class,
        pool: CapacityPool::Spot,
        locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        state,
        launched_at_ms,
        private_ip: Some("10.0.0.10".to_owned()),
    }
}

fn sample_worker(
    worker_id: WorkerId,
    instance_id: &str,
    lease_term: LeaseTerm,
    state: MembershipWorkerState,
) -> MembershipWorkerView {
    MembershipWorkerView {
        worker_id,
        cloud_instance_id: CloudInstanceId::new(instance_id),
        lease_term,
        joined_at_unix_ms: 1_000,
        state,
    }
}

#[test]
fn startup_reconcile_adopts_live_and_draining_and_respects_pending_join_grace() {
    let now = 500_000;
    let driver = MockCloudDriver::new(vec![
        sample_instance("i-live", 1, InstanceState::Running, 100_000),
        sample_instance("i-draining", 1, InstanceState::Running, 100_000),
        sample_instance("i-fresh", 2, InstanceState::Pending, 450_000),
    ]);
    let workers = vec![
        sample_worker(10, "i-live", LeaseTerm(3), MembershipWorkerState::Active),
        sample_worker(
            11,
            "i-draining",
            LeaseTerm(7),
            MembershipWorkerState::Draining,
        ),
    ];

    let reconciler = CloudReconciler::new(ReconcileConfig {
        join_grace_ms: 120_000,
        max_orphan_terminations_per_pass: 4,
        terminate_orphans: true,
    });
    let report = reconciler
        .reconcile_and_apply(&driver, &workers, now)
        .expect("reconcile");

    assert_eq!(report.adopted_count(), 2);
    assert_eq!(report.pending_join_count(), 1);
    assert_eq!(report.orphans_terminated_count(), 0);
    assert_eq!(report.ghosts_marked_count(), 0);
    assert!(driver.terminated_ids().is_empty());
}

#[test]
fn orphan_termination_enforces_blast_radius_cap_and_oldest_first() {
    let now = 1_000_000;
    let driver = MockCloudDriver::new(vec![
        sample_instance("i-orphan-new", 1, InstanceState::Running, 800_000),
        sample_instance("i-orphan-oldest", 1, InstanceState::Running, 100_000),
        sample_instance("i-orphan-mid", 1, InstanceState::Running, 400_000),
    ]);

    let reconciler = CloudReconciler::new(ReconcileConfig {
        join_grace_ms: 60_000,
        max_orphan_terminations_per_pass: 2,
        terminate_orphans: true,
    });
    let report = reconciler
        .reconcile_and_apply(&driver, &[], now)
        .expect("reconcile");

    assert_eq!(report.orphans_terminated_count(), 2);
    assert_eq!(report.orphans_deferred_count(), 1);
    assert_eq!(
        driver.terminated_ids(),
        vec![
            CloudInstanceId::new("i-orphan-oldest"),
            CloudInstanceId::new("i-orphan-mid"),
        ]
    );
    assert!(report.actions.iter().any(|a| matches!(
        a,
        ReconcileAction::OrphanDeferredByBlastRadius { instance_id, .. }
            if instance_id.as_str() == "i-orphan-new"
    )));
}

#[test]
fn terminate_orphans_false_defers_all_orphans_without_cloud_calls() {
    let now = 1_000_000;
    let driver = MockCloudDriver::new(vec![sample_instance(
        "i-orphan-1",
        1,
        InstanceState::Running,
        100_000,
    )]);
    let reconciler = CloudReconciler::new(ReconcileConfig {
        join_grace_ms: 60_000,
        max_orphan_terminations_per_pass: 10,
        terminate_orphans: false,
    });
    let report = reconciler
        .reconcile_and_apply(&driver, &[], now)
        .expect("reconcile");

    assert_eq!(report.orphans_terminated_count(), 0);
    assert_eq!(report.orphans_deferred_count(), 1);
    assert!(driver.terminated_ids().is_empty());
}

#[test]
fn ghost_workers_emit_lease_term_fenced_actions_and_per_instance_errors_do_not_abort() {
    let now = 1_000_000;
    let driver = MockCloudDriver::new(vec![
        sample_instance("i-fail-orphan", 1, InstanceState::Running, 100_000),
        sample_instance("i-ok-orphan", 1, InstanceState::Running, 200_000),
        sample_instance("i-term-ghost", 1, InstanceState::Terminated, 100_000),
    ])
    .with_fail_ids(vec![CloudInstanceId::new("i-fail-orphan")]);

    let workers = vec![
        sample_worker(
            20,
            "i-term-ghost",
            LeaseTerm(5),
            MembershipWorkerState::Active,
        ),
        sample_worker(
            21,
            "i-missing-ghost",
            LeaseTerm(9),
            MembershipWorkerState::Draining,
        ),
        sample_worker(
            22,
            "i-departed",
            LeaseTerm(2),
            MembershipWorkerState::Departed,
        ),
    ];

    let reconciler = CloudReconciler::new(ReconcileConfig {
        join_grace_ms: 60_000,
        max_orphan_terminations_per_pass: 4,
        terminate_orphans: true,
    });
    let report = reconciler
        .reconcile_and_apply(&driver, &workers, now)
        .expect("reconcile");

    assert!(report.has_errors());
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].instance_id.as_str(), "i-fail-orphan");
    // Second orphan still terminated despite first failing.
    assert_eq!(report.orphans_terminated_count(), 1);
    assert_eq!(
        driver.terminated_ids(),
        vec![CloudInstanceId::new("i-ok-orphan")]
    );

    // Both live/draining ghosts emitted with exact LeaseTerm fencing; Departed ignored.
    let ghosts = report.ghost_mark_actions();
    assert_eq!(ghosts.len(), 2);
    assert_eq!(
        ghosts[0],
        MarkCloudTerminatedAction {
            worker_id: 20,
            cloud_instance_id: CloudInstanceId::new("i-term-ghost"),
            lease_term: LeaseTerm(5),
        }
    );
    assert_eq!(
        ghosts[1],
        MarkCloudTerminatedAction {
            worker_id: 21,
            cloud_instance_id: CloudInstanceId::new("i-missing-ghost"),
            lease_term: LeaseTerm(9),
        }
    );
}

#[test]
fn spot_notice_hub_deduplicates_imds_and_eventbridge_and_bounds_retention() {
    let mut hub = SpotNoticeHub::new(2);
    hub.register_instance(
        CloudInstanceId::new("i-spot-1"),
        Some(42),
        7,
        CapacityPool::Spot,
    );

    let imds_body = r#"{"action":"terminate","time":"2026-11-30T12:02:00Z"}"#;
    let r1 = hub
        .ingest_imds_spot_action_payload(
            42,
            CloudInstanceId::new("i-spot-1"),
            7,
            imds_body,
            1_796_039_999_000,
        )
        .expect("parse imds")
        .expect("fresh reaction");

    assert_eq!(r1.worker_id, Some(42));
    assert_eq!(r1.shape_class, Some(7));
    assert_eq!(r1.source, NoticeSource::ImdsV2);
    let expected_deadline = crate::json::parse_rfc3339_unix_ms("2026-11-30T12:02:00Z").unwrap();
    assert_eq!(
        r1.drain_trigger,
        Some(DrainTrigger::SpotReclaimNotice {
            deadline_unix_ms: expected_deadline,
            source: NoticeSource::ImdsV2,
        })
    );
    assert_eq!(
        r1.replacement_demand,
        Some(ReplacementDemand {
            shape_class: 7,
            pool: CapacityPool::Spot,
            count: 1,
            urgent: true,
        })
    );

    // Same interruption arriving via EventBridge must be deduplicated.
    let eb_event = CloudEvent::ReclaimNotice(ReclaimNotice {
        instance_id: CloudInstanceId::new("i-spot-1"),
        worker_id: None,
        action: SpotAction::Terminate,
        deadline_unix_ms: expected_deadline,
        detected_at_unix_ms: 1_796_040_000_000,
        source: NoticeSource::EventBridge,
    });
    assert!(hub.ingest_cloud_event(&eb_event).is_none());
    assert_eq!(hub.total_deduplicated(), 1);

    // Rebalance recommendation for same instance is a distinct kind -> fresh reaction.
    let reb_event = CloudEvent::RebalanceRecommendation(RebalanceRecommendation {
        instance_id: CloudInstanceId::new("i-spot-1"),
        worker_id: None,
        notice_time_unix_ms: 1_796_039_900_000,
        source: NoticeSource::EventBridge,
    });
    let r2 = hub.ingest_cloud_event(&reb_event).expect("fresh rebalance");
    assert!(r2.drain_trigger.is_none());
    assert_eq!(
        r2.replacement_demand,
        Some(ReplacementDemand {
            shape_class: 7,
            pool: CapacityPool::Spot,
            count: 1,
            urgent: false,
        })
    );

    // Bounded retention: inserting a 3rd distinct key evicts the oldest so cache stays at 2.
    let r3 = hub
        .ingest_imds_rebalance_payload(
            99,
            CloudInstanceId::new("i-spot-2"),
            8,
            r#"{"noticeTime":"2026-11-30T12:05:00Z"}"#,
            1_796_040_000_000,
        )
        .expect("parse rebalance")
        .expect("fresh");
    assert_eq!(r3.shape_class, Some(8));
    assert_eq!(hub.dedup_cache_len(), 2);
    assert_eq!(hub.total_reactions(), 3);
}
