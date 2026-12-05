use crate::error::{Error, Result};
use crate::generated::percent_encode_segment;
use crate::json::{JsonObject, JsonValue, parse_json};

fn validate_time_range(start_unix_ms: Option<u64>, end_unix_ms: Option<u64>) -> Result<()> {
    if let (Some(start), Some(end)) = (start_unix_ms, end_unix_ms)
        && start > end
    {
        return Err(Error::InvalidInput(format!(
            "start_unix_ms ({start}) must be <= end_unix_ms ({end})"
        )));
    }
    Ok(())
}

/// Query parameters for `GET /v1/billing/usage`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingUsageQuery {
    pub start_unix_ms: Option<u64>,
    pub end_unix_ms: Option<u64>,
}

impl BillingUsageQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_start_unix_ms(mut self, start_unix_ms: u64) -> Self {
        self.start_unix_ms = Some(start_unix_ms);
        self
    }

    pub fn with_end_unix_ms(mut self, end_unix_ms: u64) -> Self {
        self.end_unix_ms = Some(end_unix_ms);
        self
    }

    pub fn validate(&self) -> Result<()> {
        validate_time_range(self.start_unix_ms, self.end_unix_ms)
    }

    pub(crate) fn to_path(&self) -> Result<String> {
        self.validate()?;
        let mut params = Vec::new();
        if let Some(start) = self.start_unix_ms {
            params.push(format!("start_unix_ms={start}"));
        }
        if let Some(end) = self.end_unix_ms {
            params.push(format!("end_unix_ms={end}"));
        }
        if params.is_empty() {
            Ok("/v1/billing/usage".to_owned())
        } else {
            Ok(format!("/v1/billing/usage?{}", params.join("&")))
        }
    }
}

/// Aggregated tenant billing usage returned by `GET /v1/billing/usage`.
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

impl BillingUsageSummary {
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id.as_str()));
        obj.insert(
            "period_start_unix_ms".into(),
            JsonValue::from(self.period_start_unix_ms),
        );
        obj.insert(
            "period_end_unix_ms".into(),
            JsonValue::from(self.period_end_unix_ms),
        );
        obj.insert("cpu_ms".into(), JsonValue::from(self.cpu_ms));
        obj.insert("memory_mib_ms".into(), JsonValue::from(self.memory_mib_ms));
        obj.insert("gpu_ms".into(), JsonValue::from(self.gpu_ms));
        obj.insert("egress_bytes".into(), JsonValue::from(self.egress_bytes));
        obj.insert(
            "storage_gib_hours".into(),
            JsonValue::from(self.storage_gib_hours),
        );
        obj.insert(
            "total_cost_micros".into(),
            JsonValue::from(self.total_cost_micros),
        );
        if let Some(bal) = self.credit_balance_micros {
            obj.insert("credit_balance_micros".into(), JsonValue::from(bal));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for BillingUsageSummary".into())
        })?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in BillingUsageSummary".into()))?
            .to_owned();
        let period_start_unix_ms = obj
            .get("period_start_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `period_start_unix_ms` in BillingUsageSummary".into())
            })?;
        let period_end_unix_ms = obj
            .get("period_end_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `period_end_unix_ms` in BillingUsageSummary".into())
            })?;
        let cpu_ms = obj
            .get("cpu_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `cpu_ms` in BillingUsageSummary".into()))?;
        let memory_mib_ms = obj
            .get("memory_mib_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `memory_mib_ms` in BillingUsageSummary".into())
            })?;
        let gpu_ms = obj
            .get("gpu_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `gpu_ms` in BillingUsageSummary".into()))?;
        let egress_bytes = obj
            .get("egress_bytes")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `egress_bytes` in BillingUsageSummary".into())
            })?;
        let storage_gib_hours = obj
            .get("storage_gib_hours")
            .and_then(JsonValue::as_f64)
            .ok_or_else(|| {
                Error::Protocol("missing `storage_gib_hours` in BillingUsageSummary".into())
            })?;
        let total_cost_micros = obj
            .get("total_cost_micros")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `total_cost_micros` in BillingUsageSummary".into())
            })?;
        let credit_balance_micros = obj.get("credit_balance_micros").and_then(JsonValue::as_i64);
        Ok(Self {
            tenant_id,
            period_start_unix_ms,
            period_end_unix_ms,
            cpu_ms,
            memory_mib_ms,
            gpu_ms,
            egress_bytes,
            storage_gib_hours,
            total_cost_micros,
            credit_balance_micros,
        })
    }
}

/// Query parameters for `GET /v1/billing/ledger`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BillingLedgerQuery {
    pub cursor: Option<String>,
    pub limit: Option<u32>,
    pub start_unix_ms: Option<u64>,
    pub end_unix_ms: Option<u64>,
}

impl BillingLedgerQuery {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn with_start_unix_ms(mut self, start_unix_ms: u64) -> Self {
        self.start_unix_ms = Some(start_unix_ms);
        self
    }

    pub fn with_end_unix_ms(mut self, end_unix_ms: u64) -> Self {
        self.end_unix_ms = Some(end_unix_ms);
        self
    }

    pub fn validate(&self) -> Result<()> {
        validate_time_range(self.start_unix_ms, self.end_unix_ms)
    }

    pub(crate) fn to_path(&self) -> Result<String> {
        self.validate()?;
        let mut params = Vec::new();
        if let Some(ref cursor) = self.cursor {
            params.push(format!("cursor={}", percent_encode_segment(cursor)));
        }
        if let Some(limit) = self.limit {
            params.push(format!("limit={limit}"));
        }
        if let Some(start) = self.start_unix_ms {
            params.push(format!("start_unix_ms={start}"));
        }
        if let Some(end) = self.end_unix_ms {
            params.push(format!("end_unix_ms={end}"));
        }
        if params.is_empty() {
            Ok("/v1/billing/ledger".to_owned())
        } else {
            Ok(format!("/v1/billing/ledger?{}", params.join("&")))
        }
    }
}

/// One debit entry in the billing ledger (`GET /v1/billing/ledger`).
#[derive(Clone, Debug, PartialEq)]
pub struct BillingDebitEntry {
    pub id: String,
    pub job_id: Option<String>,
    pub resource: String,
    pub quantity: f64,
    pub unit: String,
    pub amount_micros: i64,
    pub timestamp_unix_ms: u64,
}

impl BillingDebitEntry {
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        if let Some(ref job_id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(job_id.as_str()));
        }
        obj.insert("resource".into(), JsonValue::from(self.resource.as_str()));
        obj.insert("quantity".into(), JsonValue::from(self.quantity));
        obj.insert("unit".into(), JsonValue::from(self.unit.as_str()));
        obj.insert("amount_micros".into(), JsonValue::from(self.amount_micros));
        obj.insert(
            "timestamp_unix_ms".into(),
            JsonValue::from(self.timestamp_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for BillingDebitEntry".into()))?;
        let id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `id` in BillingDebitEntry".into()))?
            .to_owned();
        let job_id = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let resource = obj
            .get("resource")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `resource` in BillingDebitEntry".into()))?
            .to_owned();
        let quantity = obj
            .get("quantity")
            .and_then(JsonValue::as_f64)
            .ok_or_else(|| Error::Protocol("missing `quantity` in BillingDebitEntry".into()))?;
        let unit = obj
            .get("unit")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `unit` in BillingDebitEntry".into()))?
            .to_owned();
        let amount_micros = obj
            .get("amount_micros")
            .and_then(JsonValue::as_i64)
            .ok_or_else(|| {
                Error::Protocol("missing `amount_micros` in BillingDebitEntry".into())
            })?;
        let timestamp_unix_ms = obj
            .get("timestamp_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `timestamp_unix_ms` in BillingDebitEntry".into())
            })?;
        Ok(Self {
            id,
            job_id,
            resource,
            quantity,
            unit,
            amount_micros,
            timestamp_unix_ms,
        })
    }
}

/// Paginated response from `GET /v1/billing/ledger`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillingLedgerResponse {
    pub items: Vec<BillingDebitEntry>,
    pub next_cursor: Option<String>,
}

impl BillingLedgerResponse {
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "items".into(),
            JsonValue::Array(
                self.items
                    .iter()
                    .map(BillingDebitEntry::to_json_value)
                    .collect(),
            ),
        );
        if let Some(ref cursor) = self.next_cursor {
            obj.insert("next_cursor".into(), JsonValue::from(cursor.as_str()));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for BillingLedgerResponse".into())
        })?;
        let items = obj
            .get("items")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("missing `items` array in BillingLedgerResponse".into())
            })?
            .iter()
            .map(BillingDebitEntry::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = obj
            .get("next_cursor")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self { items, next_cursor })
    }
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
