use crate::function_store::FUNCTION_CACHE_AGE_HEADER;
use crate::http::HttpResponse;
use crate::json::{JsonNumber, JsonObject, JsonValue};

use super::model::{
    FunctionPoolEntry, FunctionPoolRecord, FunctionRevision, job_runtime_as_str, job_tier_as_str,
};
use super::store::function_id;

pub(super) fn attach_cache_age(resp: HttpResponse, cache_age_ms: Option<u64>) -> HttpResponse {
    match cache_age_ms {
        Some(age_ms) => resp.with_header(FUNCTION_CACHE_AGE_HEADER, age_ms.to_string()),
        None => resp,
    }
}

pub(super) fn store_unavailable_response(msg: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "function_store_unavailable",
        msg,
    )
    .with_header("Retry-After", "1")
}

pub(super) fn store_conflict_response(msg: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "function_store_conflict",
        msg,
    )
    .with_header("Retry-After", "1")
}

pub(super) fn internal_error_response(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 500, "Internal Server Error", "internal_error", msg)
}

pub(super) fn public_record_fields_to_json(entry: &FunctionPoolEntry) -> JsonObject {
    let rec = &entry.current;
    let mut obj = JsonObject::new();
    obj.insert(
        "id".into(),
        JsonValue::from(function_id(rec.tenant_id, &rec.name, &entry.slot_seed)),
    );
    obj.insert("name".into(), JsonValue::from(rec.name.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert("revision".into(), JsonValue::from(rec.revision));
    if let Some(ref image) = rec.image {
        obj.insert("image".into(), JsonValue::from(image.as_str()));
    }
    obj.insert(
        "vcpus".into(),
        JsonValue::Number(JsonNumber::Float(f64::from(rec.cpu_millis) / 1000.0)),
    );
    obj.insert("ram_mib".into(), JsonValue::from(rec.memory_mib));
    obj.insert("tier".into(), JsonValue::from(job_tier_as_str(rec.tier)));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_as_str(rec.runtime)),
    );
    obj.insert(
        "target_concurrency".into(),
        JsonValue::from(rec.target_concurrency),
    );
    obj.insert(
        "max_concurrency".into(),
        JsonValue::from(rec.max_concurrency),
    );
    obj.insert("min_replicas".into(), JsonValue::from(rec.min_replicas));
    obj.insert("max_replicas".into(), JsonValue::from(rec.max_replicas));
    obj.insert(
        "buffer_replicas".into(),
        JsonValue::from(rec.buffer_replicas),
    );
    obj.insert(
        "scaleup_window_ms".into(),
        JsonValue::from(rec.scaleup_window_ms),
    );
    obj.insert(
        "scaledown_window_ms".into(),
        JsonValue::from(rec.scaledown_window_ms),
    );
    obj.insert("stale_after_ms".into(), JsonValue::from(rec.stale_after_ms));
    if let Some(ms) = rec.queue_age_target_ms {
        obj.insert("queue_age_target_ms".into(), JsonValue::from(ms));
    }
    if let Some(mq) = rec.max_queued {
        obj.insert("max_queued".into(), JsonValue::from(mq));
    }
    obj.insert("init_snapshot".into(), JsonValue::from(rec.init_snapshot));
    if let Some(ref snap_id) = rec.init_snapshot_id {
        obj.insert("init_snapshot_id".into(), JsonValue::from(snap_id.as_str()));
    }
    if let Some(ref base_snap_id) = rec.base_snapshot_id {
        obj.insert(
            "base_snapshot_id".into(),
            JsonValue::from(base_snap_id.as_str()),
        );
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rec.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    obj
}

pub(super) fn internal_record_fields_to_json(rec: &FunctionPoolRecord) -> JsonObject {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(rec.name.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert("revision".into(), JsonValue::from(rec.revision));
    if let Some(ref image) = rec.image {
        obj.insert("image".into(), JsonValue::from(image.as_str()));
    }
    if let Some(ref spec_digest) = rec.spec_digest {
        obj.insert("spec_digest".into(), JsonValue::from(spec_digest.as_str()));
    }
    obj.insert(
        "queue_object_id".into(),
        JsonValue::from(rec.queue_object_id),
    );
    obj.insert("shape_class".into(), JsonValue::from(rec.shape_class));
    obj.insert("cpu_millis".into(), JsonValue::from(rec.cpu_millis));
    obj.insert("memory_mib".into(), JsonValue::from(rec.memory_mib));
    obj.insert("tier".into(), JsonValue::from(job_tier_as_str(rec.tier)));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_as_str(rec.runtime)),
    );
    obj.insert(
        "target_concurrency".into(),
        JsonValue::from(rec.target_concurrency),
    );
    obj.insert(
        "max_concurrency".into(),
        JsonValue::from(rec.max_concurrency),
    );
    obj.insert("min_replicas".into(), JsonValue::from(rec.min_replicas));
    obj.insert("max_replicas".into(), JsonValue::from(rec.max_replicas));
    obj.insert(
        "buffer_replicas".into(),
        JsonValue::from(rec.buffer_replicas),
    );
    obj.insert(
        "scaleup_window_ms".into(),
        JsonValue::from(rec.scaleup_window_ms),
    );
    obj.insert(
        "scaledown_window_ms".into(),
        JsonValue::from(rec.scaledown_window_ms),
    );
    obj.insert("stale_after_ms".into(), JsonValue::from(rec.stale_after_ms));
    if let Some(ms) = rec.queue_age_target_ms {
        obj.insert("queue_age_target_ms".into(), JsonValue::from(ms));
    }
    if let Some(mq) = rec.max_queued {
        obj.insert("max_queued".into(), JsonValue::from(mq));
    }
    obj.insert("init_snapshot".into(), JsonValue::from(rec.init_snapshot));
    if let Some(ref snap_id) = rec.init_snapshot_id {
        obj.insert("init_snapshot_id".into(), JsonValue::from(snap_id.as_str()));
    }
    if let Some(ref base_snap_id) = rec.base_snapshot_id {
        obj.insert(
            "base_snapshot_id".into(),
            JsonValue::from(base_snap_id.as_str()),
        );
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rec.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    obj
}

pub(super) fn revision_to_json(rev: &FunctionRevision, current: bool) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("revision".into(), JsonValue::from(rev.revision));
    if let Some(ref image) = rev.image {
        obj.insert("image".into(), JsonValue::from(image.as_str()));
    }
    if let Some(ref snap_id) = rev.init_snapshot_id {
        obj.insert("init_snapshot_id".into(), JsonValue::from(snap_id.as_str()));
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rev.created_at_unix_ms),
    );
    obj.insert("current".into(), JsonValue::from(current));
    JsonValue::Object(obj)
}

pub(super) fn entry_to_json(entry: &FunctionPoolEntry) -> JsonValue {
    let mut obj = public_record_fields_to_json(entry);
    let revisions: Vec<JsonValue> = entry
        .revisions
        .values()
        .map(|rev| revision_to_json(&rev.meta, rev.meta.revision == entry.current.revision))
        .collect();
    obj.insert("revisions".into(), JsonValue::Array(revisions));
    JsonValue::Object(obj)
}

pub(super) fn push_internal_entry_json(entry: &FunctionPoolEntry, items: &mut Vec<JsonValue>) {
    let mut current_obj = internal_record_fields_to_json(&entry.current);
    current_obj.insert("current".into(), JsonValue::from(true));
    items.push(JsonValue::Object(current_obj));

    for rev in entry.revisions.values() {
        if rev.meta.revision == entry.current.revision {
            continue;
        }
        let mut draining = entry.current.clone();
        draining.revision = rev.meta.revision;
        draining.queue_object_id = rev.meta.queue_object_id;
        draining.image = rev.meta.image.clone();
        draining.spec_digest = rev.meta.spec_digest.clone();
        draining.init_snapshot_id = rev.meta.init_snapshot_id.clone();
        draining.min_replicas = 0;
        draining.buffer_replicas = 0;
        let mut obj = internal_record_fields_to_json(&draining);
        obj.insert("current".into(), JsonValue::from(false));
        items.push(JsonValue::Object(obj));
    }
}

pub(super) fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

pub(super) fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}
