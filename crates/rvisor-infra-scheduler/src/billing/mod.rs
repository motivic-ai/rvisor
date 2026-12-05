//! Live heartbeat-driven billing, quota debit via `rvisor-infra-data` (`Opcode::DictDebit`),
//! and graceful `NotifyMaintenance(reason="quota_exhausted")` preemption (`#2903`).

mod backend;
mod enforcer;
mod rates;

#[cfg(test)]
mod tests;

/// Canonical single-token maintenance notice reason emitted when a tenant exhausts quota.
pub const QUOTA_EXHAUSTED_REASON: &str = "quota_exhausted";

/// Default grace period in milliseconds between `NotifyMaintenance(Terminate)` and hard
/// `TerminateRequest(grace_ms = 0)` enforcement.
pub const DEFAULT_QUOTA_GRACE_MS: u32 = 5_000;

pub use backend::{
    DEFAULT_BILLING_DICT, DEFAULT_BILLING_NAMESPACE, DataClientQuotaBackend, InMemoryQuotaBackend,
    QuotaDebitBackend, QuotaDebitError,
};
pub use enforcer::{
    ActiveBilledJob, HeartbeatBillingReport, PreemptionAction, QuotaAdmissionDenied,
    QuotaBillingConfig, QuotaBillingEnforcer,
};
pub use rates::{BillingRateCard, compute_heartbeat_debit, heartbeat_debit_id, tenant_account_key};
