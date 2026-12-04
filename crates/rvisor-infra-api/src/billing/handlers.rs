//! HTTP handlers for public `/v1/billing/*` queries and internal-only
//! `/internal/v1/billing/{credits,debits}` mutations.

use crate::http::{HttpRequest, HttpResponse};
use crate::routes::{ApiState, require_authenticated, resolve_tenant_context};
use crate::tenancy::AuthIdentity;

use super::json_codec::{
    bad_request, billing_error_response, credit_result_to_json, debit_outcome_to_json,
    ledger_response_to_json, parse_internal_credit_request, parse_internal_debit_request,
    usage_summary_to_json,
};
use super::model::{DEFAULT_LEDGER_LIMIT, MAX_LEDGER_LIMIT};

/// Dispatch public `/v1/billing/usage` and `/v1/billing/ledger` routes.
pub(crate) fn dispatch_billing(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    match req.path.as_str() {
        "/v1/billing/usage" => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_billing_usage(req, auth, state),
            _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
        },
        "/v1/billing/ledger" => match req.method.as_str() {
            "GET" | "HEAD" => handle_list_billing_ledger(req, auth, state),
            _ => HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET"),
        },
        _ => HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route"),
    }
}

/// Dispatch internal-only `/internal/v1/billing/credits` and `/internal/v1/billing/debits`
/// on the internal listener.
///
/// Caller (`dispatch_internal_admin`) has already enforced `AuthIdentity::Admin`.
pub(crate) fn dispatch_internal_billing(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::method_not_allowed(true, "POST", "use POST");
    }

    match req.path.as_str() {
        "/v1/internal/billing/credits" => handle_internal_credit(req, state),
        "/v1/internal/billing/debits" => handle_internal_debit(req, state),
        _ => HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            "unknown internal route",
        ),
    }
}

fn parse_optional_u64_query(req: &HttpRequest, key: &str) -> Result<Option<u64>, HttpResponse> {
    let Some(raw) = req.query_param(key) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_request(&format!(
            "query parameter `{key}` must not be empty"
        )));
    }
    trimmed
        .parse::<u64>()
        .map(Some)
        .map_err(|_| bad_request(&format!("invalid `{key}` query parameter `{raw}`")))
}

fn parse_time_range_query(req: &HttpRequest) -> Result<(Option<u64>, Option<u64>), HttpResponse> {
    let start_unix_ms = parse_optional_u64_query(req, "start_unix_ms")?;
    let end_unix_ms = parse_optional_u64_query(req, "end_unix_ms")?;
    if let (Some(start), Some(end)) = (start_unix_ms, end_unix_ms)
        && start > end
    {
        return Err(bad_request("`start_unix_ms` must be <= `end_unix_ms`"));
    }
    Ok((start_unix_ms, end_unix_ms))
}

fn handle_get_billing_usage(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let (start_unix_ms, end_unix_ms) = match parse_time_range_query(req) {
        Ok(range) => range,
        Err(resp) => return resp,
    };
    let now_ms = state.now_unix_ms();
    match state
        .billing
        .usage_summary(tenant_id, start_unix_ms, end_unix_ms, now_ms)
    {
        Ok(summary) => HttpResponse::json(200, "OK", &usage_summary_to_json(&summary)),
        Err(err) => billing_error_response(err),
    }
}

fn handle_list_billing_ledger(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let (start_unix_ms, end_unix_ms) = match parse_time_range_query(req) {
        Ok(range) => range,
        Err(resp) => return resp,
    };
    let limit = match req.query_param("limit") {
        Some(raw) => {
            let Ok(parsed) = raw.trim().parse::<usize>() else {
                return bad_request(&format!("invalid `limit` query parameter `{raw}`"));
            };
            if parsed == 0 || parsed > MAX_LEDGER_LIMIT {
                return bad_request(&format!("`limit` must be between 1 and {MAX_LEDGER_LIMIT}"));
            }
            parsed
        }
        None => DEFAULT_LEDGER_LIMIT,
    };
    let cursor = req.query_param("cursor").map(str::trim);

    match state
        .billing
        .list_ledger(tenant_id, start_unix_ms, end_unix_ms, cursor, limit)
    {
        Ok(resp) => HttpResponse::json(200, "OK", &ledger_response_to_json(&resp)),
        Err(err) => billing_error_response(err),
    }
}

fn handle_internal_credit(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let (tenant_id, amount_micros, credit_id) = match parse_internal_credit_request(req) {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };
    let now_ms = state.now_unix_ms();
    match state
        .billing
        .credit_tenant(tenant_id, amount_micros, credit_id, now_ms)
    {
        Ok(acct) => HttpResponse::json(200, "OK", &credit_result_to_json(tenant_id, acct)),
        Err(err) => billing_error_response(err),
    }
}

fn handle_internal_debit(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    let now_ms = state.now_unix_ms();
    let (tenant_id, input, debit_id) = match parse_internal_debit_request(req, now_ms) {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };
    match state.billing.record_debit(tenant_id, input, debit_id) {
        Ok(outcome) => HttpResponse::json(200, "OK", &debit_outcome_to_json(outcome)),
        Err(err) => billing_error_response(err),
    }
}
