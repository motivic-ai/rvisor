use super::*;

#[test]
fn exposure_budget_and_maintenance_line_formatting() {
    let budget = ExposureBudget {
        dirty_bytes: 500 * 1024 * 1024,
        drain_rate_bytes_per_sec: 100 * 1024 * 1024,
        notice_ms: 120_000,
        reserve_ms: 10_000,
    };
    assert_eq!(budget.max_exposure_bytes(), 11_000 * 1024 * 1024);
    assert!(budget.within_invariant());
    assert_eq!(budget.estimated_upload_ms(500 * 1024 * 1024), 5_000);

    let notice = MaintenanceNotice {
        event_id: 42,
        kind: MaintenanceKind::Migrate,
        deadline_unix_ms: 200_000,
    };
    assert_eq!(notice.format_line(80_000), "42 migrate 120000");
}

fn sample_job(
    runtime: JobRuntime,
    tier: JobTier,
    preemption_outcome: PreemptionOutcome,
    checkpointable: bool,
) -> HostedJob {
    HostedJob {
        job_id: JobId::new(0, 1),
        tenant_id: 1,
        shape_class: 1,
        hardware: None,
        runtime,
        tier,
        preemption_outcome,
        epoch: PlacementEpoch(1),
        cpu_millis: 1000,
        memory_mib: 512,
        dirty_bytes: 0,
        checkpointable,
        warden_build_digest: [0u8; 32],
        last_committed_pass: None,
        pass_interval_ms: 10_000,
        region_pinned: false,
    }
}

#[test]
fn bare_and_vivid_runtimes_always_terminate_regardless_of_tier() {
    for runtime in [JobRuntime::Bare, JobRuntime::Vivid] {
        for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
            for outcome in [
                PreemptionOutcome::Move,
                PreemptionOutcome::Stop,
                PreemptionOutcome::Terminate,
            ] {
                for checkpointable in [true, false] {
                    let job = sample_job(runtime, tier, outcome, checkpointable);
                    assert_eq!(
                        job.effective_outcome(),
                        PreemptionOutcome::Terminate,
                        "{runtime:?} job with tier={tier:?} outcome={outcome:?} must always terminate"
                    );
                }
            }
        }
    }
}

#[test]
fn rvisor_runtime_effective_outcome_by_tier_and_checkpointability() {
    // OnDemand always takes Move under Rvisor.
    for outcome in [
        PreemptionOutcome::Move,
        PreemptionOutcome::Stop,
        PreemptionOutcome::Terminate,
    ] {
        for checkpointable in [true, false] {
            let job = sample_job(
                JobRuntime::Rvisor,
                JobTier::OnDemand,
                outcome,
                checkpointable,
            );
            assert_eq!(job.effective_outcome(), PreemptionOutcome::Move);
        }
    }

    // Spot and Batch honor preemption_outcome when checkpointable, else Terminate.
    for tier in [JobTier::Spot, JobTier::Batch] {
        for outcome in [
            PreemptionOutcome::Move,
            PreemptionOutcome::Stop,
            PreemptionOutcome::Terminate,
        ] {
            let cp = sample_job(JobRuntime::Rvisor, tier, outcome, true);
            assert_eq!(cp.effective_outcome(), outcome);

            let non_cp = sample_job(JobRuntime::Rvisor, tier, outcome, false);
            assert_eq!(non_cp.effective_outcome(), PreemptionOutcome::Terminate);
        }
    }
}
