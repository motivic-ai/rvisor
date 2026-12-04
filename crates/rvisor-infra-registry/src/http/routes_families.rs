//! HTTP route handlers for snapshot families, family snapshot leases, and profile hints.

use std::sync::Arc;

use rvisor_blob::{FamilyId, format_key};
use rvisor_common::json::Value as JsonValue;

use crate::family::{
    FamilyRecord, FamilyRegistry, LeasedProfileHint, ProfileHintKey, SnapshotLease,
};

use super::wire::{
    format_opt_blob_json, format_opt_u64_json, json_escape, map_registry_error,
    parse_blob_id_param, parse_family_id_segment, parse_json_object, parse_profile_key_query,
    percent_decode,
};
use super::{HttpResponse, RegistryHttpHandler};

impl RegistryHttpHandler {
    #[allow(clippy::result_large_err)]
    fn require_families(&self) -> Result<&Arc<FamilyRegistry>, HttpResponse> {
        self.families.as_ref().ok_or_else(|| {
            HttpResponse::json_error(503, "Service Unavailable", "family registry not configured")
        })
    }

    pub(super) fn handle_post_family(&self, body: &[u8]) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };

        let base_image = if body.iter().all(|b| b.is_ascii_whitespace()) {
            None
        } else {
            let obj = match parse_json_object(body) {
                Ok(map) => map,
                Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
            };
            match obj.get("base_image") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::String(s)) => match parse_blob_id_param(s) {
                    Ok(id) => Some(id),
                    Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
                },
                Some(_) => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'base_image' must be a blob id string or null",
                    );
                }
            }
        };

        match families.try_create_family(base_image) {
            Ok(fid) => {
                let base_json = match base_image {
                    Some(id) => {
                        format!("\"{}\"", json_escape(&format_key(&id).unwrap_or_default()))
                    }
                    None => "null".to_owned(),
                };
                HttpResponse::json(
                    200,
                    "OK",
                    format!("{{\"family_id\":{},\"base_image\":{base_json}}}\n", fid.0),
                )
            }
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_get_families(&self) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let list = families.list_families();
        HttpResponse::json(200, "OK", format_families_json(&list))
    }

    pub(super) fn handle_family_subpath(
        &self,
        method: &str,
        rest: &str,
        body: &[u8],
    ) -> HttpResponse {
        let Some((id_str, after_id)) = rest.split_once('/') else {
            return HttpResponse::json_error(400, "Bad Request", "invalid /v1/families/ path");
        };
        let family_id = match parse_family_id_segment(id_str) {
            Ok(fid) => fid,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        if after_id == "base_image" {
            return match method {
                "DELETE" => self.handle_delete_base_image(family_id),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/families/<id>/base_image",
                ),
            };
        }

        if after_id == "snapshots" {
            return match method {
                "POST" => self.handle_post_family_snapshot(family_id, body),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/families/<id>/snapshots",
                ),
            };
        }

        if let Some(raw_blob) = after_id.strip_prefix("snapshots/") {
            if raw_blob.is_empty() {
                return HttpResponse::json_error(400, "Bad Request", "missing snapshot blob id");
            }
            return match method {
                "DELETE" => self.handle_delete_family_snapshot(family_id, raw_blob),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/families/<id>/snapshots/<blob_id>",
                ),
            };
        }

        HttpResponse::json_error(404, "Not Found", "unknown /v1/families endpoint")
    }

    fn handle_post_family_snapshot(&self, family_id: FamilyId, body: &[u8]) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let snapshot_str = match obj.get("snapshot_id") {
            Some(JsonValue::String(s)) => s.as_str(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'snapshot_id'",
                );
            }
        };
        let snapshot_id = match parse_blob_id_param(snapshot_str) {
            Ok(id) => id,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let pinned = match obj.get("pinned") {
            None => false,
            Some(JsonValue::Bool(b)) => *b,
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'pinned' must be a boolean",
                );
            }
        };

        let ttl_ms = match obj.get("ttl_ms") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => Some(v),
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'ttl_ms' must be an unsigned integer",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'ttl_ms' must be an unsigned integer",
                );
            }
        };

        let added_delta_bytes = match obj.get("added_delta_bytes") {
            None => 0u64,
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => v,
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'added_delta_bytes' must be an unsigned integer",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'added_delta_bytes' must be an unsigned integer",
                );
            }
        };

        let res = if pinned {
            families.register_pinned_snapshot(snapshot_id, Some(family_id), added_delta_bytes)
        } else {
            let Some(ttl) = ttl_ms else {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing unsigned integer field 'ttl_ms' for unpinned snapshot",
                );
            };
            families.register_leased_snapshot(snapshot_id, Some(family_id), ttl, added_delta_bytes)
        };

        match res {
            Ok(()) => match families.get_snapshot_lease(&snapshot_id) {
                Some(lease) => HttpResponse::json(200, "OK", format_snapshot_lease_json(&lease)),
                None => HttpResponse::json_error(
                    500,
                    "Internal Server Error",
                    "registered snapshot lease disappeared",
                ),
            },
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_delete_family_snapshot(&self, family_id: FamilyId, raw_blob: &str) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let decoded = match percent_decode(raw_blob) {
            Ok(s) => s,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if decoded.contains("..") {
            return HttpResponse::json_error(400, "Bad Request", "invalid snapshot blob path");
        }
        let snapshot_id = match parse_blob_id_param(&decoded) {
            Ok(id) => id,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        let key_str = format_key(&snapshot_id).unwrap_or_default();
        match families.try_drop_family_snapshot(family_id, &snapshot_id) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!(
                    "{{\"dropped\":true,\"family_id\":{},\"snapshot_id\":\"{}\"}}\n",
                    family_id.0,
                    json_escape(&key_str)
                ),
            ),
            Ok(false) => HttpResponse::json(
                404,
                "Not Found",
                format!(
                    "{{\"dropped\":false,\"family_id\":{},\"snapshot_id\":\"{}\"}}\n",
                    family_id.0,
                    json_escape(&key_str)
                ),
            ),
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_delete_base_image(&self, family_id: FamilyId) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        match families.try_clear_base_image(family_id) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!("{{\"family_id\":{},\"base_image\":null}}\n", family_id.0),
            ),
            Ok(false) => HttpResponse::json_error(404, "Not Found", "family not found"),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_put_profile(&self, body: &[u8]) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let target_blob = match obj.get("target_blob") {
            Some(JsonValue::String(s)) => match parse_blob_id_param(s) {
                Ok(id) => id,
                Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
            },
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'target_blob'",
                );
            }
        };

        let workload_key = match obj.get("workload_key") {
            Some(JsonValue::String(s)) => s.clone(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'workload_key'",
                );
            }
        };

        let tenant_id = match obj.get("tenant_id") {
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => v,
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "missing unsigned integer field 'tenant_id'",
                    );
                }
            },
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing unsigned integer field 'tenant_id'",
                );
            }
        };

        let profile_blob_id = match obj.get("profile_blob_id") {
            Some(JsonValue::String(s)) => match parse_blob_id_param(s) {
                Ok(id) => id,
                Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
            },
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'profile_blob_id'",
                );
            }
        };

        let hot_set_hint_blob_id = match obj.get("hot_set_hint_blob_id") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => match parse_blob_id_param(s) {
                Ok(id) => Some(id),
                Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'hot_set_hint_blob_id' must be a blob id string or null",
                );
            }
        };

        let generation = match obj.get("generation") {
            None => 1u32,
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => match u32::try_from(v) {
                    Ok(v) => v,
                    Err(_) => {
                        return HttpResponse::json_error(
                            400,
                            "Bad Request",
                            "field 'generation' exceeds u32",
                        );
                    }
                },
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'generation' must be an unsigned integer",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'generation' must be an unsigned integer",
                );
            }
        };

        let ttl_ms = match obj.get("ttl_ms") {
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => v,
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "missing unsigned integer field 'ttl_ms'",
                    );
                }
            },
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing unsigned integer field 'ttl_ms'",
                );
            }
        };

        let key = ProfileHintKey {
            target_blob,
            workload_key,
            tenant_id,
        };
        match families.try_put_profile_hint(
            key.clone(),
            profile_blob_id,
            hot_set_hint_blob_id,
            generation,
            ttl_ms,
        ) {
            Ok(hint) => HttpResponse::json(200, "OK", format_profile_hint_json(&key, &hint)),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_get_profile(&self, query: Option<&str>) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };

        let key = match parse_profile_key_query(query) {
            Ok(key) => key,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        match families.get_profile_hint(&key) {
            Some(hint) => HttpResponse::json(200, "OK", format_profile_hint_json(&key, &hint)),
            None => HttpResponse::json_error(404, "Not Found", "profile hint not found"),
        }
    }

    pub(super) fn handle_delete_profile(&self, query: Option<&str>) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let key = match parse_profile_key_query(query) {
            Ok(key) => key,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        match families.try_remove_profile_hint(&key) {
            Ok(true) => HttpResponse::json(200, "OK", "{\"removed\":true}\n"),
            Ok(false) => HttpResponse::json_error(404, "Not Found", "profile hint not found"),
            Err(err) => map_registry_error(err),
        }
    }
}

fn format_families_json(families: &[FamilyRecord]) -> String {
    let mut out = format!("{{\"count\":{},\"families\":[", families.len());
    for (idx, fam) in families.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"family_id\":{},\"base_image\":{},\"live_snapshot_count\":{},\"total_written_bytes\":{},\"dead_snapshot_bytes\":{},\"created_unix_ms\":{},\"earliest_death_ms\":{},\"last_death_ms\":{}}}",
            fam.family_id.0,
            format_opt_blob_json(fam.base_image),
            fam.live_snapshots.len(),
            fam.total_written_bytes,
            fam.dead_snapshot_bytes,
            fam.created_unix_ms,
            format_opt_u64_json(fam.earliest_death_unix_ms),
            format_opt_u64_json(fam.last_death_unix_ms),
        ));
    }
    out.push_str("]}\n");
    out
}

fn format_snapshot_lease_json(lease: &SnapshotLease) -> String {
    let snap = format_key(&lease.snapshot_id).unwrap_or_default();
    let fid = format_opt_u64_json(lease.family_id.map(|f| f.0));
    format!(
        "{{\"family_id\":{fid},\"snapshot_id\":\"{}\",\"pinned\":{},\"pin_count\":{},\"lease_expires_ms\":{},\"added_delta_bytes\":{}}}\n",
        json_escape(&snap),
        lease.is_pinned(),
        lease.pin_count,
        lease.lease_expires_unix_ms(),
        lease.added_delta_bytes,
    )
}

fn format_profile_hint_json(key: &ProfileHintKey, hint: &LeasedProfileHint) -> String {
    let target = format_key(&key.target_blob).unwrap_or_default();
    let prof = format_key(&hint.profile_blob_id).unwrap_or_default();
    let hot = format_opt_blob_json(hint.hot_set_hint_blob_id);
    format!(
        "{{\"target_blob\":\"{}\",\"workload_key\":\"{}\",\"tenant_id\":{},\"profile_blob_id\":\"{}\",\"hot_set_hint_blob_id\":{hot},\"generation\":{},\"lease_expires_ms\":{}}}\n",
        json_escape(&target),
        json_escape(&key.workload_key),
        key.tenant_id,
        json_escape(&prof),
        hint.generation,
        hint.lease_expires_unix_ms,
    )
}
