//! Public HTTP handlers for scoped usage and exited-job history queries
//! (`GET /v1/usage`, `GET /v1/history/jobs/<job_id>`), strictly scoped to the
//! authenticated `ProjectId` (`ProjectId`).

use std::collections::BTreeMap;

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonNumber, JsonObject, JsonValue};
use crate::routes::{ApiState, resolve_tenant_context};
use crate::tenancy::AuthIdentity;

use super::history::UsageQuery;

/// Handle `GET /v1/usage?app_id=...&env=...&tag=k:v&group_by_tag=...&from_ms=...&to_ms=...`.
pub(crate) fn handle_get_usage(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET /v1/usage");
    }

    let project_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let from_ms = match req.query_param("from_ms") {
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`from_ms` must be a signed 64-bit integer",
                );
            }
        },
        None => 0,
    };
    let to_ms = match req.query_param("to_ms") {
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`to_ms` must be a signed 64-bit integer",
                );
            }
        },
        None => i64::MAX,
    };
    if from_ms > to_ms {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`from_ms` must be <= `to_ms`",
        );
    }

    let app_id = req
        .query_param("app_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let env = req
        .query_param("env")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let group_by_tag = req
        .query_param("group_by_tag")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut tag_filters = BTreeMap::new();
    for (k, v) in req.query_pairs() {
        if k != "tag" {
            continue;
        }
        let Some((tk, tv)) = v.split_once(':').or_else(|| v.split_once('=')) else {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "`tag` filter must be formatted as `key:value` or `key=value`",
            );
        };
        if tk.is_empty() {
            return HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "`tag` filter key must not be empty",
            );
        }
        tag_filters.insert(tk.to_owned(), tv.to_owned());
    }

    let query = UsageQuery {
        project_id,
        app_id,
        env,
        tag_filters,
        group_by_tag,
        from_ms,
        to_ms,
    };

    let res = match state.history.query_usage(&query, state.now_unix_ms()) {
        Ok(r) => r,
        Err(err) => {
            return HttpResponse::error(
                true,
                503,
                "Service Unavailable",
                "history_unavailable",
                &err.to_string(),
            );
        }
    };

    let mut totals_obj = JsonObject::new();
    totals_obj.insert(
        "alloc_cpu_core_sec".into(),
        JsonValue::Number(JsonNumber::Float(res.totals.alloc_cpu_core_sec)),
    );
    totals_obj.insert(
        "alloc_mem_gib_sec".into(),
        JsonValue::Number(JsonNumber::Float(res.totals.alloc_mem_gib_sec)),
    );
    totals_obj.insert(
        "obs_cpu_core_sec".into(),
        JsonValue::Number(JsonNumber::Float(res.totals.obs_cpu_core_sec)),
    );
    totals_obj.insert(
        "obs_mem_gib_sec".into(),
        JsonValue::Number(JsonNumber::Float(res.totals.obs_mem_gib_sec)),
    );
    totals_obj.insert(
        "interval_count".into(),
        JsonValue::from(res.totals.interval_count),
    );

    let buckets: Vec<JsonValue> = res
        .buckets
        .iter()
        .map(|b| {
            let mut bobj = JsonObject::new();
            bobj.insert(
                "hour_start_unix_ms".into(),
                JsonValue::Number(JsonNumber::Int(b.hour_start_unix_ms)),
            );
            bobj.insert(
                "group_value".into(),
                match &b.group_value {
                    Some(g) => JsonValue::String(g.clone()),
                    None => JsonValue::Null,
                },
            );
            bobj.insert(
                "alloc_cpu_core_sec".into(),
                JsonValue::Number(JsonNumber::Float(b.totals.alloc_cpu_core_sec)),
            );
            bobj.insert(
                "alloc_mem_gib_sec".into(),
                JsonValue::Number(JsonNumber::Float(b.totals.alloc_mem_gib_sec)),
            );
            bobj.insert(
                "obs_cpu_core_sec".into(),
                JsonValue::Number(JsonNumber::Float(b.totals.obs_cpu_core_sec)),
            );
            bobj.insert(
                "obs_mem_gib_sec".into(),
                JsonValue::Number(JsonNumber::Float(b.totals.obs_mem_gib_sec)),
            );
            bobj.insert(
                "interval_count".into(),
                JsonValue::from(b.totals.interval_count),
            );
            JsonValue::Object(bobj)
        })
        .collect();

    let mut out = JsonObject::new();
    out.insert("project_id".into(), JsonValue::from(res.project_id));
    out.insert(
        "from_ms".into(),
        JsonValue::Number(JsonNumber::Int(res.from_ms)),
    );
    out.insert(
        "to_ms".into(),
        JsonValue::Number(JsonNumber::Int(res.to_ms)),
    );
    out.insert("totals".into(), JsonValue::Object(totals_obj));
    out.insert("buckets".into(), JsonValue::Array(buckets));
    out.insert("hot_cache_hits".into(), JsonValue::from(res.hot_cache_hits));
    out.insert(
        "parquet_segments_read".into(),
        JsonValue::from(res.parquet_segments_read),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

/// Handle `GET /v1/history/jobs/<job_id>`, strictly scoped to the authenticated `ProjectId`.
pub(crate) fn handle_get_exited_job(
    job_id: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
    }
    let project_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let rec = match state
        .history
        .query_exited_job(project_id, job_id, None, state.now_unix_ms())
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            return HttpResponse::error(
                true,
                404,
                "Not Found",
                "not_found",
                &format!("exited job `{job_id}` not found"),
            );
        }
        Err(err) => {
            return HttpResponse::error(
                true,
                503,
                "Service Unavailable",
                "history_unavailable",
                &err.to_string(),
            );
        }
    };

    let mut out = JsonObject::new();
    out.insert("project_id".into(), JsonValue::from(rec.project_id));
    out.insert("job_id".into(), JsonValue::from(rec.job_id));
    out.insert("env".into(), JsonValue::from(rec.env));
    out.insert("app_id".into(), JsonValue::from(rec.app_id));
    out.insert("kind".into(), JsonValue::from(rec.kind));
    out.insert(
        "exit_code".into(),
        JsonValue::Number(JsonNumber::Int(rec.exit_code)),
    );
    out.insert("exit_reason".into(), JsonValue::from(rec.exit_reason));
    out.insert(
        "started_unix_ms".into(),
        JsonValue::Number(JsonNumber::Int(rec.started_unix_ms)),
    );
    out.insert(
        "exited_unix_ms".into(),
        JsonValue::Number(JsonNumber::Int(rec.exited_unix_ms)),
    );
    out.insert("tags_json".into(), JsonValue::from(rec.tags_json));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}
