//! Quota debit backend trait, `rvisor-infra-data` (`DataClient`) adapter, and
//! deterministic in-memory mirror for unit tests.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use rvisor_infra_data::{
    CreateOrOpenReq, DICT_DEBIT_FLAG_CREATE_IF_MISSING, DICT_DEBIT_FLAG_SATURATING, DataClient,
    DictDebitItem, DictDebitOutcome, DictDebitStatus, ObjectKind, QuotaAccountValue,
};
use rvisor_protocol::ProjectId;

use super::rates::tenant_account_key;

/// Default `rvisor-infra-data` namespace for control-plane billing quota dicts.
///
/// Matches `rvisor_infra_api::billing::DEFAULT_BILLING_NAMESPACE` verbatim so API admission
/// checks/top-ups and scheduler heartbeat enforcement share one `Dict` object.
pub const DEFAULT_BILLING_NAMESPACE: &str = "rvisor.control";

/// Default `rvisor-infra-data` dict name for tenant quota balances.
///
/// Matches `rvisor_infra_api::billing::DEFAULT_BILLING_DICT` verbatim.
pub const DEFAULT_BILLING_DICT: &str = "rvisor.billing.quotas";

/// Error returned by a [`QuotaDebitBackend`] operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuotaDebitError {
    /// Underlying `rvisor-infra-data` RPC or transport failure.
    DataClient(String),
    /// Caller supplied a non-positive or unrepresentable credit amount.
    InvalidAmount(i64),
    /// Server returned a mismatched number of per-item outcomes.
    UnexpectedOutcomeCount { expected: usize, actual: usize },
}

impl fmt::Display for QuotaDebitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DataClient(msg) => write!(f, "quota data client error: {msg}"),
            Self::InvalidAmount(amount) => {
                write!(f, "invalid quota credit amount: {amount} (must be > 0)")
            }
            Self::UnexpectedOutcomeCount { expected, actual } => write!(
                f,
                "unexpected DictDebit outcome count: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for QuotaDebitError {}

/// Abstract quota ledger backend speaking `Opcode::DictDebit` semantics.
pub trait QuotaDebitBackend: Send + Sync {
    /// Apply a batch of debit/credit/query items atomically.
    fn debit_batch(
        &self,
        items: &[DictDebitItem],
    ) -> Result<Vec<DictDebitOutcome>, QuotaDebitError>;

    /// Credit `amount > 0` micro-credits to `tenant_id` (creating the account if absent).
    fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount: i64,
        credit_id: u128,
    ) -> Result<DictDebitOutcome, QuotaDebitError>;

    /// Query the current balance and cumulative debited total of `tenant_id`, if present.
    fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, QuotaDebitError>;
}

/// Production [`QuotaDebitBackend`] backed by a real `rvisor-infra-data` [`DataClient`].
pub struct DataClientQuotaBackend {
    client: Mutex<DataClient>,
    object_id: u64,
    durable: bool,
}

impl DataClientQuotaBackend {
    /// Open or create the default control-plane billing quota `Dict`
    /// ([`DEFAULT_BILLING_NAMESPACE`] / [`DEFAULT_BILLING_DICT`]) on `client` with
    /// `durable_default = true`.
    pub fn open_or_create_default(client: DataClient) -> Result<Self, QuotaDebitError> {
        Self::open_or_create_in_namespace(client, DEFAULT_BILLING_NAMESPACE, DEFAULT_BILLING_DICT)
    }

    /// Open or create the billing quota `Dict` named `dict_name` in
    /// [`DEFAULT_BILLING_NAMESPACE`] with `durable_default = true`.
    pub fn open_or_create(client: DataClient, dict_name: &str) -> Result<Self, QuotaDebitError> {
        Self::open_or_create_in_namespace(client, DEFAULT_BILLING_NAMESPACE, dict_name)
    }

    /// Open or create the billing quota `Dict` named `dict_name` in `namespace` with
    /// `durable_default = true`.
    pub fn open_or_create_in_namespace(
        mut client: DataClient,
        namespace: &str,
        dict_name: &str,
    ) -> Result<Self, QuotaDebitError> {
        let mut req = CreateOrOpenReq::named(ObjectKind::Dict, namespace, dict_name);
        req.durable_default = true;
        let resp = client.create_or_open(&req).map_err(|err| {
            QuotaDebitError::DataClient(format!("open billing quotas dict: {err}"))
        })?;
        Ok(Self::new(client, resp.object_id, true))
    }

    /// Wrap a connected [`DataClient`] targeting `Dict` `object_id`.
    pub fn new(client: DataClient, object_id: u64, durable: bool) -> Self {
        Self {
            client: Mutex::new(client),
            object_id,
            durable,
        }
    }

    pub fn object_id(&self) -> u64 {
        self.object_id
    }

    pub fn durable(&self) -> bool {
        self.durable
    }
}

impl QuotaDebitBackend for DataClientQuotaBackend {
    fn debit_batch(
        &self,
        items: &[DictDebitItem],
    ) -> Result<Vec<DictDebitOutcome>, QuotaDebitError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let resp = client
            .dict_debit(self.object_id, items, self.durable)
            .map_err(|err| QuotaDebitError::DataClient(err.to_string()))?;
        if resp.outcomes.len() != items.len() {
            return Err(QuotaDebitError::UnexpectedOutcomeCount {
                expected: items.len(),
                actual: resp.outcomes.len(),
            });
        }
        Ok(resp.outcomes)
    }

    fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount: i64,
        credit_id: u128,
    ) -> Result<DictDebitOutcome, QuotaDebitError> {
        if amount <= 0 {
            return Err(QuotaDebitError::InvalidAmount(amount));
        }
        let neg = amount
            .checked_neg()
            .ok_or(QuotaDebitError::InvalidAmount(amount))?;
        let item = DictDebitItem {
            account_key: tenant_account_key(tenant_id),
            amount: neg,
            floor: 0,
            debit_id: credit_id,
            flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        };
        let outcomes = self.debit_batch(&[item])?;
        Ok(outcomes[0])
    }

    fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, QuotaDebitError> {
        let item = DictDebitItem {
            account_key: tenant_account_key(tenant_id),
            amount: 0,
            floor: 0,
            debit_id: 0,
            flags: 0,
        };
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let resp = client
            .dict_debit(self.object_id, &[item], false)
            .map_err(|err| QuotaDebitError::DataClient(err.to_string()))?;
        let outcome =
            resp.outcomes
                .first()
                .copied()
                .ok_or(QuotaDebitError::UnexpectedOutcomeCount {
                    expected: 1,
                    actual: 0,
                })?;
        match outcome.status {
            DictDebitStatus::Missing => Ok(None),
            _ => Ok(Some(QuotaAccountValue::new(
                outcome.new_balance,
                outcome.total_debited,
            ))),
        }
    }
}

#[derive(Default)]
struct InMemoryQuotaState {
    accounts: HashMap<Vec<u8>, QuotaAccountValue>,
    dedup: HashMap<(Vec<u8>, u128), DictDebitOutcome>,
}

/// Thread-safe in-memory mirror of `Opcode::DictDebit` semantics for deterministic unit tests.
#[derive(Default)]
pub struct InMemoryQuotaBackend {
    state: Mutex<InMemoryQuotaState>,
}

impl InMemoryQuotaBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl QuotaDebitBackend for InMemoryQuotaBackend {
    fn debit_batch(
        &self,
        items: &[DictDebitItem],
    ) -> Result<Vec<DictDebitOutcome>, QuotaDebitError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut outcomes = Vec::with_capacity(items.len());
        for item in items {
            if item.debit_id != 0
                && let Some(&cached) = state.dedup.get(&(item.account_key.clone(), item.debit_id))
            {
                let mut replay = cached;
                replay.deduplicated = true;
                outcomes.push(replay);
                continue;
            }

            let create_if_missing = (item.flags & DICT_DEBIT_FLAG_CREATE_IF_MISSING) != 0;
            let saturating = (item.flags & DICT_DEBIT_FLAG_SATURATING) != 0;

            let existing = state.accounts.get(&item.account_key).copied();
            let acct = match existing {
                Some(v) => v,
                None if create_if_missing => QuotaAccountValue::new(0, 0),
                None => {
                    outcomes.push(DictDebitOutcome {
                        status: DictDebitStatus::Missing,
                        deduplicated: false,
                        crossed_floor: false,
                        exhausted: false,
                        prev_balance: 0,
                        new_balance: 0,
                        actual_debited: 0,
                        total_debited: 0,
                    });
                    continue;
                }
            };

            let outcome = if item.amount > 0 {
                if saturating {
                    let (new_balance, actual_debited) = if acct.balance <= item.floor {
                        (acct.balance, 0)
                    } else {
                        let candidate = acct.balance.saturating_sub(item.amount).max(item.floor);
                        (candidate, acct.balance - candidate)
                    };
                    match acct.total_debited.checked_add(actual_debited as u64) {
                        Some(total_debited) => {
                            state.accounts.insert(
                                item.account_key.clone(),
                                QuotaAccountValue::new(new_balance, total_debited),
                            );
                            DictDebitOutcome {
                                status: DictDebitStatus::Applied,
                                deduplicated: false,
                                crossed_floor: acct.balance > item.floor
                                    && new_balance <= item.floor,
                                exhausted: new_balance <= item.floor,
                                prev_balance: acct.balance,
                                new_balance,
                                actual_debited,
                                total_debited,
                            }
                        }
                        None => DictDebitOutcome {
                            status: DictDebitStatus::Overflow,
                            deduplicated: false,
                            crossed_floor: false,
                            exhausted: acct.balance <= item.floor,
                            prev_balance: acct.balance,
                            new_balance: acct.balance,
                            actual_debited: 0,
                            total_debited: acct.total_debited,
                        },
                    }
                } else {
                    match acct.balance.checked_sub(item.amount) {
                        None => DictDebitOutcome {
                            status: DictDebitStatus::Overflow,
                            deduplicated: false,
                            crossed_floor: false,
                            exhausted: acct.balance <= item.floor,
                            prev_balance: acct.balance,
                            new_balance: acct.balance,
                            actual_debited: 0,
                            total_debited: acct.total_debited,
                        },
                        Some(new_balance) if new_balance < item.floor => DictDebitOutcome {
                            status: DictDebitStatus::Insufficient,
                            deduplicated: false,
                            crossed_floor: false,
                            exhausted: acct.balance <= item.floor,
                            prev_balance: acct.balance,
                            new_balance: acct.balance,
                            actual_debited: 0,
                            total_debited: acct.total_debited,
                        },
                        Some(new_balance) => {
                            match acct.total_debited.checked_add(item.amount as u64) {
                                Some(total_debited) => {
                                    state.accounts.insert(
                                        item.account_key.clone(),
                                        QuotaAccountValue::new(new_balance, total_debited),
                                    );
                                    DictDebitOutcome {
                                        status: DictDebitStatus::Applied,
                                        deduplicated: false,
                                        crossed_floor: acct.balance > item.floor
                                            && new_balance <= item.floor,
                                        exhausted: new_balance <= item.floor,
                                        prev_balance: acct.balance,
                                        new_balance,
                                        actual_debited: item.amount,
                                        total_debited,
                                    }
                                }
                                None => DictDebitOutcome {
                                    status: DictDebitStatus::Overflow,
                                    deduplicated: false,
                                    crossed_floor: false,
                                    exhausted: acct.balance <= item.floor,
                                    prev_balance: acct.balance,
                                    new_balance: acct.balance,
                                    actual_debited: 0,
                                    total_debited: acct.total_debited,
                                },
                            }
                        }
                    }
                }
            } else if item.amount < 0 {
                let credit = item.amount.checked_neg();
                match credit.and_then(|c| acct.balance.checked_add(c)) {
                    Some(new_balance) => {
                        state.accounts.insert(
                            item.account_key.clone(),
                            QuotaAccountValue::new(new_balance, acct.total_debited),
                        );
                        DictDebitOutcome {
                            status: DictDebitStatus::Applied,
                            deduplicated: false,
                            crossed_floor: false,
                            exhausted: new_balance <= item.floor,
                            prev_balance: acct.balance,
                            new_balance,
                            actual_debited: 0,
                            total_debited: acct.total_debited,
                        }
                    }
                    None => DictDebitOutcome {
                        status: DictDebitStatus::Overflow,
                        deduplicated: false,
                        crossed_floor: false,
                        exhausted: acct.balance <= item.floor,
                        prev_balance: acct.balance,
                        new_balance: acct.balance,
                        actual_debited: 0,
                        total_debited: acct.total_debited,
                    },
                }
            } else {
                if existing.is_none() {
                    state.accounts.insert(item.account_key.clone(), acct);
                }
                DictDebitOutcome {
                    status: DictDebitStatus::Applied,
                    deduplicated: false,
                    crossed_floor: false,
                    exhausted: acct.balance <= item.floor,
                    prev_balance: acct.balance,
                    new_balance: acct.balance,
                    actual_debited: 0,
                    total_debited: acct.total_debited,
                }
            };

            if item.debit_id != 0 && outcome.status == DictDebitStatus::Applied {
                state
                    .dedup
                    .insert((item.account_key.clone(), item.debit_id), outcome);
            }
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }

    fn credit_tenant(
        &self,
        tenant_id: ProjectId,
        amount: i64,
        credit_id: u128,
    ) -> Result<DictDebitOutcome, QuotaDebitError> {
        if amount <= 0 {
            return Err(QuotaDebitError::InvalidAmount(amount));
        }
        let neg = amount
            .checked_neg()
            .ok_or(QuotaDebitError::InvalidAmount(amount))?;
        let item = DictDebitItem {
            account_key: tenant_account_key(tenant_id),
            amount: neg,
            floor: 0,
            debit_id: credit_id,
            flags: DICT_DEBIT_FLAG_CREATE_IF_MISSING,
        };
        let outcomes = self.debit_batch(&[item])?;
        Ok(outcomes[0])
    }

    fn query_balance(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Option<QuotaAccountValue>, QuotaDebitError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state.accounts.get(&tenant_account_key(tenant_id)).copied())
    }
}
