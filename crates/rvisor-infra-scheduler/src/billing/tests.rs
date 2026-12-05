use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_infra_data::DictDebitStatus;
use rvisor_protocol::{Attempt, JobId, PlacementEpoch, RuntimeMaintenanceKind};

use super::*;

fn sample_job(job_num: u64, tenant_id: u64, worker_id: u64) -> ActiveBilledJob {
    ActiveBilledJob {
        job_id: JobId::new(1, job_num),
        tenant_id,
        worker_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        cpu_millis: 1_000,
        memory_mib: 1_024,
        gpu_count: 0,
    }
}

#[test]
fn rate_card_math_handles_zero_ceil_and_overflow_safely() {
    let rates = BillingRateCard {
        micro_credits_per_vcpu_sec: 1_000,
        micro_credits_per_gib_sec: 250,
        micro_credits_per_gpu_sec: 10_000,
        min_debit_micro_credits: 5,
    };

    // Zero elapsed always debits zero.
    assert_eq!(rates.compute_heartbeat_debit(2_000, 4_096, 1, 0), 0);

    // 1 vCPU + 1 GiB + 0 GPU for 1s = 1000 + 250 = 1250.
    assert_eq!(rates.compute_heartbeat_debit(1_000, 1_024, 0, 1_000), 1_250);

    // 2 vCPU + 2 GiB + 1 GPU for 2s = 4000 + 1000 + 20000 = 25000.
    assert_eq!(
        compute_heartbeat_debit(&rates, 2_000, 2_048, 1, 2_000),
        25_000
    );

    // Tiny usage over 1 ms enforces min_debit_micro_credits via ceil floor.
    assert_eq!(rates.compute_heartbeat_debit(1, 0, 0, 1), 5);

    // Huge inputs saturate to i64::MAX without panicking.
    let huge = BillingRateCard {
        micro_credits_per_vcpu_sec: u64::MAX,
        micro_credits_per_gib_sec: u64::MAX,
        micro_credits_per_gpu_sec: u64::MAX,
        min_debit_micro_credits: 1,
    };
    assert_eq!(
        huge.compute_heartbeat_debit(u32::MAX, u32::MAX, u16::MAX, u64::MAX),
        i64::MAX
    );
}

#[test]
fn heartbeat_debit_id_is_deterministic_and_nonzero() {
    let a = heartbeat_debit_id(10, JobId::new(1, 99), Attempt(1), 5_000);
    let b = heartbeat_debit_id(10, JobId::new(1, 99), Attempt(1), 5_000);
    let c = heartbeat_debit_id(10, JobId::new(1, 99), Attempt(1), 6_000);
    assert_eq!(a, b);
    assert_ne!(a, 0);
    assert_ne!(a, c);
}

#[test]
fn heartbeat_billing_zero_crossing_notifies_once_and_terminates_after_grace() {
    let backend = Arc::new(InMemoryQuotaBackend::new());
    let config = QuotaBillingConfig {
        rate_card: BillingRateCard {
            micro_credits_per_vcpu_sec: 1_000,
            micro_credits_per_gib_sec: 0,
            micro_credits_per_gpu_sec: 0,
            min_debit_micro_credits: 1,
        },
        grace_ms: 5_000,
        fail_closed_on_missing_account: true,
    };
    let enforcer = QuotaBillingEnforcer::new(Arc::clone(&backend) as _, config);

    // Seed tenant 7 with 2_500 micro-credits (2.5 vCPU-seconds).
    let top_up = enforcer.top_up_tenant(7, 2_500, 100).expect("top up");
    assert_eq!(top_up.status, DictDebitStatus::Applied);
    assert_eq!(top_up.new_balance, 2_500);
    assert!(enforcer.check_admission(7).is_ok());

    let job1 = sample_job(1, 7, 10);
    let job2 = sample_job(2, 7, 20);
    enforcer.record_job_started(job1, 1_000);
    enforcer.record_job_started(job2, 1_000);

    let t0 = Instant::now();
    // Heartbeat on worker 10 at t=2_000 -> 1s * 1 vCPU = 1_000 debited, 1_500 remaining.
    let rep1 = enforcer
        .process_worker_heartbeat(10, 2_000, &[job1, job2], t0)
        .expect("hb1");
    assert_eq!(rep1.debited_jobs, 1);
    assert!(rep1.actions.is_empty());
    assert_eq!(backend.query_balance(7).unwrap().unwrap().balance, 1_500);

    // Stale/out-of-order heartbeat at t=1_500 is ignored.
    let rep_stale = enforcer
        .process_worker_heartbeat(10, 1_500, &[job1, job2], t0)
        .expect("stale hb");
    assert_eq!(rep_stale.debited_jobs, 0);
    assert_eq!(backend.query_balance(7).unwrap().unwrap().balance, 1_500);

    // Heartbeat on worker 10 at t=4_000 -> 2s * 1 vCPU = 2_000 requested, saturates to 0!
    // Both job1 (worker 10) and job2 (worker 20) must receive NotifyMaintenance.
    let rep2 = enforcer
        .process_worker_heartbeat(10, 4_000, &[job1, job2], t0 + Duration::from_secs(2))
        .expect("hb2");
    assert_eq!(rep2.debited_jobs, 1);
    assert_eq!(rep2.exhausted_tenants, vec![7]);
    assert_eq!(rep2.actions.len(), 2);
    for action in &rep2.actions {
        match action {
            PreemptionAction::NotifyMaintenance { request, .. } => {
                assert_eq!(request.notice.kind, RuntimeMaintenanceKind::Terminate);
                assert_eq!(request.notice.grace_ms, 5_000);
                assert_eq!(
                    request.notice.reason.as_deref(),
                    Some(QUOTA_EXHAUSTED_REASON)
                );
            }
            other => panic!("expected NotifyMaintenance, got {other:?}"),
        }
    }
    assert_eq!(backend.query_balance(7).unwrap().unwrap().balance, 0);
    assert!(enforcer.check_admission(7).is_err());

    // Subsequent heartbeat does NOT double-notify already-notified jobs.
    let rep3 = enforcer
        .process_worker_heartbeat(10, 5_000, &[job1, job2], t0 + Duration::from_secs(3))
        .expect("hb3");
    assert!(rep3.actions.is_empty());

    // Before grace window expires: no Terminate actions.
    assert!(
        enforcer
            .poll_due_terminations(t0 + Duration::from_secs(6))
            .is_empty()
    );

    // Job 2 exits cleanly before grace expiry -> only job 1 receives Terminate!
    enforcer.record_job_exited(job2.job_id, job2.attempt);
    let terms = enforcer.poll_due_terminations(t0 + Duration::from_secs(8));
    assert_eq!(terms.len(), 1);
    match &terms[0] {
        PreemptionAction::Terminate { worker_id, request } => {
            assert_eq!(*worker_id, 10);
            assert_eq!(request.job_id, job1.job_id);
            assert_eq!(request.epoch, job1.epoch);
            assert_eq!(request.grace_ms, 0);
        }
        other => panic!("expected Terminate, got {other:?}"),
    }

    // Top-up clears exhaustion and re-enables admission.
    let topped = enforcer.top_up_tenant(7, 5_000, 200).expect("top up 2");
    assert_eq!(topped.new_balance, 5_000);
    assert!(!enforcer.is_tenant_exhausted(7));
    assert!(enforcer.check_admission(7).is_ok());
}

#[test]
fn replayed_heartbeat_window_is_deduplicated_exact_once_across_restart() {
    let backend = Arc::new(InMemoryQuotaBackend::new());
    let config = QuotaBillingConfig {
        rate_card: BillingRateCard {
            micro_credits_per_vcpu_sec: 1_000,
            micro_credits_per_gib_sec: 0,
            micro_credits_per_gpu_sec: 0,
            min_debit_micro_credits: 1,
        },
        grace_ms: 5_000,
        fail_closed_on_missing_account: false,
    };

    let enforcer_a = QuotaBillingEnforcer::new(Arc::clone(&backend) as _, config);
    enforcer_a.top_up_tenant(42, 10_000, 1).unwrap();
    let job = sample_job(9, 42, 3);
    enforcer_a.record_job_started(job, 1_000);
    let rep_a = enforcer_a
        .process_worker_heartbeat(3, 3_000, &[job], Instant::now())
        .unwrap();
    assert_eq!(rep_a.debited_jobs, 1);
    assert_eq!(rep_a.deduplicated_items, 0);
    assert_eq!(backend.query_balance(42).unwrap().unwrap().balance, 8_000);

    // Simulate scheduler restart replaying the exact same heartbeat window [1_000, 3_000].
    let enforcer_b = QuotaBillingEnforcer::new(Arc::clone(&backend) as _, config);
    enforcer_b.record_job_started(job, 1_000);
    let rep_b = enforcer_b
        .process_worker_heartbeat(3, 3_000, &[job], Instant::now())
        .unwrap();
    assert_eq!(rep_b.debited_jobs, 1);
    assert_eq!(rep_b.deduplicated_items, 1);
    assert_eq!(backend.query_balance(42).unwrap().unwrap().balance, 8_000);
}

#[test]
fn check_admission_cached_never_invokes_backend_query_balance() {
    struct NoQueryBackend {
        inner: InMemoryQuotaBackend,
    }

    impl QuotaDebitBackend for NoQueryBackend {
        fn debit_batch(
            &self,
            items: &[rvisor_infra_data::proto::DictDebitItem],
        ) -> Result<Vec<rvisor_infra_data::proto::DictDebitOutcome>, QuotaDebitError> {
            self.inner.debit_batch(items)
        }

        fn credit_tenant(
            &self,
            tenant_id: rvisor_protocol::ProjectId,
            amount: i64,
            credit_id: u128,
        ) -> Result<rvisor_infra_data::proto::DictDebitOutcome, QuotaDebitError> {
            self.inner.credit_tenant(tenant_id, amount, credit_id)
        }

        fn query_balance(
            &self,
            _tenant_id: rvisor_protocol::ProjectId,
        ) -> Result<Option<rvisor_infra_data::proto::QuotaAccountValue>, QuotaDebitError> {
            panic!("check_admission_cached must never invoke backend.query_balance");
        }
    }

    let backend = Arc::new(NoQueryBackend {
        inner: InMemoryQuotaBackend::new(),
    });
    let config = QuotaBillingConfig {
        rate_card: BillingRateCard {
            micro_credits_per_vcpu_sec: 1_000,
            micro_credits_per_gib_sec: 0,
            micro_credits_per_gpu_sec: 0,
            min_debit_micro_credits: 1,
        },
        grace_ms: 5_000,
        fail_closed_on_missing_account: true,
    };
    let enforcer = QuotaBillingEnforcer::new(backend, config);

    // Fail-closed unknown tenant is denied purely from cache without calling query_balance.
    assert!(enforcer.check_admission_cached(11).is_err());

    // Top-up marks tenant funded in cache.
    enforcer.top_up_tenant(11, 1_000, 1).unwrap();
    assert!(enforcer.check_admission_cached(11).is_ok());

    // Exhausting via heartbeat marks tenant exhausted in cache.
    let job = sample_job(5, 11, 1);
    enforcer.record_job_started(job, 1_000);
    enforcer
        .process_worker_heartbeat(1, 2_000, &[job], Instant::now())
        .unwrap();
    assert!(enforcer.check_admission_cached(11).is_err());
}

#[test]
fn concurrent_job_exit_during_debit_batch_is_not_resurrected_or_preempted() {
    use std::sync::Mutex;

    struct ExitOnDebitBackend {
        inner: InMemoryQuotaBackend,
        on_debit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl QuotaDebitBackend for ExitOnDebitBackend {
        fn debit_batch(
            &self,
            items: &[rvisor_infra_data::proto::DictDebitItem],
        ) -> Result<Vec<rvisor_infra_data::proto::DictDebitOutcome>, QuotaDebitError> {
            if let Some(cb) = self.on_debit.lock().unwrap().take() {
                cb();
            }
            self.inner.debit_batch(items)
        }

        fn credit_tenant(
            &self,
            tenant_id: rvisor_protocol::ProjectId,
            amount: i64,
            credit_id: u128,
        ) -> Result<rvisor_infra_data::proto::DictDebitOutcome, QuotaDebitError> {
            self.inner.credit_tenant(tenant_id, amount, credit_id)
        }

        fn query_balance(
            &self,
            tenant_id: rvisor_protocol::ProjectId,
        ) -> Result<Option<rvisor_infra_data::proto::QuotaAccountValue>, QuotaDebitError> {
            self.inner.query_balance(tenant_id)
        }
    }

    let backend = Arc::new(ExitOnDebitBackend {
        inner: InMemoryQuotaBackend::new(),
        on_debit: Mutex::new(None),
    });
    let config = QuotaBillingConfig {
        rate_card: BillingRateCard {
            micro_credits_per_vcpu_sec: 1_000,
            micro_credits_per_gib_sec: 0,
            micro_credits_per_gpu_sec: 0,
            min_debit_micro_credits: 1,
        },
        grace_ms: 100,
        fail_closed_on_missing_account: false,
    };
    let enforcer = Arc::new(QuotaBillingEnforcer::new(Arc::clone(&backend) as _, config));
    enforcer.top_up_tenant(19, 1_000, 1).unwrap();

    let job_exiting = sample_job(100, 19, 1);
    let job_running = sample_job(101, 19, 2);
    enforcer.record_job_started(job_exiting, 1_000);
    enforcer.record_job_started(job_running, 1_000);

    let enforcer_cb = Arc::clone(&enforcer);
    *backend.on_debit.lock().unwrap() = Some(Box::new(move || {
        enforcer_cb.record_job_exited(job_exiting.job_id, job_exiting.attempt);
    }));

    let t0 = Instant::now();
    let report = enforcer
        .process_worker_heartbeat(1, 2_500, &[job_exiting, job_running], t0)
        .expect("heartbeat succeeds");
    assert_eq!(report.exhausted_tenants, vec![19]);
    // Only the still-running job should be notified; the exited job must not be preempted.
    assert_eq!(report.actions.len(), 1);
    match &report.actions[0] {
        PreemptionAction::NotifyMaintenance { request, .. } => {
            assert_eq!(request.job_id, job_running.job_id);
        }
        other => panic!("expected NotifyMaintenance, got {other:?}"),
    }

    // After grace window, only job_running has a pending termination.
    let due = enforcer.poll_due_terminations(t0 + Duration::from_millis(200));
    assert_eq!(due.len(), 1);
    match &due[0] {
        PreemptionAction::Terminate { request, .. } => {
            assert_eq!(request.job_id, job_running.job_id);
        }
        other => panic!("expected Terminate, got {other:?}"),
    }
}
