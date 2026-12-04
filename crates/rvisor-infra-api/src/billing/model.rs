//! Public HTTP schema models (`rvisor_http.toml`), debit input records, and billing store
//! configuration.

/// Default page size for `GET /v1/billing/ledger` when `limit` is omitted.
pub const DEFAULT_LEDGER_LIMIT: usize = 50;

/// Maximum page size permitted for `GET /v1/billing/ledger`.
pub const MAX_LEDGER_LIMIT: usize = 500;

/// Tenant billing usage summary matching `BillingUsageSummary` in `rvisor_http.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct BillingUsageSummary {
    pub tenant_id: String,
    pub period_start_unix_ms: u64,
    pub period_end_unix_ms: u64,
    pub cpu_ms: u64,
    pub memory_mib_ms: u64,
    pub gpu_ms: u64,
    pub egress_bytes: u64,
    pub storage_gib_hours: f64,
    pub total_cost_micros: u64,
    pub credit_balance_micros: Option<i64>,
}

/// One debit or credit ledger entry matching `BillingDebitEntry` in `rvisor_http.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct BillingDebitEntry {
    pub id: String,
    pub job_id: Option<String>,
    pub resource: String,
    pub quantity: f64,
    pub unit: String,
    /// Positive for debit, negative for credit/top-up.
    pub amount_micros: i64,
    pub timestamp_unix_ms: u64,
}

/// Paginated ledger response matching `BillingLedgerResponse` in `rvisor_http.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct BillingLedgerResponse {
    pub items: Vec<BillingDebitEntry>,
    pub next_cursor: Option<String>,
}

/// Configuration for [`crate::billing::BillingStoreHandle`].
///
/// Defaults to `enforce_credit_admission: false` so existing deployments and tests without
/// explicit billing configuration continue admitting sandboxes unchanged.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingStoreConfig {
    pub enforce_credit_admission: bool,
}

/// Input payload for recording a tenant resource debit via [`crate::billing::BillingStoreBackend`].
#[derive(Clone, Debug, PartialEq)]
pub struct BillingDebitInput {
    pub amount_micros: i64,
    pub job_id: Option<String>,
    pub resource: String,
    pub quantity: f64,
    pub unit: String,
    pub cpu_ms: u64,
    pub memory_mib_ms: u64,
    pub gpu_ms: u64,
    pub egress_bytes: u64,
    pub storage_gib_hours: f64,
    pub timestamp_unix_ms: u64,
}

impl BillingDebitInput {
    /// Construct a compute debit input with sensible defaults for `resource`, `quantity`, and `unit`.
    pub fn compute(amount_micros: i64, timestamp_unix_ms: u64) -> Self {
        Self {
            amount_micros,
            job_id: None,
            resource: "compute".to_owned(),
            quantity: amount_micros as f64,
            unit: "micro_credits".to_owned(),
            cpu_ms: 0,
            memory_mib_ms: 0,
            gpu_ms: 0,
            egress_bytes: 0,
            storage_gib_hours: 0.0,
            timestamp_unix_ms,
        }
    }
}
