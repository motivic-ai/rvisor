//! HTTP route handlers for tenant-scoped named images and named snapshots.

use std::collections::BTreeMap;

use rvisor_blob::{BlobClass, BlobId, format_key};
use rvisor_common::json::{Map as JsonMap, Value as JsonValue};
use rvisor_protocol::ProjectId;

use crate::state::{NamedImageEntry, NamedSnapshotEntry, validate_object_name};

use super::wire::{
    format_opt_u64_json, json_escape, map_registry_error, parse_blob_id_param, parse_decimal_u64,
    parse_json_object, reject_unknown_json_keys, strict_query,
};
use super::{HttpResponse, RegistryHttpHandler};

impl RegistryHttpHandler {
    pub(super) fn handle_list_named_images(&self, query: Option<&str>) -> HttpResponse {
        let tenant_id = match parse_tenant_id_query(query) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let images = self.registry.list_named_images(tenant_id);
        HttpResponse::json(200, "OK", format_named_images_json(tenant_id, &images))
    }

    pub(super) fn handle_named_image_subpath(
        &self,
        method: &str,
        name: &str,
        query: Option<&str>,
        body: &[u8],
    ) -> HttpResponse {
        if let Err(err) = validate_object_name(name, "image name") {
            return map_registry_error(err);
        }
        match method {
            "PUT" => self.handle_put_named_image(name, body),
            "GET" => self.handle_get_named_image(name, query),
            "DELETE" => self.handle_delete_named_image(name, query),
            _ => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/images/<name>",
            ),
        }
    }

    fn handle_put_named_image(&self, name: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &[
                "tenant_id",
                "image_blob",
                "description",
                "labels",
                "created_unix_ms",
                "updated_unix_ms",
            ],
        ) {
            return resp;
        }

        let tenant_id = match parse_required_u64_field(&obj, "tenant_id") {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let image_blob = match parse_index_blob_field(&obj, "image_blob") {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let description = match parse_opt_string_field(&obj, "description") {
            Ok(val) => val,
            Err(resp) => return resp,
        };
        let labels = match parse_labels_field(&obj) {
            Ok(val) => val,
            Err(resp) => return resp,
        };
        let created_unix_ms = match parse_opt_u64_field(&obj, "created_unix_ms") {
            Ok(val) => val.unwrap_or(0),
            Err(resp) => return resp,
        };
        let updated_unix_ms = match parse_opt_u64_field(&obj, "updated_unix_ms") {
            Ok(val) => val.unwrap_or(0),
            Err(resp) => return resp,
        };

        let entry = NamedImageEntry {
            tenant_id,
            name: name.to_owned(),
            image_blob,
            created_unix_ms,
            updated_unix_ms,
            description,
            labels,
        };

        match self.registry.put_named_image(entry) {
            Ok(saved) => HttpResponse::json(200, "OK", format_named_image_json(&saved)),
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_get_named_image(&self, name: &str, query: Option<&str>) -> HttpResponse {
        let tenant_id = match parse_tenant_id_query(query) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        match self.registry.get_named_image(tenant_id, name) {
            Some(entry) => HttpResponse::json(200, "OK", format_named_image_json(&entry)),
            None => HttpResponse::json_error(404, "Not Found", "named image not found"),
        }
    }

    fn handle_delete_named_image(&self, name: &str, query: Option<&str>) -> HttpResponse {
        let tenant_id = match parse_tenant_id_query(query) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        match self.registry.delete_named_image(tenant_id, name) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!(
                    "{{\"deleted\":true,\"tenant_id\":{tenant_id},\"name\":\"{}\"}}\n",
                    json_escape(name)
                ),
            ),
            Ok(false) => HttpResponse::json(
                404,
                "Not Found",
                format!(
                    "{{\"deleted\":false,\"tenant_id\":{tenant_id},\"name\":\"{}\"}}\n",
                    json_escape(name)
                ),
            ),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_list_named_snapshots(&self, query: Option<&str>) -> HttpResponse {
        let tenant_id = match parse_tenant_id_query(query) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let snapshots = self.registry.list_named_snapshots(tenant_id);
        HttpResponse::json(
            200,
            "OK",
            format_named_snapshots_json(tenant_id, &snapshots),
        )
    }

    pub(super) fn handle_put_named_snapshot(&self, name: &str, body: &[u8]) -> HttpResponse {
        if let Err(err) = validate_object_name(name, "snapshot name") {
            return map_registry_error(err);
        }
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &[
                "tenant_id",
                "manifest",
                "snapshot_id",
                "expires_unix_ms",
                "labels",
                "created_unix_ms",
                "updated_unix_ms",
            ],
        ) {
            return resp;
        }

        let tenant_id = match parse_required_u64_field(&obj, "tenant_id") {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let manifest = match parse_index_blob_field(&obj, "manifest") {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let snapshot_id = match parse_opt_string_field(&obj, "snapshot_id") {
            Ok(val) => val,
            Err(resp) => return resp,
        };
        let expires_unix_ms = match parse_opt_u64_field(&obj, "expires_unix_ms") {
            Ok(val) => val,
            Err(resp) => return resp,
        };
        let labels = match parse_labels_field(&obj) {
            Ok(val) => val,
            Err(resp) => return resp,
        };
        let created_unix_ms = match parse_opt_u64_field(&obj, "created_unix_ms") {
            Ok(val) => val.unwrap_or(0),
            Err(resp) => return resp,
        };
        let updated_unix_ms = match parse_opt_u64_field(&obj, "updated_unix_ms") {
            Ok(val) => val.unwrap_or(0),
            Err(resp) => return resp,
        };

        let entry = NamedSnapshotEntry {
            tenant_id,
            name: name.to_owned(),
            manifest,
            snapshot_id,
            created_unix_ms,
            updated_unix_ms,
            expires_unix_ms,
            labels,
        };

        match self.registry.put_named_snapshot(entry) {
            Ok(saved) => HttpResponse::json(200, "OK", format_named_snapshot_json(&saved)),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_get_named_snapshot(
        &self,
        name: &str,
        query: Option<&str>,
    ) -> HttpResponse {
        if let Err(err) = validate_object_name(name, "snapshot name") {
            return map_registry_error(err);
        }
        let tenant_id = match parse_tenant_id_query(query) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        match self.registry.get_named_snapshot(tenant_id, name) {
            Some(entry) => HttpResponse::json(200, "OK", format_named_snapshot_json(&entry)),
            None => HttpResponse::json_error(404, "Not Found", "named snapshot not found"),
        }
    }

    pub(super) fn handle_delete_named_snapshot(
        &self,
        name: &str,
        query: Option<&str>,
    ) -> HttpResponse {
        if let Err(err) = validate_object_name(name, "snapshot name") {
            return map_registry_error(err);
        }
        let tenant_id = match parse_tenant_id_query(query) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        match self.registry.delete_named_snapshot(tenant_id, name) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!(
                    "{{\"deleted\":true,\"tenant_id\":{tenant_id},\"name\":\"{}\"}}\n",
                    json_escape(name)
                ),
            ),
            Ok(false) => HttpResponse::json(
                404,
                "Not Found",
                format!(
                    "{{\"deleted\":false,\"tenant_id\":{tenant_id},\"name\":\"{}\"}}\n",
                    json_escape(name)
                ),
            ),
            Err(err) => map_registry_error(err),
        }
    }
}

#[allow(clippy::result_large_err)]
fn parse_tenant_id_query(query: Option<&str>) -> Result<ProjectId, HttpResponse> {
    let [raw_tenant] = strict_query(query, ["tenant_id"])
        .map_err(|msg| HttpResponse::json_error(400, "Bad Request", &msg))?;
    parse_decimal_u64(raw_tenant).ok_or_else(|| {
        HttpResponse::json_error(400, "Bad Request", "invalid query parameter 'tenant_id'")
    })
}

#[allow(clippy::result_large_err)]
fn parse_required_u64_field(
    obj: &JsonMap<String, JsonValue>,
    field: &str,
) -> Result<u64, HttpResponse> {
    match obj.get(field) {
        Some(JsonValue::Number(n)) => n.as_u64().ok_or_else(|| {
            HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("field '{field}' must be an unsigned integer"),
            )
        }),
        Some(_) => Err(HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("field '{field}' must be an unsigned integer"),
        )),
        None => Err(HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("missing unsigned integer field '{field}'"),
        )),
    }
}

#[allow(clippy::result_large_err)]
fn parse_opt_u64_field(
    obj: &JsonMap<String, JsonValue>,
    field: &str,
) -> Result<Option<u64>, HttpResponse> {
    match obj.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Number(n)) => n.as_u64().map(Some).ok_or_else(|| {
            HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("field '{field}' must be an unsigned integer or null"),
            )
        }),
        Some(_) => Err(HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("field '{field}' must be an unsigned integer or null"),
        )),
    }
}

#[allow(clippy::result_large_err)]
fn parse_opt_string_field(
    obj: &JsonMap<String, JsonValue>,
    field: &str,
) -> Result<Option<String>, HttpResponse> {
    match obj.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("field '{field}' must be a string or null"),
        )),
    }
}

#[allow(clippy::result_large_err)]
fn parse_index_blob_field(
    obj: &JsonMap<String, JsonValue>,
    field: &str,
) -> Result<BlobId, HttpResponse> {
    let raw = match obj.get(field) {
        Some(JsonValue::String(s)) => s.as_str(),
        _ => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("missing string field '{field}'"),
            ));
        }
    };
    let id = parse_blob_id_param(raw).map_err(|err| {
        HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("invalid {field} blob key: {err}"),
        )
    })?;
    if id.tag.class() != BlobClass::Index {
        return Err(HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("field '{field}' must be an index blob key ('i/<64-hex>' or 66-hex)"),
        ));
    }
    Ok(id)
}

#[allow(clippy::result_large_err)]
fn parse_labels_field(
    obj: &JsonMap<String, JsonValue>,
) -> Result<BTreeMap<String, String>, HttpResponse> {
    match obj.get("labels") {
        None | Some(JsonValue::Null) => Ok(BTreeMap::new()),
        Some(JsonValue::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                let JsonValue::String(val) = v else {
                    return Err(HttpResponse::json_error(
                        400,
                        "Bad Request",
                        &format!("label '{k}' value must be a string"),
                    ));
                };
                out.insert(k.clone(), val.clone());
            }
            Ok(out)
        }
        Some(_) => Err(HttpResponse::json_error(
            400,
            "Bad Request",
            "field 'labels' must be a JSON object of string values",
        )),
    }
}

fn format_opt_str_json(val: Option<&str>) -> String {
    match val {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".to_owned(),
    }
}

fn format_labels_json(labels: &BTreeMap<String, String>) -> String {
    let mut out = String::from("{");
    for (idx, (k, v)) in labels.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(&json_escape(k));
        out.push_str("\":\"");
        out.push_str(&json_escape(v));
        out.push('"');
    }
    out.push('}');
    out
}

fn format_named_image_object(entry: &NamedImageEntry) -> String {
    let blob = format_key(&entry.image_blob).unwrap_or_default();
    let desc = format_opt_str_json(entry.description.as_deref());
    let labels = format_labels_json(&entry.labels);
    format!(
        "{{\"tenant_id\":{},\"name\":\"{}\",\"image_blob\":\"{}\",\"created_unix_ms\":{},\"updated_unix_ms\":{},\"description\":{desc},\"labels\":{labels}}}",
        entry.tenant_id,
        json_escape(&entry.name),
        json_escape(&blob),
        entry.created_unix_ms,
        entry.updated_unix_ms,
    )
}

fn format_named_image_json(entry: &NamedImageEntry) -> String {
    let mut out = format_named_image_object(entry);
    out.push('\n');
    out
}

fn format_named_images_json(tenant_id: ProjectId, entries: &[NamedImageEntry]) -> String {
    let mut out = format!("{{\"tenant_id\":{tenant_id},\"images\":[");
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format_named_image_object(entry));
    }
    out.push_str("]}\n");
    out
}

fn format_named_snapshot_object(entry: &NamedSnapshotEntry) -> String {
    let manifest = format_key(&entry.manifest).unwrap_or_default();
    let snap_id = format_opt_str_json(entry.snapshot_id.as_deref());
    let expires = format_opt_u64_json(entry.expires_unix_ms);
    let labels = format_labels_json(&entry.labels);
    format!(
        "{{\"tenant_id\":{},\"name\":\"{}\",\"manifest\":\"{}\",\"snapshot_id\":{snap_id},\"created_unix_ms\":{},\"updated_unix_ms\":{},\"expires_unix_ms\":{expires},\"labels\":{labels}}}",
        entry.tenant_id,
        json_escape(&entry.name),
        json_escape(&manifest),
        entry.created_unix_ms,
        entry.updated_unix_ms,
    )
}

fn format_named_snapshot_json(entry: &NamedSnapshotEntry) -> String {
    let mut out = format_named_snapshot_object(entry);
    out.push('\n');
    out
}

fn format_named_snapshots_json(tenant_id: ProjectId, entries: &[NamedSnapshotEntry]) -> String {
    let mut out = format!("{{\"tenant_id\":{tenant_id},\"snapshots\":[");
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format_named_snapshot_object(entry));
    }
    out.push_str("]}\n");
    out
}
