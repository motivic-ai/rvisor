//! Tenant billing usage/ledger endpoints (`/v1/billing/usage`, `/v1/billing/ledger`),
//! internal-only credit top-up & debit recording (`/internal/v1/billing/credits`,
//! `/internal/v1/billing/debits`), and live credit-balance admission checks backed by
//! `rvisor-infra-data` `Opcode::DictDebit`.

mod handlers;
mod json_codec;
mod model;
mod store;

#[cfg(test)]
mod tests;

pub(crate) use handlers::{dispatch_billing, dispatch_internal_billing};
pub use model::{
    BillingDebitEntry, BillingDebitInput, BillingLedgerResponse, BillingStoreConfig,
    BillingUsageSummary, DEFAULT_LEDGER_LIMIT, MAX_LEDGER_LIMIT,
};
pub use store::{
    BillingStoreBackend, BillingStoreError, BillingStoreHandle, DEFAULT_BILLING_DICT,
    DEFAULT_BILLING_NAMESPACE, DEFAULT_MAX_LEDGER_ENTRIES_PER_TENANT, DataClientBillingStore,
    InMemoryBillingStore, tenant_account_key,
};
