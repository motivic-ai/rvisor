//! Heartbeat-driven quota billing enforcer, graceful `NotifyMaintenance` emission,
//! grace-window `TerminateRequest` scheduling, and admission gating.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    DICT_DEBIT_FLAG_SATURATING, DictDebitItem, DictDebitOutcome, DictDebitStatus,
};
use rvisor_protocol::{
    Attempt, JobId, LeaderTerm, LeaseTerm, MaintenanceNoticeRequest, PlacementEpoch, ProjectId,
    RuntimeMaintenanceKind, RuntimeMaintenanceNotice, TerminateRequest, WorkerId,
};

use super::backend::{QuotaDebitBackend, QuotaDebitError};
use super::rates::{BillingRateCard, heartbeat_debit_id, tenant_account_key};
use super::{DEFAULT_QUOTA_GRACE_MS, QUOTA_EXHAUSTED_REASON};

/// Snapshot of an active job billed on worker heartbeats.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ActiveBilledJob {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub worker_id: WorkerId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub gpu_count: u16,
}

/// Control-plane preemption action emitted by [`QuotaBillingEnforcer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PreemptionAction {
    /// Send a graceful `NotifyMaintenance(Terminate, reason="quota_exhausted")` notice
    /// to `worker_id`.
    NotifyMaintenance {
        worker_id: WorkerId,
        request: MaintenanceNoticeRequest,
    },
    /// Grace window elapsed without exit; send a hard `TerminateRequest(grace_ms=0)` to
    /// `worker_id`.
    Terminate {
        worker_id: WorkerId,
        request: TerminateRequest,
    },
}

/// Configuration for [`QuotaBillingEnforcer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QuotaBillingConfig {
    pub rate_card: BillingRateCard,
    pub grace_ms: u32,
    pub fail_closed_on_missing_account: bool,
}

impl Default for QuotaBillingConfig {
    fn default() -> Self {
        Self {
            rate_card: BillingRateCard::default(),
            grace_ms: DEFAULT_QUOTA_GRACE_MS,
            fail_closed_on_missing_account: false,
        }
    }
}

/// Error returned when a tenant is denied new job placement due to quota exhaustion.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QuotaAdmissionDenied {
    pub tenant_id: ProjectId,
    pub balance: Option<i64>,
}

impl fmt::Display for QuotaAdmissionDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.balance {
            Some(bal) => write!(
                f,
                "tenant {} quota exhausted (balance={bal})",
                self.tenant_id
            ),
            None => write!(f, "tenant {} quota account missing", self.tenant_id),
        }
    }
}

impl std::error::Error for QuotaAdmissionDenied {}

/// Summary of a single [`QuotaBillingEnforcer::process_worker_heartbeat`] pass.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HeartbeatBillingReport {
    pub debited_jobs: usize,
    pub deduplicated_items: usize,
    pub exhausted_tenants: Vec<ProjectId>,
    pub actions: Vec<PreemptionAction>,
}

#[derive(Copy, Clone, Debug)]
struct PendingTermination {
    deadline: Instant,
    worker_id: WorkerId,
    job_id: JobId,
    epoch: PlacementEpoch,
}

#[derive(Default)]
struct EnforcerState {
    job_watermarks: HashMap<(JobId, Attempt), u64>,
    exhausted_tenants: HashSet<ProjectId>,
    funded_tenants: HashSet<ProjectId>,
    notified_jobs: HashSet<(JobId, Attempt)>,
    pending_terminations: HashMap<(JobId, Attempt), PendingTermination>,
    in_flight_heartbeats: usize,
    exited_during_heartbeat: HashSet<(JobId, Attempt)>,
}

struct HeartbeatFlightGuard<'a> {
    state: &'a Mutex<EnforcerState>,
}

impl Drop for HeartbeatFlightGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight_heartbeats = state.in_flight_heartbeats.saturating_sub(1);
        if state.in_flight_heartbeats == 0 {
            state.exited_during_heartbeat.clear();
        }
    }
}

/// Live heartbeat-driven billing and quota preemption enforcer.
pub struct QuotaBillingEnforcer {
    backend: Arc<dyn QuotaDebitBackend>,
    config: QuotaBillingConfig,
    state: Mutex<EnforcerState>,
}

impl QuotaBillingEnforcer {
    pub fn new(backend: Arc<dyn QuotaDebitBackend>, config: QuotaBillingConfig) -> Self {
        Self {
            backend,
            config,
            state: Mutex::new(EnforcerState::default()),
        }
    }

    pub fn config(&self) -> QuotaBillingConfig {
        self.config
    }

    pub fn is_tenant_exhausted(&self, tenant_id: ProjectId) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.exhausted_tenants.contains(&tenant_id)
    }

    /// Non-blocking in-memory admission check safe to call while holding the global
    /// scheduler state lock (never performs synchronous backend I/O).
    pub fn check_admission_cached(&self, tenant_id: ProjectId) -> Result<(), QuotaAdmissionDenied> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.exhausted_tenants.contains(&tenant_id) {
            return Err(QuotaAdmissionDenied {
                tenant_id,
                balance: Some(0),
            });
        }
        if self.config.fail_closed_on_missing_account && !state.funded_tenants.contains(&tenant_id)
        {
            return Err(QuotaAdmissionDenied {
                tenant_id,
                balance: None,
            });
        }
        Ok(())
    }

    /// Admission check refusing exhausted tenants and querying the backing ledger when
    /// not already cached as exhausted. Call outside global scheduler state locks.
    pub fn check_admission(&self, tenant_id: ProjectId) -> Result<(), QuotaAdmissionDenied> {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.exhausted_tenants.contains(&tenant_id) {
                return Err(QuotaAdmissionDenied {
                    tenant_id,
                    balance: Some(0),
                });
            }
        }
        match self.backend.query_balance(tenant_id) {
            Ok(Some(acct)) if acct.balance <= 0 => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.funded_tenants.remove(&tenant_id);
                state.exhausted_tenants.insert(tenant_id);
                Err(QuotaAdmissionDenied {
                    tenant_id,
                    balance: Some(acct.balance),
                })
            }
            Ok(Some(_)) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.funded_tenants.insert(tenant_id);
                Ok(())
            }
            Ok(None) if self.config.fail_closed_on_missing_account => Err(QuotaAdmissionDenied {
                tenant_id,
                balance: None,
            }),
            Ok(None) | Err(_) => Ok(()),
        }
    }

    /// Seed the initial billing watermark for a newly started job attempt.
    pub fn record_job_started(&self, job: ActiveBilledJob, started_at_ms: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (job.job_id, job.attempt);
        state.exited_during_heartbeat.remove(&key);
        state
            .job_watermarks
            .entry(key)
            .and_modify(|prev| {
                if started_at_ms > *prev {
                    *prev = started_at_ms;
                }
            })
            .or_insert(started_at_ms);
    }

    /// Clear billing watermark, notification guard, and pending grace termination for an
    /// exited job attempt.
    pub fn record_job_exited(&self, job_id: JobId, attempt: Attempt) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt);
        state.job_watermarks.remove(&key);
        state.notified_jobs.remove(&key);
        state.pending_terminations.remove(&key);
        if state.in_flight_heartbeats > 0 {
            state.exited_during_heartbeat.insert(key);
        }
    }

    /// Bill all active jobs hosted on `worker_id` for elapsed time up to `observed_at_ms`
    /// in one batched `DictDebit` call, and emit `PreemptionAction::NotifyMaintenance`
    /// for every active job in `active_jobs` belonging to an exhausted tenant.
    pub fn process_worker_heartbeat(
        &self,
        worker_id: WorkerId,
        observed_at_ms: u64,
        active_jobs: &[ActiveBilledJob],
        now: Instant,
    ) -> Result<HeartbeatBillingReport, QuotaDebitError> {
        let mut items: Vec<DictDebitItem> = Vec::new();
        let mut billed_jobs: Vec<ActiveBilledJob> = Vec::new();

        let _flight_guard = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight_heartbeats += 1;
            for job in active_jobs {
                if job.worker_id != worker_id {
                    continue;
                }
                let key = (job.job_id, job.attempt);
                let Some(&prev_ms) = state.job_watermarks.get(&key) else {
                    state.job_watermarks.insert(key, observed_at_ms);
                    continue;
                };
                if observed_at_ms <= prev_ms {
                    continue;
                }
                let elapsed_ms = observed_at_ms - prev_ms;
                let amount = self.config.rate_card.compute_heartbeat_debit(
                    job.cpu_millis,
                    job.memory_mib,
                    job.gpu_count,
                    elapsed_ms,
                );
                if amount <= 0 {
                    state.job_watermarks.insert(key, observed_at_ms);
                    continue;
                }
                items.push(DictDebitItem {
                    account_key: tenant_account_key(job.tenant_id),
                    amount,
                    floor: 0,
                    debit_id: heartbeat_debit_id(
                        job.tenant_id,
                        job.job_id,
                        job.attempt,
                        observed_at_ms,
                    ),
                    flags: DICT_DEBIT_FLAG_SATURATING,
                });
                billed_jobs.push(*job);
            }
            HeartbeatFlightGuard { state: &self.state }
        };

        let outcomes = if items.is_empty() {
            Vec::new()
        } else {
            self.backend.debit_batch(&items)?
        };

        let mut report = HeartbeatBillingReport {
            debited_jobs: billed_jobs.len(),
            ..HeartbeatBillingReport::default()
        };

        let mut newly_exhausted: HashSet<ProjectId> = HashSet::new();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (job, outcome) in billed_jobs.iter().zip(outcomes.iter()) {
            let key = (job.job_id, job.attempt);
            if !state.exited_during_heartbeat.contains(&key)
                && let Some(prev) = state.job_watermarks.get_mut(&key)
                && observed_at_ms > *prev
            {
                *prev = observed_at_ms;
            }

            if outcome.deduplicated {
                report.deduplicated_items += 1;
            }
            let is_exhausted = outcome.crossed_floor
                || outcome.exhausted
                || (outcome.status == DictDebitStatus::Missing
                    && self.config.fail_closed_on_missing_account);
            if is_exhausted {
                state.funded_tenants.remove(&job.tenant_id);
                state.exhausted_tenants.insert(job.tenant_id);
                if newly_exhausted.insert(job.tenant_id) {
                    report.exhausted_tenants.push(job.tenant_id);
                }
            } else if outcome.status == DictDebitStatus::Applied && outcome.new_balance > 0 {
                state.funded_tenants.insert(job.tenant_id);
            }
        }

        let grace_duration = Duration::from_millis(u64::from(self.config.grace_ms));
        let deadline = now + grace_duration;
        for job in active_jobs {
            if !state.exhausted_tenants.contains(&job.tenant_id) {
                continue;
            }
            let key = (job.job_id, job.attempt);
            if state.exited_during_heartbeat.contains(&key) {
                continue;
            }
            if !state.notified_jobs.insert(key) {
                continue;
            }
            let notice = RuntimeMaintenanceNotice {
                id: format!("quota-{}-{}", job.job_id, job.attempt.0),
                kind: RuntimeMaintenanceKind::Terminate,
                grace_ms: self.config.grace_ms,
                reason: Some(QUOTA_EXHAUSTED_REASON.to_owned()),
            };
            report.actions.push(PreemptionAction::NotifyMaintenance {
                worker_id: job.worker_id,
                request: MaintenanceNoticeRequest {
                    job_id: job.job_id,
                    attempt: job.attempt,
                    epoch: job.epoch,
                    notice,
                },
            });
            state.pending_terminations.insert(
                key,
                PendingTermination {
                    deadline,
                    worker_id: job.worker_id,
                    job_id: job.job_id,
                    epoch: job.epoch,
                },
            );
        }

        Ok(report)
    }

    /// Drain any notified jobs whose grace window has elapsed at `now` and return hard
    /// `TerminateRequest(grace_ms = 0)` actions.
    pub fn poll_due_terminations(&self, now: Instant) -> Vec<PreemptionAction> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let due_keys: Vec<(JobId, Attempt)> = state
            .pending_terminations
            .iter()
            .filter_map(|(&key, pending)| (now >= pending.deadline).then_some(key))
            .collect();
        let mut actions = Vec::with_capacity(due_keys.len());
        for key in due_keys {
            if let Some(pending) = state.pending_terminations.remove(&key) {
                actions.push(PreemptionAction::Terminate {
                    worker_id: pending.worker_id,
                    request: TerminateRequest {
                        leader_term: LeaderTerm(0),
                        lease_term: LeaseTerm(0),
                        job_id: pending.job_id,
                        epoch: pending.epoch,
                        grace_ms: 0,
                    },
                });
            }
        }
        actions
    }

    /// Credit `tenant_id` via `DictDebit` (`amount > 0`) and clear its exhausted flag if
    /// the resulting balance is strictly positive.
    pub fn top_up_tenant(
        &self,
        tenant_id: ProjectId,
        amount: i64,
        credit_id: u128,
    ) -> Result<DictDebitOutcome, QuotaDebitError> {
        let outcome = self.backend.credit_tenant(tenant_id, amount, credit_id)?;
        if outcome.status == DictDebitStatus::Applied && outcome.new_balance > 0 {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.exhausted_tenants.remove(&tenant_id);
            state.funded_tenants.insert(tenant_id);
        }
        Ok(outcome)
    }
}
