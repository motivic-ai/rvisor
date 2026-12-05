//! Billing store backend trait, in-memory reference store, and `rvisor-infra-data`
//! `Opcode::DictDebit` (`0x030B`) store.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use rvisor_infra_data::{
    CreateOrOpenReq, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING, DataClient,
    DictDebitItem, DictDebitOutcome, DictDebitStatus, ObjectKind, QuotaAccountValue,
};
use rvisor_protocol::ProjectId;

use super::model::{
    BillingDebitEntry, BillingDebitInput, BillingLedgerResponse, BillingStoreConfig,
    BillingUsageSummary, MAX_LEDGER_LIMIT,
};

/// Default `rvisor-infra-data` namespace for control-plane billing quota dicts.
pub const DEFAULT_BILLING_NAMESPACE: &str = "rvisor.control";

/// Default `rvisor-infra-data` dict name for tenant quota balances.
pub const DEFAULT_BILLING_DICT: &str = "rvisor.billing.quotas";

/// Default bounded number of ledger entries retained per tenant.
pub const DEFAULT_MAX_LEDGER_ENTRIES_PER_TENANT: usize = 4096;

/// Canonical `Dict` account key for a tenant's quota balance (`"tenant:<id>"`).
///
/// Matches `rvisor_infra_scheduler::billing::tenant_account_key` verbatim so API admission
/// checks, internal top-ups/debits, and scheduler heartbeat enforcement share one ledger key.
pub fn tenant_account_key(tenant_id: ProjectId) -> Vec<u8> {
    format!("tenant:{tenant_id}").into_bytes()
}

/// Errors returned by [`BillingStoreBackend`] implementations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BillingStoreError {
    InvalidArgument(String),
    Backend(String),
}

impl fmt::Display for BillingStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(msg) | Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for BillingStoreError {}

/// Pluggable storage backend for tenant quota balances, debit ledger, and usage summaries.
pub trait BillingStoreBackend: Send + Sync {
    /// Credit `amount_micros > 0` micro-credits to `tenant_id` (creating the account if absent).
    fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount_micros: i64,
        credit_id: u128,
        now_ms: u64,
    ) -> Result<QuotaAccountValue, BillingStoreError>;

    /// Apply a saturating `DictDebit` (`floor = 0`) for `tenant_id` and append to the tenant's
    /// bounded debit ledger and usage counters when newly applied.
    fn record_debit(
        &self,
        tenant_id: ProjectId,
        entry: BillingDebitInput,
        debit_id: u128,
    ) -> Result<DictDebitOutcome, BillingStoreError>;

    /// Query the live quota account balance for `tenant_id`, if an account exists.
    fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, BillingStoreError>;

    /// Compute a tenant usage summary over `[start_unix_ms, end_unix_ms]`.
    fn usage_summary(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<BillingUsageSummary, BillingStoreError>;

    /// List paginated debit/credit ledger entries for `tenant_id`.
    fn list_ledger(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<BillingLedgerResponse, BillingStoreError>;
}

/// Thread-safe, cheaply cloneable handle wrapping any [`BillingStoreBackend`] alongside
/// admission enforcement configuration.
#[derive(Clone)]
pub struct BillingStoreHandle {
    backend: Arc<dyn BillingStoreBackend>,
    config: BillingStoreConfig,
}

impl BillingStoreHandle {
    /// Wrap a concrete [`BillingStoreBackend`] with credit admission enforcement disabled.
    pub fn new<B: BillingStoreBackend + 'static>(backend: B) -> Self {
        Self::with_config(backend, BillingStoreConfig::default())
    }

    /// Wrap a concrete [`BillingStoreBackend`] with an explicit [`BillingStoreConfig`].
    pub fn with_config<B: BillingStoreBackend + 'static>(
        backend: B,
        config: BillingStoreConfig,
    ) -> Self {
        Self {
            backend: Arc::new(backend),
            config,
        }
    }

    /// Wrap an already-allocated `Arc<dyn BillingStoreBackend>`.
    pub fn from_arc(backend: Arc<dyn BillingStoreBackend>, config: BillingStoreConfig) -> Self {
        Self { backend, config }
    }

    /// Construct a default in-memory billing store with credit admission enforcement disabled.
    pub fn in_memory() -> Self {
        Self::new(InMemoryBillingStore::new())
    }

    /// Construct an in-memory billing store with credit admission enforcement enabled.
    pub fn in_memory_enforced() -> Self {
        Self::with_config(
            InMemoryBillingStore::new(),
            BillingStoreConfig {
                enforce_credit_admission: true,
            },
        )
    }

    /// Return a copy of this handle with `enforce_credit_admission` set to `enforce`.
    pub fn with_enforce_credit_admission(mut self, enforce: bool) -> Self {
        self.config.enforce_credit_admission = enforce;
        self
    }

    /// Returns `true` when sandbox creation enforces positive tenant credit balance.
    pub fn enforce_credit_admission(&self) -> bool {
        self.config.enforce_credit_admission
    }

    /// Check whether `tenant_id` is admitted to create new sandboxes under the configured
    /// credit balance policy.
    ///
    /// Returns `Ok(())` when enforcement is disabled or the tenant has `balance > 0`.
    /// Returns `Err(Some(balance))` when enforced and `balance <= 0`, or `Err(None)` when
    /// enforced and the tenant has no account yet (or the backend is unavailable, fail-closed).
    pub fn check_credit_admission(&self, tenant_id: ProjectId) -> Result<(), Option<i64>> {
        if !self.config.enforce_credit_admission {
            return Ok(());
        }
        match self.backend.query_balance(tenant_id) {
            Ok(Some(acct)) if acct.balance > 0 => Ok(()),
            Ok(Some(acct)) => Err(Some(acct.balance)),
            Ok(None) | Err(_) => Err(None),
        }
    }

    pub fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount_micros: i64,
        credit_id: u128,
        now_ms: u64,
    ) -> Result<QuotaAccountValue, BillingStoreError> {
        self.backend
            .credit_tenant(tenant_id, amount_micros, credit_id, now_ms)
    }

    pub fn record_debit(
        &self,
        tenant_id: ProjectId,
        entry: BillingDebitInput,
        debit_id: u128,
    ) -> Result<DictDebitOutcome, BillingStoreError> {
        self.backend.record_debit(tenant_id, entry, debit_id)
    }

    pub fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, BillingStoreError> {
        self.backend.query_balance(tenant_id)
    }

    pub fn usage_summary(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<BillingUsageSummary, BillingStoreError> {
        self.backend
            .usage_summary(tenant_id, start_unix_ms, end_unix_ms, now_ms)
    }

    pub fn list_ledger(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<BillingLedgerResponse, BillingStoreError> {
        self.backend
            .list_ledger(tenant_id, start_unix_ms, end_unix_ms, cursor, limit)
    }
}

impl Default for BillingStoreHandle {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl fmt::Debug for BillingStoreHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BillingStoreHandle")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct LedgerRecord {
    seq: u64,
    entry: BillingDebitEntry,
    cpu_ms: u64,
    memory_mib_ms: u64,
    gpu_ms: u64,
    egress_bytes: u64,
    storage_gib_hours: f64,
}

#[derive(Default)]
struct TenantLedger {
    next_seq: u64,
    records: VecDeque<LedgerRecord>,
}

struct LedgerBook {
    max_entries_per_tenant: usize,
    tenants: HashMap<ProjectId, TenantLedger>,
}

impl LedgerBook {
    fn new(max_entries_per_tenant: usize) -> Self {
        Self {
            max_entries_per_tenant: max_entries_per_tenant.max(1),
            tenants: HashMap::new(),
        }
    }

    fn append_credit(&mut self, tenant_id: ProjectId, amount_micros: i64, now_ms: u64) {
        let ledger = self.tenants.entry(tenant_id).or_default();
        ledger.next_seq = ledger.next_seq.saturating_add(1);
        let seq = ledger.next_seq;
        let rec = LedgerRecord {
            seq,
            entry: BillingDebitEntry {
                id: format!("credit-{seq}"),
                job_id: None,
                resource: "credit".to_owned(),
                quantity: amount_micros as f64,
                unit: "micro_credits".to_owned(),
                amount_micros: -amount_micros,
                timestamp_unix_ms: now_ms,
            },
            cpu_ms: 0,
            memory_mib_ms: 0,
            gpu_ms: 0,
            egress_bytes: 0,
            storage_gib_hours: 0.0,
        };
        if ledger.records.len() >= self.max_entries_per_tenant {
            ledger.records.pop_front();
        }
        ledger.records.push_back(rec);
    }

    fn append_debit(
        &mut self,
        tenant_id: ProjectId,
        input: BillingDebitInput,
        actual_debited: i64,
    ) {
        let ledger = self.tenants.entry(tenant_id).or_default();
        ledger.next_seq = ledger.next_seq.saturating_add(1);
        let seq = ledger.next_seq;
        let rec = LedgerRecord {
            seq,
            entry: BillingDebitEntry {
                id: format!("debit-{seq}"),
                job_id: input.job_id,
                resource: input.resource,
                quantity: input.quantity,
                unit: input.unit,
                amount_micros: actual_debited,
                timestamp_unix_ms: input.timestamp_unix_ms,
            },
            cpu_ms: input.cpu_ms,
            memory_mib_ms: input.memory_mib_ms,
            gpu_ms: input.gpu_ms,
            egress_bytes: input.egress_bytes,
            storage_gib_hours: input.storage_gib_hours,
        };
        if ledger.records.len() >= self.max_entries_per_tenant {
            ledger.records.pop_front();
        }
        ledger.records.push_back(rec);
    }

    fn usage_summary(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        now_ms: u64,
        credit_balance_micros: Option<i64>,
    ) -> Result<BillingUsageSummary, BillingStoreError> {
        validate_time_range(start_unix_ms, end_unix_ms)?;

        let mut cpu_ms = 0u64;
        let mut memory_mib_ms = 0u64;
        let mut gpu_ms = 0u64;
        let mut egress_bytes = 0u64;
        let mut storage_gib_hours = 0.0f64;
        let mut total_cost_micros = 0u64;

        if let Some(ledger) = self.tenants.get(&tenant_id) {
            for rec in &ledger.records {
                if !in_time_window(rec.entry.timestamp_unix_ms, start_unix_ms, end_unix_ms) {
                    continue;
                }
                cpu_ms = cpu_ms.saturating_add(rec.cpu_ms);
                memory_mib_ms = memory_mib_ms.saturating_add(rec.memory_mib_ms);
                gpu_ms = gpu_ms.saturating_add(rec.gpu_ms);
                egress_bytes = egress_bytes.saturating_add(rec.egress_bytes);
                storage_gib_hours += rec.storage_gib_hours;
                if let Ok(cost) = u64::try_from(rec.entry.amount_micros) {
                    total_cost_micros = total_cost_micros.saturating_add(cost);
                }
            }
        }

        Ok(BillingUsageSummary {
            tenant_id: tenant_id.to_string(),
            period_start_unix_ms: start_unix_ms.unwrap_or(0),
            period_end_unix_ms: end_unix_ms.unwrap_or(now_ms),
            cpu_ms,
            memory_mib_ms,
            gpu_ms,
            egress_bytes,
            storage_gib_hours,
            total_cost_micros,
            credit_balance_micros,
        })
    }

    fn list_ledger(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<BillingLedgerResponse, BillingStoreError> {
        validate_time_range(start_unix_ms, end_unix_ms)?;
        if limit == 0 || limit > MAX_LEDGER_LIMIT {
            return Err(BillingStoreError::InvalidArgument(format!(
                "ledger `limit` must be in 1..={MAX_LEDGER_LIMIT}"
            )));
        }
        let cursor_seq = match cursor {
            Some(raw) if !raw.is_empty() => Some(raw.parse::<u64>().map_err(|_| {
                BillingStoreError::InvalidArgument(format!("invalid ledger cursor `{raw}`"))
            })?),
            _ => None,
        };

        let Some(ledger) = self.tenants.get(&tenant_id) else {
            return Ok(BillingLedgerResponse {
                items: Vec::new(),
                next_cursor: None,
            });
        };

        let mut matched: Vec<(u64, BillingDebitEntry)> = Vec::with_capacity(limit + 1);
        for rec in &ledger.records {
            if let Some(after) = cursor_seq
                && rec.seq <= after
            {
                continue;
            }
            if !in_time_window(rec.entry.timestamp_unix_ms, start_unix_ms, end_unix_ms) {
                continue;
            }
            matched.push((rec.seq, rec.entry.clone()));
            if matched.len() > limit {
                break;
            }
        }

        let has_more = matched.len() > limit;
        if has_more {
            matched.pop();
        }
        let next_cursor = if has_more {
            matched.last().map(|(seq, _)| seq.to_string())
        } else {
            None
        };
        let items = matched.into_iter().map(|(_, entry)| entry).collect();

        Ok(BillingLedgerResponse { items, next_cursor })
    }
}

fn validate_tenant_id(tenant_id: ProjectId) -> Result<(), BillingStoreError> {
    if tenant_id == 0 {
        return Err(BillingStoreError::InvalidArgument(
            "`tenant_id` must be non-zero".to_owned(),
        ));
    }
    Ok(())
}

fn validate_credit_amount(amount_micros: i64) -> Result<i64, BillingStoreError> {
    if amount_micros <= 0 {
        return Err(BillingStoreError::InvalidArgument(
            "`amount_micros` must be > 0".to_owned(),
        ));
    }
    amount_micros.checked_neg().ok_or_else(|| {
        BillingStoreError::InvalidArgument("`amount_micros` is out of range".to_owned())
    })
}

fn validate_debit_input(entry: &BillingDebitInput) -> Result<(), BillingStoreError> {
    if entry.amount_micros <= 0 {
        return Err(BillingStoreError::InvalidArgument(
            "`amount_micros` must be > 0".to_owned(),
        ));
    }
    if entry.resource.trim().is_empty() {
        return Err(BillingStoreError::InvalidArgument(
            "`resource` must not be empty".to_owned(),
        ));
    }
    if entry.unit.trim().is_empty() {
        return Err(BillingStoreError::InvalidArgument(
            "`unit` must not be empty".to_owned(),
        ));
    }
    if !entry.quantity.is_finite() || entry.quantity < 0.0 {
        return Err(BillingStoreError::InvalidArgument(
            "`quantity` must be a finite non-negative number".to_owned(),
        ));
    }
    if !entry.storage_gib_hours.is_finite() || entry.storage_gib_hours < 0.0 {
        return Err(BillingStoreError::InvalidArgument(
            "`storage_gib_hours` must be a finite non-negative number".to_owned(),
        ));
    }
    Ok(())
}

fn validate_time_range(
    start_unix_ms: Option<u64>,
    end_unix_ms: Option<u64>,
) -> Result<(), BillingStoreError> {
    if let (Some(start), Some(end)) = (start_unix_ms, end_unix_ms)
        && start > end
    {
        return Err(BillingStoreError::InvalidArgument(
            "`start_unix_ms` must be <= `end_unix_ms`".to_owned(),
        ));
    }
    Ok(())
}

fn in_time_window(ts: u64, start_unix_ms: Option<u64>, end_unix_ms: Option<u64>) -> bool {
    start_unix_ms.is_none_or(|s| ts >= s) && end_unix_ms.is_none_or(|e| ts <= e)
}

struct InMemoryBillingState {
    accounts: HashMap<Vec<u8>, QuotaAccountValue>,
    dedup: HashMap<(Vec<u8>, u128), DictDebitOutcome>,
    ledger: LedgerBook,
}

/// Thread-safe in-memory [`BillingStoreBackend`] implementing exact `Opcode::DictDebit`
/// semantics (`floor = 0`, saturating debits, exact-once `debit_id` dedup) plus bounded
/// per-tenant ledger history and usage aggregation.
pub struct InMemoryBillingStore {
    state: Mutex<InMemoryBillingState>,
}

impl InMemoryBillingStore {
    /// Construct an empty in-memory billing store with [`DEFAULT_MAX_LEDGER_ENTRIES_PER_TENANT`].
    pub fn new() -> Self {
        Self::with_max_ledger_entries_per_tenant(DEFAULT_MAX_LEDGER_ENTRIES_PER_TENANT)
    }

    /// Construct an empty in-memory billing store with a custom per-tenant ledger history cap.
    pub fn with_max_ledger_entries_per_tenant(max_entries: usize) -> Self {
        Self {
            state: Mutex::new(InMemoryBillingState {
                accounts: HashMap::new(),
                dedup: HashMap::new(),
                ledger: LedgerBook::new(max_entries),
            }),
        }
    }
}

impl Default for InMemoryBillingStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for InMemoryBillingStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accounts
            .len();
        f.debug_struct("InMemoryBillingStore")
            .field("account_count", &count)
            .finish()
    }
}

impl BillingStoreBackend for InMemoryBillingStore {
    fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount_micros: i64,
        credit_id: u128,
        now_ms: u64,
    ) -> Result<QuotaAccountValue, BillingStoreError> {
        validate_tenant_id(tenant_id)?;
        let _ = validate_credit_amount(amount_micros)?;

        let key = tenant_account_key(tenant_id);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if credit_id != 0
            && let Some(cached) = guard.dedup.get(&(key.clone(), credit_id))
        {
            return Ok(QuotaAccountValue::new(
                cached.new_balance,
                cached.total_debited,
            ));
        }

        let prev = guard.accounts.get(&key).copied().unwrap_or_default();
        let new_balance = prev.balance.checked_add(amount_micros).ok_or_else(|| {
            BillingStoreError::InvalidArgument("credit balance overflow".to_owned())
        })?;
        let updated = QuotaAccountValue::new(new_balance, prev.total_debited);
        guard.accounts.insert(key.clone(), updated);

        let outcome = DictDebitOutcome {
            status: DictDebitStatus::Applied,
            deduplicated: false,
            crossed_floor: false,
            exhausted: new_balance <= 0,
            prev_balance: prev.balance,
            new_balance,
            actual_debited: 0,
            total_debited: prev.total_debited,
        };
        if credit_id != 0 {
            guard.dedup.insert((key, credit_id), outcome);
        }
        guard.ledger.append_credit(tenant_id, amount_micros, now_ms);
        Ok(updated)
    }

    fn record_debit(
        &self,
        tenant_id: ProjectId,
        entry: BillingDebitInput,
        debit_id: u128,
    ) -> Result<DictDebitOutcome, BillingStoreError> {
        validate_tenant_id(tenant_id)?;
        validate_debit_input(&entry)?;

        let key = tenant_account_key(tenant_id);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if debit_id != 0
            && let Some(&cached) = guard.dedup.get(&(key.clone(), debit_id))
        {
            return Ok(DictDebitOutcome {
                deduplicated: true,
                ..cached
            });
        }

        let prev = guard.accounts.get(&key).copied().unwrap_or_default();
        let (new_balance, actual_debited, crossed_floor) = if prev.balance <= 0 {
            (prev.balance, 0, false)
        } else {
            let actual = entry.amount_micros.min(prev.balance);
            let next = prev.balance - actual;
            (next, actual, next <= 0)
        };
        let actual_u64 = u64::try_from(actual_debited).unwrap_or(0);
        let Some(new_total_debited) = prev.total_debited.checked_add(actual_u64) else {
            return Ok(DictDebitOutcome {
                status: DictDebitStatus::Overflow,
                deduplicated: false,
                crossed_floor: false,
                exhausted: prev.balance <= 0,
                prev_balance: prev.balance,
                new_balance: prev.balance,
                actual_debited: 0,
                total_debited: prev.total_debited,
            });
        };

        let updated = QuotaAccountValue::new(new_balance, new_total_debited);
        guard.accounts.insert(key.clone(), updated);

        let outcome = DictDebitOutcome {
            status: DictDebitStatus::Applied,
            deduplicated: false,
            crossed_floor,
            exhausted: new_balance <= 0,
            prev_balance: prev.balance,
            new_balance,
            actual_debited,
            total_debited: new_total_debited,
        };
        if debit_id != 0 {
            guard.dedup.insert((key, debit_id), outcome);
        }
        guard.ledger.append_debit(tenant_id, entry, actual_debited);
        Ok(outcome)
    }

    fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, BillingStoreError> {
        let key = tenant_account_key(tenant_id);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.accounts.get(&key).copied())
    }

    fn usage_summary(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<BillingUsageSummary, BillingStoreError> {
        let key = tenant_account_key(tenant_id);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let balance = guard.accounts.get(&key).map(|a| a.balance);
        guard
            .ledger
            .usage_summary(tenant_id, start_unix_ms, end_unix_ms, now_ms, balance)
    }

    fn list_ledger(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<BillingLedgerResponse, BillingStoreError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .ledger
            .list_ledger(tenant_id, start_unix_ms, end_unix_ms, cursor, limit)
    }
}

/// Durable [`BillingStoreBackend`] backed by a real `rvisor-infra-data` [`DataClient`]
/// executing `Opcode::DictDebit` (`0x030B`) on a `Dict` under canonical key `"tenant:<id>"`,
/// paired with bounded per-tenant ledger tracking.
pub struct DataClientBillingStore {
    client: Mutex<DataClient>,
    object_id: u64,
    durable: bool,
    ledger: Mutex<LedgerBook>,
}

impl DataClientBillingStore {
    /// Open or create the billing quota `Dict` named `dict_name` in [`DEFAULT_BILLING_NAMESPACE`].
    pub fn open_or_create(client: DataClient, dict_name: &str) -> Result<Self, BillingStoreError> {
        Self::open_or_create_in_namespace(client, DEFAULT_BILLING_NAMESPACE, dict_name)
    }

    /// Open or create the billing quota `Dict` named `dict_name` in `namespace`.
    pub fn open_or_create_in_namespace(
        mut client: DataClient,
        namespace: &str,
        dict_name: &str,
    ) -> Result<Self, BillingStoreError> {
        let mut req = CreateOrOpenReq::named(ObjectKind::Dict, namespace, dict_name);
        req.durable_default = true;
        let resp = client
            .create_or_open(&req)
            .map_err(|e| BillingStoreError::Backend(format!("open billing quotas dict: {e}")))?;
        Ok(Self::from_object_id(client, resp.object_id, true))
    }

    /// Wrap an already-opened `Dict` `object_id` on `client`.
    pub fn from_object_id(client: DataClient, object_id: u64, durable: bool) -> Self {
        Self {
            client: Mutex::new(client),
            object_id,
            durable,
            ledger: Mutex::new(LedgerBook::new(DEFAULT_MAX_LEDGER_ENTRIES_PER_TENANT)),
        }
    }

    /// Override the maximum number of ledger entries retained per tenant.
    pub fn with_max_ledger_entries_per_tenant(self, max_entries: usize) -> Self {
        {
            let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
            ledger.max_entries_per_tenant = max_entries.max(1);
        }
        self
    }

    /// Return the underlying `rvisor-infra-data` `Dict` object ID.
    pub fn object_id(&self) -> u64 {
        self.object_id
    }

    fn execute_single_debit(
        &self,
        item: DictDebitItem,
        durable: bool,
    ) -> Result<DictDebitOutcome, BillingStoreError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let resp = client
            .dict_debit(self.object_id, &[item], durable)
            .map_err(|e| BillingStoreError::Backend(format!("dict_debit failed: {e}")))?;
        resp.outcomes.first().copied().ok_or_else(|| {
            BillingStoreError::Backend("dict_debit returned empty outcomes".to_owned())
        })
    }
}

impl fmt::Debug for DataClientBillingStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataClientBillingStore")
            .field("object_id", &self.object_id)
            .field("durable", &self.durable)
            .finish_non_exhaustive()
    }
}

impl BillingStoreBackend for DataClientBillingStore {
    fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount_micros: i64,
        credit_id: u128,
        now_ms: u64,
    ) -> Result<QuotaAccountValue, BillingStoreError> {
        validate_tenant_id(tenant_id)?;
        let neg_amount = validate_credit_amount(amount_micros)?;

        let item = DictDebitItem {
            account_key: tenant_account_key(tenant_id),
            amount: neg_amount,
            floor: 0,
            debit_id: credit_id,
            flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        };
        let outcome = self.execute_single_debit(item, self.durable)?;
        match outcome.status {
            DictDebitStatus::Applied => {
                if !outcome.deduplicated {
                    let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
                    ledger.append_credit(tenant_id, amount_micros, now_ms);
                }
                Ok(QuotaAccountValue::new(
                    outcome.new_balance,
                    outcome.total_debited,
                ))
            }
            DictDebitStatus::Overflow => Err(BillingStoreError::InvalidArgument(
                "credit balance overflow".to_owned(),
            )),
            other => Err(BillingStoreError::Backend(format!(
                "unexpected DictDebit credit status {other:?}"
            ))),
        }
    }

    fn record_debit(
        &self,
        tenant_id: ProjectId,
        entry: BillingDebitInput,
        debit_id: u128,
    ) -> Result<DictDebitOutcome, BillingStoreError> {
        validate_tenant_id(tenant_id)?;
        validate_debit_input(&entry)?;

        let item = DictDebitItem {
            account_key: tenant_account_key(tenant_id),
            amount: entry.amount_micros,
            floor: 0,
            debit_id,
            flags: DICT_DEBIT_FLAG_SATURATING | DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        };
        let outcome = self.execute_single_debit(item, self.durable)?;
        if !outcome.deduplicated && outcome.status == DictDebitStatus::Applied {
            let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
            ledger.append_debit(tenant_id, entry, outcome.actual_debited);
        }
        Ok(outcome)
    }

    fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, BillingStoreError> {
        let item = DictDebitItem {
            account_key: tenant_account_key(tenant_id),
            amount: 0,
            floor: 0,
            debit_id: 0,
            flags: 0,
        };
        let outcome = self.execute_single_debit(item, false)?;
        match outcome.status {
            DictDebitStatus::Missing => Ok(None),
            _ => Ok(Some(QuotaAccountValue::new(
                outcome.new_balance,
                outcome.total_debited,
            ))),
        }
    }

    fn usage_summary(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<BillingUsageSummary, BillingStoreError> {
        validate_time_range(start_unix_ms, end_unix_ms)?;
        let balance = self.query_balance(tenant_id)?.map(|a| a.balance);
        let ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger.usage_summary(tenant_id, start_unix_ms, end_unix_ms, now_ms, balance)
    }

    fn list_ledger(
        &self,
        tenant_id: ProjectId,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<BillingLedgerResponse, BillingStoreError> {
        let ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger.list_ledger(tenant_id, start_unix_ms, end_unix_ms, cursor, limit)
    }
}
