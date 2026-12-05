//! JSON request parsing and response rendering for `/v1/billing/*` and
//! `/internal/v1/billing/*`.

use rvisor_infra_data::{DictDebitOutcome, DictDebitStatus, QuotaAccountValue};
use rvisor_protocol::ProjectId;

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonNumber, JsonObject, JsonValue};
use crate::routes::{get_non_null, parse_json_body_object};

use super::model::{
    BillingDebitEntry, BillingDebitInput, BillingLedgerResponse, BillingUsageSummary,
};
use super::store::BillingStoreError;

pub(super) fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

pub(super) fn billing_error_response(err: BillingStoreError) -> HttpResponse {
    match err {
        BillingStoreError::InvalidArgument(msg) => bad_request(&msg),
        BillingStoreError::Backend(_) => HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "service_unavailable",
            "billing store unavailable",
        ),
    }
}

fn json_as_i64(val: &JsonValue) -> Option<i64> {
    match val {
        JsonValue::Number(JsonNumber::Int(n)) => Some(*n),
        JsonValue::Number(JsonNumber::Uint(n)) => i64::try_from(*n).ok(),
        _ => None,
    }
}

fn json_as_f64(val: &JsonValue) -> Option<f64> {
    match val {
        JsonValue::Number(JsonNumber::Float(n)) => Some(*n),
        JsonValue::Number(JsonNumber::Uint(n)) => Some(*n as f64),
        JsonValue::Number(JsonNumber::Int(n)) => Some(*n as f64),
        _ => None,
    }
}

fn parse_optional_idempotency_u128(obj: &JsonObject, field: &str) -> Result<u128, HttpResponse> {
    let Some(val) = get_non_null(obj, field) else {
        return Ok(0);
    };
    if let Some(n) = val.as_u64() {
        return Ok(u128::from(n));
    }
    if let Some(s) = val.as_str() {
        return s
            .trim()
            .parse::<u128>()
            .map_err(|_| bad_request(&format!("invalid `{field}`: expected unsigned integer")));
    }
    Err(bad_request(&format!(
        "`{field}` must be an unsigned integer or numeric string"
    )))
}

fn parse_optional_u64_field(obj: &JsonObject, field: &str) -> Result<u64, HttpResponse> {
    match get_non_null(obj, field) {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| bad_request(&format!("`{field}` must be an unsigned integer"))),
        None => Ok(0),
    }
}

pub(super) fn parse_internal_credit_request(
    req: &HttpRequest,
) -> Result<(ProjectId, i64, u128), HttpResponse> {
    let obj = parse_json_body_object(req).map_err(|msg| bad_request(&msg))?;
    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return Err(bad_request(
            "missing or non-integer required field `tenant_id`",
        ));
    };
    if tenant_id == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }

    let Some(amount_micros) = get_non_null(&obj, "amount_micros").and_then(json_as_i64) else {
        return Err(bad_request(
            "missing or non-integer required field `amount_micros`",
        ));
    };
    if amount_micros <= 0 {
        return Err(bad_request("`amount_micros` must be > 0"));
    }

    let credit_id = parse_optional_idempotency_u128(&obj, "credit_id")?;
    Ok((tenant_id, amount_micros, credit_id))
}

pub(super) fn parse_internal_debit_request(
    req: &HttpRequest,
    default_now_ms: u64,
) -> Result<(ProjectId, BillingDebitInput, u128), HttpResponse> {
    let obj = parse_json_body_object(req).map_err(|msg| bad_request(&msg))?;
    let Some(tenant_id) = get_non_null(&obj, "tenant_id").and_then(JsonValue::as_u64) else {
        return Err(bad_request(
            "missing or non-integer required field `tenant_id`",
        ));
    };
    if tenant_id == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }

    let Some(amount_micros) = get_non_null(&obj, "amount_micros").and_then(json_as_i64) else {
        return Err(bad_request(
            "missing or non-integer required field `amount_micros`",
        ));
    };
    if amount_micros <= 0 {
        return Err(bad_request("`amount_micros` must be > 0"));
    }

    let job_id = match get_non_null(&obj, "job_id") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return Err(bad_request("`job_id` must be a string"));
            };
            Some(s.to_owned())
        }
        None => None,
    };

    let resource = match get_non_null(&obj, "resource") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return Err(bad_request("`resource` must be a string"));
            };
            if s.trim().is_empty() {
                return Err(bad_request("`resource` must not be empty"));
            }
            s.to_owned()
        }
        None => "compute".to_owned(),
    };

    let unit = match get_non_null(&obj, "unit") {
        Some(v) => {
            let Some(s) = v.as_str() else {
                return Err(bad_request("`unit` must be a string"));
            };
            if s.trim().is_empty() {
                return Err(bad_request("`unit` must not be empty"));
            }
            s.to_owned()
        }
        None => "micro_credits".to_owned(),
    };

    let quantity = match get_non_null(&obj, "quantity") {
        Some(v) => {
            let Some(q) = json_as_f64(v) else {
                return Err(bad_request("`quantity` must be a number"));
            };
            if !q.is_finite() || q < 0.0 {
                return Err(bad_request("`quantity` must be finite and non-negative"));
            }
            q
        }
        None => amount_micros as f64,
    };

    let storage_gib_hours = match get_non_null(&obj, "storage_gib_hours") {
        Some(v) => {
            let Some(s) = json_as_f64(v) else {
                return Err(bad_request("`storage_gib_hours` must be a number"));
            };
            if !s.is_finite() || s < 0.0 {
                return Err(bad_request(
                    "`storage_gib_hours` must be finite and non-negative",
                ));
            }
            s
        }
        None => 0.0,
    };

    let cpu_ms = parse_optional_u64_field(&obj, "cpu_ms")?;
    let memory_mib_ms = parse_optional_u64_field(&obj, "memory_mib_ms")?;
    let gpu_ms = parse_optional_u64_field(&obj, "gpu_ms")?;
    let egress_bytes = parse_optional_u64_field(&obj, "egress_bytes")?;
    let timestamp_unix_ms = match get_non_null(&obj, "timestamp_unix_ms") {
        Some(v) => v
            .as_u64()
            .ok_or_else(|| bad_request("`timestamp_unix_ms` must be an unsigned integer"))?,
        None => default_now_ms,
    };
    let debit_id = parse_optional_idempotency_u128(&obj, "debit_id")?;

    Ok((
        tenant_id,
        BillingDebitInput {
            amount_micros,
            job_id,
            resource,
            quantity,
            unit,
            cpu_ms,
            memory_mib_ms,
            gpu_ms,
            egress_bytes,
            storage_gib_hours,
            timestamp_unix_ms,
        },
        debit_id,
    ))
}

pub(super) fn usage_summary_to_json(summary: &BillingUsageSummary) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "tenant_id".into(),
        JsonValue::from(summary.tenant_id.as_str()),
    );
    obj.insert(
        "period_start_unix_ms".into(),
        JsonValue::from(summary.period_start_unix_ms),
    );
    obj.insert(
        "period_end_unix_ms".into(),
        JsonValue::from(summary.period_end_unix_ms),
    );
    obj.insert("cpu_ms".into(), JsonValue::from(summary.cpu_ms));
    obj.insert(
        "memory_mib_ms".into(),
        JsonValue::from(summary.memory_mib_ms),
    );
    obj.insert("gpu_ms".into(), JsonValue::from(summary.gpu_ms));
    obj.insert("egress_bytes".into(), JsonValue::from(summary.egress_bytes));
    obj.insert(
        "storage_gib_hours".into(),
        JsonValue::Number(JsonNumber::Float(summary.storage_gib_hours)),
    );
    obj.insert(
        "total_cost_micros".into(),
        JsonValue::from(summary.total_cost_micros),
    );
    obj.insert(
        "credit_balance_micros".into(),
        match summary.credit_balance_micros {
            Some(bal) => JsonValue::Number(JsonNumber::Int(bal)),
            None => JsonValue::Null,
        },
    );
    JsonValue::Object(obj)
}

pub(super) fn debit_entry_to_json(entry: &BillingDebitEntry) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("id".into(), JsonValue::from(entry.id.as_str()));
    obj.insert(
        "job_id".into(),
        match &entry.job_id {
            Some(jid) => JsonValue::from(jid.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert("resource".into(), JsonValue::from(entry.resource.as_str()));
    obj.insert(
        "quantity".into(),
        JsonValue::Number(JsonNumber::Float(entry.quantity)),
    );
    obj.insert("unit".into(), JsonValue::from(entry.unit.as_str()));
    obj.insert(
        "amount_micros".into(),
        JsonValue::Number(JsonNumber::Int(entry.amount_micros)),
    );
    obj.insert(
        "timestamp_unix_ms".into(),
        JsonValue::from(entry.timestamp_unix_ms),
    );
    JsonValue::Object(obj)
}

pub(super) fn ledger_response_to_json(resp: &BillingLedgerResponse) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "items".into(),
        JsonValue::Array(resp.items.iter().map(debit_entry_to_json).collect()),
    );
    obj.insert(
        "next_cursor".into(),
        match &resp.next_cursor {
            Some(cursor) => JsonValue::from(cursor.as_str()),
            None => JsonValue::Null,
        },
    );
    JsonValue::Object(obj)
}

pub(super) fn credit_result_to_json(tenant_id: ProjectId, acct: QuotaAccountValue) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
    obj.insert(
        "credit_balance_micros".into(),
        JsonValue::Number(JsonNumber::Int(acct.balance)),
    );
    obj.insert(
        "total_debited_micros".into(),
        JsonValue::from(acct.total_debited),
    );
    JsonValue::Object(obj)
}

pub(super) fn debit_outcome_to_json(outcome: DictDebitOutcome) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "status".into(),
        JsonValue::from(debit_status_str(outcome.status)),
    );
    obj.insert("deduplicated".into(), JsonValue::from(outcome.deduplicated));
    obj.insert(
        "crossed_floor".into(),
        JsonValue::from(outcome.crossed_floor),
    );
    obj.insert("exhausted".into(), JsonValue::from(outcome.exhausted));
    obj.insert(
        "credit_balance_micros".into(),
        JsonValue::Number(JsonNumber::Int(outcome.new_balance)),
    );
    obj.insert(
        "total_debited_micros".into(),
        JsonValue::from(outcome.total_debited),
    );
    JsonValue::Object(obj)
}

fn debit_status_str(status: DictDebitStatus) -> &'static str {
    match status {
        DictDebitStatus::Applied => "applied",
        DictDebitStatus::Insufficient => "insufficient",
        DictDebitStatus::Missing => "missing",
        DictDebitStatus::Overflow => "overflow",
    }
}
