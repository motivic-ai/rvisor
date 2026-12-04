use super::*;

#[test]
fn spot_churn_events_never_count_as_failures() {
    let mut ctrl = RolloutController::new(RolloutConfig::default(), [1u8; 32], [2u8; 32])
        .expect("valid config");
    assert_eq!(
        ctrl.observe_event(WorkerEvent::SpotReclaimNotice {
            worker_id: 10,
            deadline_unix_ms: 500_000,
        }),
        EventClassification::SpotChurnNonFailure
    );
    assert_eq!(
        ctrl.observe_event(WorkerEvent::CloudInstanceTerminated {
            worker_id: 10,
            instance_id: CloudInstanceId::new("i-spot-10"),
        }),
        EventClassification::SpotChurnNonFailure
    );
    let summary = ctrl.summary();
    assert_eq!(summary.real_failures, 0);
    assert_eq!(summary.ignored_spot_churn_events, 2);
    assert!(matches!(summary.status, RolloutStatus::InProgress { .. }));
}
