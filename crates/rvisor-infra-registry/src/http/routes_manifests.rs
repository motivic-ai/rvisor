//! HTTP route handlers for templates, retained snapshots, and warden builds.

use rvisor_blob::{BlobClass, BlobId, format_key};
use rvisor_common::json::Value as JsonValue;

use crate::state::{BuildEntry, ManifestMetadata, SnapshotEntry, TemplateEntry};

use super::wire::{
    TemplateGetQuery, is_valid_segment, json_escape, map_registry_error, parse_blob_id_param,
    parse_decimal_u32, parse_json_object, parse_required_u32_field, parse_template_body,
    parse_template_get_query, reject_unknown_json_keys, strict_query,
};
use super::{HttpResponse, RegistryHttpHandler};

impl RegistryHttpHandler {
    pub(super) fn handle_template_subpath(
        &self,
        method: &str,
        rest: &str,
        query: Option<&str>,
        body: &[u8],
    ) -> HttpResponse {
        if let Some((name, action)) = rest.split_once('/') {
            if !is_valid_segment(name) {
                return HttpResponse::json_error(400, "Bad Request", "invalid template name");
            }
            return match action {
                "upgrade" => match method {
                    "POST" => self.handle_post_template_upgrade(name, body),
                    _ => HttpResponse::json_error(
                        405,
                        "Method Not Allowed",
                        "unsupported method for /v1/templates/<name>/upgrade",
                    ),
                },
                "pin" => match method {
                    "POST" => self.handle_post_template_pin(name, body),
                    _ => HttpResponse::json_error(
                        405,
                        "Method Not Allowed",
                        "unsupported method for /v1/templates/<name>/pin",
                    ),
                },
                _ if action.is_empty() || action.contains("..") => {
                    HttpResponse::json_error(400, "Bad Request", "invalid /v1/templates/ path")
                }
                _ => HttpResponse::json_error(404, "Not Found", "unknown /v1/templates endpoint"),
            };
        }

        if !is_valid_segment(rest) {
            return HttpResponse::json_error(400, "Bad Request", "invalid template name");
        }
        match method {
            "POST" => self.handle_post_template(rest, body),
            "GET" => self.handle_get_template(rest, query),
            "DELETE" => self.handle_delete_template(rest, query),
            _ => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/templates/<name>",
            ),
        }
    }

    fn handle_post_template(&self, name: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let (manifest, schema_epoch, shape_class, min_build) =
            match parse_template_body(&obj, false) {
                Ok(parsed) => parsed,
                Err(resp) => return resp,
            };

        let entry = match self
            .registry
            .register_template(name, manifest, schema_epoch)
        {
            Ok(entry) => entry,
            Err(err) => return map_registry_error(err),
        };

        if let Some(sc) = shape_class {
            let meta = ManifestMetadata {
                manifest,
                shape_class: sc,
                min_build: min_build.unwrap_or_else(|| "0.0.0".into()),
                schema_epoch,
            };
            if let Err(err) = self.registry.put_manifest_metadata(meta) {
                return map_registry_error(err);
            }
        }

        let meta = self.registry.get_manifest_metadata(&entry.current_manifest);
        HttpResponse::json(200, "OK", format_template_json(&entry, meta.as_ref()))
    }

    fn handle_post_template_upgrade(&self, name: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &["manifest", "schema_epoch", "shape_class", "min_build"],
        ) {
            return resp;
        }

        let (manifest, schema_epoch, shape_class, min_build) = match parse_template_body(&obj, true)
        {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };

        let entry = match self.registry.upgrade_template(name, manifest, schema_epoch) {
            Ok(entry) => entry,
            Err(err) => return map_registry_error(err),
        };

        if let Some(sc) = shape_class {
            let meta = ManifestMetadata {
                manifest,
                shape_class: sc,
                min_build: min_build.unwrap_or_else(|| "0.0.0".into()),
                schema_epoch,
            };
            if let Err(err) = self.registry.put_manifest_metadata(meta) {
                return map_registry_error(err);
            }
        }

        let meta = self.registry.get_manifest_metadata(&entry.current_manifest);
        HttpResponse::json(200, "OK", format_template_json(&entry, meta.as_ref()))
    }

    fn handle_post_template_pin(&self, name: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &["manifest", "schema_epoch", "shape_class", "min_build"],
        ) {
            return resp;
        }

        let (manifest, schema_epoch, shape_class, min_build) = match parse_template_body(&obj, true)
        {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };

        let entry = match self
            .registry
            .pin_template_manifest(name, schema_epoch, manifest)
        {
            Ok(entry) => entry,
            Err(err) => return map_registry_error(err),
        };

        if let Some(sc) = shape_class {
            let meta = ManifestMetadata {
                manifest,
                shape_class: sc,
                min_build: min_build.unwrap_or_else(|| "0.0.0".into()),
                schema_epoch,
            };
            if let Err(err) = self.registry.put_manifest_metadata(meta) {
                return map_registry_error(err);
            }
        }

        let meta = self.registry.get_manifest_metadata(&entry.current_manifest);
        HttpResponse::json(200, "OK", format_template_json(&entry, meta.as_ref()))
    }

    fn handle_get_template(&self, name: &str, query: Option<&str>) -> HttpResponse {
        let parsed = match parse_template_get_query(query) {
            Ok(q) => q,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        match parsed {
            TemplateGetQuery::Current => {
                let Some(entry) = self.registry.get_template(name) else {
                    return HttpResponse::json_error(404, "Not Found", "template not found");
                };
                let meta = self.registry.get_manifest_metadata(&entry.current_manifest);
                HttpResponse::json(200, "OK", format_template_json(&entry, meta.as_ref()))
            }
            TemplateGetQuery::ExactEpoch(epoch) => {
                let Some((manifest, meta)) = self
                    .registry
                    .resolve_template_with_metadata(name, Some(epoch))
                else {
                    return HttpResponse::json_error(
                        404,
                        "Not Found",
                        "template or epoch not found",
                    );
                };
                HttpResponse::json(
                    200,
                    "OK",
                    format_resolved_template_json(name, epoch, &manifest, meta.as_ref()),
                )
            }
            TemplateGetQuery::EpochRange {
                min_epoch,
                max_epoch,
            } => {
                let Some(entry) = self.registry.get_template(name) else {
                    return HttpResponse::json_error(404, "Not Found", "template not found");
                };
                let Some((resolved_epoch, manifest)) =
                    entry.best_manifest_for_epoch_range(min_epoch, max_epoch)
                else {
                    return HttpResponse::json_error(
                        404,
                        "Not Found",
                        "no template manifest found in requested schema_epoch range",
                    );
                };
                let meta = self.registry.get_manifest_metadata(&manifest);
                HttpResponse::json(
                    200,
                    "OK",
                    format_resolved_template_json(name, resolved_epoch, &manifest, meta.as_ref()),
                )
            }
        }
    }

    fn handle_delete_template(&self, name: &str, query: Option<&str>) -> HttpResponse {
        if let Some(q) = query.filter(|q| !q.is_empty()) {
            let [epoch_str] = match strict_query(Some(q), ["epoch"]) {
                Ok(v) => v,
                Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
            };
            let Some(epoch) = parse_decimal_u32(epoch_str) else {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "invalid query parameter 'epoch'",
                );
            };
            return match self.registry.retire_template_epoch(name, epoch) {
                Ok(true) => HttpResponse::json(
                    200,
                    "OK",
                    format!(
                        "{{\"retired\":true,\"name\":\"{}\",\"schema_epoch\":{epoch}}}\n",
                        json_escape(name)
                    ),
                ),
                Ok(false) => {
                    HttpResponse::json_error(404, "Not Found", "pinned schema_epoch not found")
                }
                Err(err) => map_registry_error(err),
            };
        }

        match self.registry.delete_template(name) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!("{{\"deleted\":true,\"name\":\"{}\"}}\n", json_escape(name)),
            ),
            Ok(false) => HttpResponse::json(
                404,
                "Not Found",
                format!("{{\"deleted\":false,\"name\":\"{}\"}}\n", json_escape(name)),
            ),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_get_builds(&self) -> HttpResponse {
        let builds = self.registry.list_builds();
        HttpResponse::json(200, "OK", format_builds_json(&builds))
    }

    pub(super) fn handle_builds_subpath(
        &self,
        method: &str,
        rest: &str,
        body: &[u8],
    ) -> HttpResponse {
        if let Some((version, action)) = rest.split_once('/') {
            if !is_valid_segment(version) {
                return HttpResponse::json_error(400, "Bad Request", "invalid build version");
            }
            return match action {
                "active" => match method {
                    "POST" => self.handle_post_build_active(version, body),
                    _ => HttpResponse::json_error(
                        405,
                        "Method Not Allowed",
                        "unsupported method for /v1/builds/<version>/active",
                    ),
                },
                _ if action.is_empty() || action.contains("..") => {
                    HttpResponse::json_error(400, "Bad Request", "invalid /v1/builds/ path")
                }
                _ => HttpResponse::json_error(404, "Not Found", "unknown /v1/builds endpoint"),
            };
        }

        if !is_valid_segment(rest) {
            return HttpResponse::json_error(400, "Bad Request", "invalid build version");
        }
        match method {
            "POST" => self.handle_post_build(rest, body),
            "GET" => self.handle_get_build(rest),
            "DELETE" => self.handle_delete_build(rest),
            _ => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/builds/<version>",
            ),
        }
    }

    fn handle_post_build(&self, version: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &[
                "build_index",
                "min_schema_epoch",
                "max_schema_epoch",
                "active",
            ],
        ) {
            return resp;
        }

        let build_index_str = match obj.get("build_index") {
            Some(JsonValue::String(s)) => s.as_str(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'build_index'",
                );
            }
        };
        let build_index = match parse_blob_id_param(build_index_str) {
            Ok(id) => id,
            Err(err) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    &format!("invalid build_index blob key: {err}"),
                );
            }
        };
        if build_index.tag.class() != BlobClass::Index {
            return HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'build_index' must be an index blob key ('i/<64-hex>' or 66-hex)",
            );
        }

        let min_schema_epoch = match parse_required_u32_field(&obj, "min_schema_epoch") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let max_schema_epoch = match parse_required_u32_field(&obj, "max_schema_epoch") {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        if min_schema_epoch > max_schema_epoch {
            return HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'min_schema_epoch' exceeds 'max_schema_epoch'",
            );
        }

        let active = match obj.get("active") {
            None => true,
            Some(JsonValue::Bool(b)) => *b,
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'active' must be a boolean",
                );
            }
        };

        let entry = BuildEntry {
            build_version: version.to_owned(),
            build_index,
            min_schema_epoch,
            max_schema_epoch,
            active,
        };

        match self.registry.register_build(entry.clone()) {
            Ok(()) => HttpResponse::json(200, "OK", format_build_json(&entry)),
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_get_build(&self, version: &str) -> HttpResponse {
        match self.registry.get_build(version) {
            Some(entry) => HttpResponse::json(200, "OK", format_build_json(&entry)),
            None => HttpResponse::json_error(404, "Not Found", "build not found"),
        }
    }

    fn handle_post_build_active(&self, version: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(&obj, &["active"]) {
            return resp;
        }

        let active = match obj.get("active") {
            Some(JsonValue::Bool(b)) => *b,
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing boolean field 'active'",
                );
            }
        };

        match self.registry.set_build_active(version, active) {
            Ok(()) => match self.registry.get_build(version) {
                Some(entry) => HttpResponse::json(200, "OK", format_build_json(&entry)),
                None => HttpResponse::json_error(404, "Not Found", "build not found"),
            },
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_delete_build(&self, version: &str) -> HttpResponse {
        match self.registry.delete_build(version) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!(
                    "{{\"deleted\":true,\"build_version\":\"{}\"}}\n",
                    json_escape(version)
                ),
            ),
            Ok(false) => HttpResponse::json(
                404,
                "Not Found",
                format!(
                    "{{\"deleted\":false,\"build_version\":\"{}\"}}\n",
                    json_escape(version)
                ),
            ),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_post_snapshot(&self, id: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let manifest_str = match obj.get("manifest") {
            Some(JsonValue::String(s)) => s.as_str(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'manifest'",
                );
            }
        };
        let manifest = match parse_blob_id_param(manifest_str) {
            Ok(blob_id) => blob_id,
            Err(err) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    &format!("invalid manifest blob key: {err}"),
                );
            }
        };

        let tenant_id = match obj.get("tenant_id") {
            None => 0u64,
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => v,
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'tenant_id' must be an unsigned integer",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'tenant_id' must be an unsigned integer",
                );
            }
        };

        let created_unix_ms = match obj.get("created_unix_ms") {
            None => self.registry.clock().now_unix_ms(),
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => v,
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'created_unix_ms' must be an unsigned integer",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'created_unix_ms' must be an unsigned integer",
                );
            }
        };

        let expires_unix_ms = match obj.get("expires_unix_ms") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => Some(v),
                None => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'expires_unix_ms' must be an unsigned integer or null",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'expires_unix_ms' must be an unsigned integer or null",
                );
            }
        };

        let entry = SnapshotEntry {
            snapshot_id: id.to_owned(),
            tenant_id,
            manifest,
            created_unix_ms,
            expires_unix_ms,
        };

        match self.registry.register_snapshot(entry.clone()) {
            Ok(()) => HttpResponse::json(200, "OK", format_snapshot_json(&entry)),
            Err(err) => map_registry_error(err),
        }
    }

    pub(super) fn handle_get_snapshot(&self, id: &str) -> HttpResponse {
        match self.registry.get_snapshot(id) {
            Some(entry) => HttpResponse::json(200, "OK", format_snapshot_json(&entry)),
            None => HttpResponse::json_error(404, "Not Found", "snapshot not found"),
        }
    }

    pub(super) fn handle_delete_snapshot(&self, id: &str) -> HttpResponse {
        match self.registry.delete_snapshot(id) {
            Ok(true) => HttpResponse::json(
                200,
                "OK",
                format!(
                    "{{\"deleted\":true,\"snapshot_id\":\"{}\"}}\n",
                    json_escape(id)
                ),
            ),
            Ok(false) => HttpResponse::json(
                404,
                "Not Found",
                format!(
                    "{{\"deleted\":false,\"snapshot_id\":\"{}\"}}\n",
                    json_escape(id)
                ),
            ),
            Err(err) => map_registry_error(err),
        }
    }
}

fn format_resolved_template_json(
    name: &str,
    schema_epoch: u32,
    manifest: &BlobId,
    meta: Option<&ManifestMetadata>,
) -> String {
    let manifest_key = format_key(manifest).unwrap_or_default();
    let mut out = format!(
        "{{\"name\":\"{}\",\"schema_epoch\":{},\"manifest\":\"{}\"",
        json_escape(name),
        schema_epoch,
        json_escape(&manifest_key),
    );
    if let Some(m) = meta {
        out.push_str(&format!(
            ",\"shape_class\":{},\"min_build\":\"{}\"",
            m.shape_class,
            json_escape(&m.min_build)
        ));
    }
    out.push_str("}\n");
    out
}

fn format_build_object(entry: &BuildEntry) -> String {
    let build_index = format_key(&entry.build_index).unwrap_or_default();
    format!(
        "{{\"build_version\":\"{}\",\"build_index\":\"{}\",\"min_schema_epoch\":{},\"max_schema_epoch\":{},\"active\":{}}}",
        json_escape(&entry.build_version),
        json_escape(&build_index),
        entry.min_schema_epoch,
        entry.max_schema_epoch,
        entry.active,
    )
}

fn format_build_json(entry: &BuildEntry) -> String {
    let mut out = format_build_object(entry);
    out.push('\n');
    out
}

fn format_builds_json(builds: &[BuildEntry]) -> String {
    let mut out = String::from("{\"builds\":[");
    for (idx, entry) in builds.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&format_build_object(entry));
    }
    out.push_str("]}\n");
    out
}

fn format_template_json(entry: &TemplateEntry, meta: Option<&ManifestMetadata>) -> String {
    let current = format_key(&entry.current_manifest).unwrap_or_default();
    let mut out = format!(
        "{{\"name\":\"{}\",\"current_manifest\":\"{}\",\"schema_epoch\":{},\"pinned_manifests\":[",
        json_escape(&entry.name),
        json_escape(&current),
        entry.schema_epoch,
    );
    for (idx, (epoch, id)) in entry.pinned_manifests.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let key = format_key(id).unwrap_or_default();
        out.push_str(&format!(
            "{{\"schema_epoch\":{epoch},\"manifest\":\"{}\"}}",
            json_escape(&key)
        ));
    }
    out.push(']');
    if let Some(m) = meta {
        out.push_str(&format!(
            ",\"shape_class\":{},\"min_build\":\"{}\"",
            m.shape_class,
            json_escape(&m.min_build)
        ));
    }
    out.push_str("}\n");
    out
}

fn format_snapshot_json(entry: &SnapshotEntry) -> String {
    let manifest = format_key(&entry.manifest).unwrap_or_default();
    let expires = match entry.expires_unix_ms {
        Some(ts) => ts.to_string(),
        None => "null".to_owned(),
    };
    format!(
        "{{\"snapshot_id\":\"{}\",\"tenant_id\":{},\"manifest\":\"{}\",\"created_unix_ms\":{},\"expires_unix_ms\":{expires}}}\n",
        json_escape(&entry.snapshot_id),
        entry.tenant_id,
        json_escape(&manifest),
        entry.created_unix_ms,
    )
}
