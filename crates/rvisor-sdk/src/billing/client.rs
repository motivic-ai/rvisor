use crate::billing::{
    BillingLedgerQuery, BillingLedgerResponse, BillingUsageQuery, BillingUsageSummary,
};
use crate::client::{Client, ensure_success};
use crate::error::Result;
use crate::json::parse_json;

impl Client {
    /// `GET /v1/billing/usage[?start_unix_ms=...&end_unix_ms=...]` — fetch tenant usage summary.
    pub fn billing_usage(&self, query: &BillingUsageQuery) -> Result<BillingUsageSummary> {
        let path = query.to_path()?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        BillingUsageSummary::from_json_value(&val)
    }

    /// `GET /v1/billing/ledger[?cursor=...&limit=...&start_unix_ms=...&end_unix_ms=...]` — list debit entries.
    pub fn billing_ledger(&self, query: &BillingLedgerQuery) -> Result<BillingLedgerResponse> {
        let path = query.to_path()?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        BillingLedgerResponse::from_json_value(&val)
    }
}
