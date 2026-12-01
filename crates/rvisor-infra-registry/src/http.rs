//! Minimal zero-dependency HTTP/1.1 server for `rvisor-infra-registry`.
//!
//! Endpoints:
//! - `GET /healthz`
//! - `GET /v1/version`
//! - `POST /v1/templates/<name>`
//! - `POST /v1/templates/<name>/upgrade`
//! - `POST /v1/templates/<name>/pin`
//! - `GET /v1/templates/<name>[?epoch=<u32>|?min_epoch=<u32>&max_epoch=<u32>]`
//! - `DELETE /v1/templates/<name>[?epoch=<u32>]`
//! - `POST /v1/snapshots/<id>`
//! - `GET /v1/snapshots/<id>`
//! - `DELETE /v1/snapshots/<id>`
//! - `GET /v1/builds`
//! - `POST /v1/builds/<version>`
//! - `GET /v1/builds/<version>`
//! - `POST /v1/builds/<version>/active`
//! - `DELETE /v1/builds/<version>`
//! - `POST /v1/families`
//! - `GET /v1/families`
//! - `POST /v1/families/<id>/snapshots`
//! - `DELETE /v1/families/<id>/snapshots/<blob_id>`
//! - `DELETE /v1/families/<id>/base_image`
//! - `PUT /v1/profiles`
//! - `GET /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>`
//! - `DELETE /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>`
//! - `POST /v1/gc/run`
//! - `POST /v1/gc/families/run`
//! - `GET /v1/replication/status`
//! - `POST /v1/regions/<id>/state`
//! - `POST /v1/regions/<id>/evacuate`

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls_pki_types::{CertificateDer, ServerName};
use rvisor_blob::split::WardenBuildTrustStore;
use rvisor_blob::{
    BlobClass, BlobId, BlobStore, EvacuationConfig, EvacuationReport, FamilyId, format_key,
    hex_decode_32, parse_key,
};
use rvisor_protocol::{BINARY_VERSION_TAG, X_RVISOR_BINARY_VERSION_HEADER};

use crate::error::RegistryError;
use crate::family::{
    FamilyCollector, FamilyGcReport, FamilyRecord, FamilyRegistry, LeasedProfileHint,
    ProfileHintKey, SnapshotLease, validate_workload_key,
};
use crate::gc::{GarbageCollector, GcReport};
use crate::region::{
    RegionHealthState, RegionReplicationController, RegionStateTransition, ReplicationStatus,
};
use crate::registry::ManifestRegistry;
use crate::state::{
    BuildEntry, ManifestMetadata, SnapshotEntry, TemplateEntry, validate_blob_id,
    write_atomic_synced,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Parsed HTTP/1.1 request.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub body: Vec<u8>,
}

/// Serialized HTTP/1.1 response.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl HttpResponse {
    fn text(status: u16, reason: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: body.into(),
        }
    }

    fn json(status: u16, reason: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json",
            body: body.into(),
        }
    }

    fn json_error(status: u16, reason: &'static str, message: &str) -> Self {
        let escaped = json_escape(message);
        Self::json(status, reason, format!("{{\"error\":\"{escaped}\"}}\n"))
    }

    fn write_to<W: Write>(&self, stream: &mut W) -> io::Result<()> {
        let header = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}: {}\r\nConnection: close\r\n\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len(),
            X_RVISOR_BINARY_VERSION_HEADER,
            BINARY_VERSION_TAG,
        );
        stream.write_all(header.as_bytes())?;
        stream.write_all(&self.body)?;
        stream.flush()
    }
}

/// Shared request handler state for the registry HTTP server.
pub struct RegistryHttpHandler {
    registry: Arc<ManifestRegistry>,
    gc: Arc<GarbageCollector>,
    families: Option<Arc<FamilyRegistry>>,
    family_collector: Option<Arc<FamilyCollector>>,
    replication: Option<Arc<RegionReplicationController>>,
}

impl RegistryHttpHandler {
    /// Create a new HTTP handler backed by `registry` and `gc`.
    pub fn new(registry: Arc<ManifestRegistry>, gc: Arc<GarbageCollector>) -> Self {
        Self {
            registry,
            gc,
            families: None,
            family_collector: None,
            replication: None,
        }
    }

    /// Attach a [`FamilyRegistry`] and [`FamilyCollector`] to serve `/v1/families`,
    /// `/v1/profiles`, and `/v1/gc/families/run`.
    pub fn with_families(
        mut self,
        families: Arc<FamilyRegistry>,
        collector: Arc<FamilyCollector>,
    ) -> Self {
        self.families = Some(families);
        self.family_collector = Some(collector);
        self
    }

    /// Attach a [`RegionReplicationController`] to serve `/v1/replication/status`,
    /// `/v1/regions/<id>/state`, and `/v1/regions/<id>/evacuate`.
    pub fn with_replication(mut self, replication: Arc<RegionReplicationController>) -> Self {
        self.replication = Some(replication);
        self
    }

    /// Configure a [`WardenBuildTrustStore`] and [`BlobStore`] on the underlying registry so
    /// `POST /v1/builds/<version>` cryptographically verifies signed `RVWB` build manifests.
    pub fn with_build_trust_store(
        self,
        trust_store: Arc<WardenBuildTrustStore>,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        self.registry.set_build_trust_store(trust_store, blob_store);
        self
    }

    /// Dispatch a parsed [`HttpRequest`] into an [`HttpResponse`].
    pub fn handle(&self, req: &HttpRequest) -> HttpResponse {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/healthz") => HttpResponse::text(200, "OK", "ok\n"),
            ("GET", "/v1/version") => {
                HttpResponse::text(200, "OK", format!("{BINARY_VERSION_TAG}\n"))
            }
            (_, "/v1/version") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/version",
            ),
            ("POST", "/v1/gc/run") => self.handle_gc_run(),
            (_, "/v1/gc/run") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/gc/run",
            ),
            ("POST", "/v1/gc/families/run") => self.handle_family_gc_run(),
            (_, "/v1/gc/families/run") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/gc/families/run",
            ),
            ("GET", "/v1/replication/status") => self.handle_get_replication_status(),
            (_, "/v1/replication/status") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/replication/status",
            ),
            (method, path) if path.starts_with("/v1/regions/") => {
                self.handle_region_subpath(method, &path["/v1/regions/".len()..], &req.body)
            }
            ("POST", "/v1/families") => self.handle_post_family(&req.body),
            ("GET", "/v1/families") => self.handle_get_families(),
            (_, "/v1/families") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/families",
            ),
            ("PUT", "/v1/profiles") => self.handle_put_profile(&req.body),
            ("GET", "/v1/profiles") => self.handle_get_profile(req.query.as_deref()),
            ("DELETE", "/v1/profiles") => self.handle_delete_profile(req.query.as_deref()),
            (_, "/v1/profiles") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/profiles",
            ),
            ("GET", "/v1/builds") => self.handle_get_builds(),
            (_, "/v1/builds") => HttpResponse::json_error(
                405,
                "Method Not Allowed",
                "unsupported method for /v1/builds",
            ),
            (method, path) if path.starts_with("/v1/builds/") => {
                self.handle_builds_subpath(method, &path["/v1/builds/".len()..], &req.body)
            }
            (method, path) if path.starts_with("/v1/families/") => {
                self.handle_family_subpath(method, &path["/v1/families/".len()..], &req.body)
            }
            (method, path) if path.starts_with("/v1/templates/") => self.handle_template_subpath(
                method,
                &path["/v1/templates/".len()..],
                req.query.as_deref(),
                &req.body,
            ),
            (method, path) if path.starts_with("/v1/snapshots/") => {
                let id = &path["/v1/snapshots/".len()..];
                if !is_valid_segment(id) {
                    return HttpResponse::json_error(400, "Bad Request", "invalid snapshot id");
                }
                match method {
                    "POST" => self.handle_post_snapshot(id, &req.body),
                    "GET" => self.handle_get_snapshot(id),
                    "DELETE" => self.handle_delete_snapshot(id),
                    _ => HttpResponse::json_error(
                        405,
                        "Method Not Allowed",
                        "unsupported method for /v1/snapshots/<id>",
                    ),
                }
            }
            _ => HttpResponse::json_error(404, "Not Found", "unknown endpoint"),
        }
    }

    fn handle_template_subpath(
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

    fn handle_get_builds(&self) -> HttpResponse {
        let builds = self.registry.list_builds();
        HttpResponse::json(200, "OK", format_builds_json(&builds))
    }

    fn handle_builds_subpath(&self, method: &str, rest: &str, body: &[u8]) -> HttpResponse {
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
            Some(JsonVal::Str(s)) => s.as_str(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'build_index'",
                );
            }
        };
        let build_index = match parse_key(build_index_str) {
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
                "field 'build_index' must be an index blob key ('i/<64-hex>')",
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
            Some(JsonVal::Bool(b)) => *b,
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
            Some(JsonVal::Bool(b)) => *b,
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

    fn handle_post_snapshot(&self, id: &str, body: &[u8]) -> HttpResponse {
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let manifest_str = match obj.get("manifest") {
            Some(JsonVal::Str(s)) => s.as_str(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'manifest'",
                );
            }
        };
        let manifest = match parse_key(manifest_str) {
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
            Some(JsonVal::Num(n)) => *n,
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
            Some(JsonVal::Num(n)) => *n,
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'created_unix_ms' must be an unsigned integer",
                );
            }
        };

        let expires_unix_ms = match obj.get("expires_unix_ms") {
            None | Some(JsonVal::Null) => None,
            Some(JsonVal::Num(n)) => Some(*n),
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

    fn handle_get_snapshot(&self, id: &str) -> HttpResponse {
        match self.registry.get_snapshot(id) {
            Some(entry) => HttpResponse::json(200, "OK", format_snapshot_json(&entry)),
            None => HttpResponse::json_error(404, "Not Found", "snapshot not found"),
        }
    }

    fn handle_delete_snapshot(&self, id: &str) -> HttpResponse {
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

    fn handle_gc_run(&self) -> HttpResponse {
        match self.gc.collect() {
            Ok(report) => HttpResponse::json(200, "OK", format_gc_report_json(&report)),
            Err(err) => map_registry_error(err),
        }
    }

    fn require_families(&self) -> Result<&Arc<FamilyRegistry>, HttpResponse> {
        self.families.as_ref().ok_or_else(|| {
            HttpResponse::json_error(503, "Service Unavailable", "family registry not configured")
        })
    }

    fn require_family_collector(&self) -> Result<&Arc<FamilyCollector>, HttpResponse> {
        self.family_collector.as_ref().ok_or_else(|| {
            HttpResponse::json_error(
                503,
                "Service Unavailable",
                "family collector not configured",
            )
        })
    }

    fn handle_post_family(&self, body: &[u8]) -> HttpResponse {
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
                None | Some(JsonVal::Null) => None,
                Some(JsonVal::Str(s)) => match parse_blob_id_param(s) {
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

    fn handle_get_families(&self) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let list = families.list_families();
        HttpResponse::json(200, "OK", format_families_json(&list))
    }

    fn handle_family_subpath(&self, method: &str, rest: &str, body: &[u8]) -> HttpResponse {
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
            Some(JsonVal::Str(s)) => s.as_str(),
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
            Some(JsonVal::Bool(b)) => *b,
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'pinned' must be a boolean",
                );
            }
        };

        let ttl_ms = match obj.get("ttl_ms") {
            None | Some(JsonVal::Null) => None,
            Some(JsonVal::Num(n)) => Some(*n),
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
            Some(JsonVal::Num(n)) => *n,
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

    fn handle_put_profile(&self, body: &[u8]) -> HttpResponse {
        let families = match self.require_families() {
            Ok(f) => f,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };

        let target_blob = match obj.get("target_blob") {
            Some(JsonVal::Str(s)) => match parse_blob_id_param(s) {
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
            Some(JsonVal::Str(s)) => s.clone(),
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing string field 'workload_key'",
                );
            }
        };

        let tenant_id = match obj.get("tenant_id") {
            Some(JsonVal::Num(n)) => *n,
            _ => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing unsigned integer field 'tenant_id'",
                );
            }
        };

        let profile_blob_id = match obj.get("profile_blob_id") {
            Some(JsonVal::Str(s)) => match parse_blob_id_param(s) {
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
            None | Some(JsonVal::Null) => None,
            Some(JsonVal::Str(s)) => match parse_blob_id_param(s) {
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
            Some(JsonVal::Num(n)) => match u32::try_from(*n) {
                Ok(v) => v,
                Err(_) => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'generation' exceeds u32",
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
            Some(JsonVal::Num(n)) => *n,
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

    fn handle_get_profile(&self, query: Option<&str>) -> HttpResponse {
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

    fn handle_delete_profile(&self, query: Option<&str>) -> HttpResponse {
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

    fn handle_family_gc_run(&self) -> HttpResponse {
        let collector = match self.require_family_collector() {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        match collector.collect_direct() {
            Ok(report) if report.failed_families.is_empty() => {
                HttpResponse::json(200, "OK", format_family_gc_report_json(&report))
            }
            Ok(report) => HttpResponse::json(
                500,
                "Internal Server Error",
                format_family_gc_report_json(&report),
            ),
            Err(err) => map_registry_error(err),
        }
    }

    fn require_replication(&self) -> Result<&Arc<RegionReplicationController>, HttpResponse> {
        self.replication.as_ref().ok_or_else(|| {
            HttpResponse::json_error(
                501,
                "Not Implemented",
                "region replication controller not configured",
            )
        })
    }

    fn handle_get_replication_status(&self) -> HttpResponse {
        let replication = match self.require_replication() {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let status = replication.status();
        HttpResponse::json(200, "OK", format_replication_status_json(&status))
    }

    fn handle_region_subpath(&self, method: &str, rest: &str, body: &[u8]) -> HttpResponse {
        let Some((region_id, action)) = rest.split_once('/') else {
            return HttpResponse::json_error(404, "Not Found", "unknown /v1/regions endpoint");
        };
        if !is_valid_segment(region_id) {
            return HttpResponse::json_error(400, "Bad Request", "invalid region id");
        }
        match action {
            "state" => match method {
                "POST" => self.handle_post_region_state(region_id, body),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/regions/<id>/state",
                ),
            },
            "evacuate" => match method {
                "POST" => self.handle_post_region_evacuate(region_id, body),
                _ => HttpResponse::json_error(
                    405,
                    "Method Not Allowed",
                    "unsupported method for /v1/regions/<id>/evacuate",
                ),
            },
            _ => HttpResponse::json_error(404, "Not Found", "unknown /v1/regions endpoint"),
        }
    }

    fn handle_post_region_state(&self, region_id: &str, body: &[u8]) -> HttpResponse {
        let replication = match self.require_replication() {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(&obj, &["state"]) {
            return resp;
        }
        let state_str = match obj.get("state") {
            Some(JsonVal::Str(s)) => s.as_str(),
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'state' must be a string",
                );
            }
            None => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing required field 'state'",
                );
            }
        };
        let state = match RegionHealthState::parse(state_str) {
            Ok(s) => s,
            Err(err) => return map_registry_error(err),
        };
        match replication.set_region_state(region_id, state) {
            Ok(transition) => {
                HttpResponse::json(200, "OK", format_region_state_transition_json(&transition))
            }
            Err(err) => map_registry_error(err),
        }
    }

    fn handle_post_region_evacuate(&self, region_id: &str, body: &[u8]) -> HttpResponse {
        let replication = match self.require_replication() {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        let obj = match parse_json_object(body) {
            Ok(map) => map,
            Err(msg) => return HttpResponse::json_error(400, "Bad Request", &msg),
        };
        if let Err(resp) = reject_unknown_json_keys(
            &obj,
            &[
                "target_region",
                "max_passes",
                "max_blobs",
                "max_closure_depth",
            ],
        ) {
            return resp;
        }
        let target_region = match obj.get("target_region") {
            Some(JsonVal::Str(s)) => s.as_str(),
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'target_region' must be a string",
                );
            }
            None => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "missing required field 'target_region'",
                );
            }
        };

        let mut cfg = EvacuationConfig::default();
        if let Some(val) = obj.get("max_passes") {
            match val {
                JsonVal::Num(n) => {
                    let passes = match u32::try_from(*n).ok().and_then(|v| usize::try_from(v).ok())
                    {
                        Some(v) => v,
                        None => {
                            return HttpResponse::json_error(
                                400,
                                "Bad Request",
                                "field 'max_passes' exceeds u32",
                            );
                        }
                    };
                    cfg.max_passes = passes;
                }
                JsonVal::Null => {}
                _ => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'max_passes' must be an unsigned integer",
                    );
                }
            }
        }
        if let Some(val) = obj.get("max_blobs") {
            match val {
                JsonVal::Num(n) => {
                    let blobs = match usize::try_from(*n) {
                        Ok(v) => v,
                        Err(_) => {
                            return HttpResponse::json_error(
                                400,
                                "Bad Request",
                                "field 'max_blobs' exceeds usize",
                            );
                        }
                    };
                    cfg.max_closure_blobs = blobs;
                }
                JsonVal::Null => {}
                _ => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'max_blobs' must be an unsigned integer",
                    );
                }
            }
        }
        if let Some(val) = obj.get("max_closure_depth") {
            match val {
                JsonVal::Num(n) => {
                    let depth = match usize::try_from(*n) {
                        Ok(v) => v,
                        Err(_) => {
                            return HttpResponse::json_error(
                                400,
                                "Bad Request",
                                "field 'max_closure_depth' exceeds usize",
                            );
                        }
                    };
                    cfg.max_closure_depth = depth;
                }
                JsonVal::Null => {}
                _ => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'max_closure_depth' must be an unsigned integer",
                    );
                }
            }
        }

        match replication.evacuate_region(region_id, target_region, &cfg) {
            Ok(report) => HttpResponse::json(200, "OK", format_evacuation_report_json(&report)),
            Err(err) => map_registry_error(err),
        }
    }
}

/// Listening HTTP/1.1 server for `rvisor-infra-registry`.
pub struct RegistryHttpServer {
    listener: TcpListener,
    handler: RegistryHttpHandler,
    tls_config: Option<Arc<rustls::ServerConfig>>,
}

/// Handle for a background [`RegistryHttpServer`] that shuts down cleanly on [`Self::stop`]
/// or drop.
pub struct RegistryHttpServerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl RegistryHttpServerHandle {
    /// Return the bound local socket address of the running server.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signal the server accept loop to stop and join the listener thread.
    pub fn stop(&mut self) {
        if !self.shutdown.swap(true, Ordering::AcqRel) {
            let wake_addr = match self.addr {
                SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                    SocketAddr::from(([127, 0, 0, 1], v4.port()))
                }
                SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                    SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port()))
                }
                other => other,
            };
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(200));
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RegistryHttpServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl RegistryHttpServer {
    /// Bind a new HTTP server on `listen_addr` (supports ephemeral `"127.0.0.1:0"`).
    pub fn bind(
        listen_addr: &str,
        registry: Arc<ManifestRegistry>,
        gc: Arc<GarbageCollector>,
    ) -> Result<Self, RegistryError> {
        let listener = TcpListener::bind(listen_addr)?;
        let handler = RegistryHttpHandler::new(registry, gc);
        Ok(Self {
            listener,
            handler,
            tls_config: None,
        })
    }

    /// Attach a [`FamilyRegistry`] and [`FamilyCollector`] to serve `/v1/families`,
    /// `/v1/profiles`, and `/v1/gc/families/run`.
    pub fn with_families(
        mut self,
        families: Arc<FamilyRegistry>,
        collector: Arc<FamilyCollector>,
    ) -> Self {
        self.handler = self.handler.with_families(families, collector);
        self
    }

    /// Enable TLS 1.3 (typically mTLS via `rvisor-infra-svid`) on all accepted connections.
    pub fn with_tls_config(mut self, tls_config: Arc<rustls::ServerConfig>) -> Self {
        self.tls_config = Some(tls_config);
        self
    }

    /// Attach a [`RegionReplicationController`] to serve `/v1/replication/status`,
    /// `/v1/regions/<id>/state`, and `/v1/regions/<id>/evacuate`.
    pub fn with_replication(mut self, replication: Arc<RegionReplicationController>) -> Self {
        self.handler = self.handler.with_replication(replication);
        self
    }

    /// Configure a [`WardenBuildTrustStore`] and [`BlobStore`] on the underlying registry so
    /// `POST /v1/builds/<version>` cryptographically verifies signed `RVWB` build manifests.
    pub fn with_build_trust_store(
        mut self,
        trust_store: Arc<WardenBuildTrustStore>,
        blob_store: Arc<dyn BlobStore>,
    ) -> Self {
        self.handler = self.handler.with_build_trust_store(trust_store, blob_store);
        self
    }

    /// Return the bound local socket address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Atomically write the bound `host:port` address to `path` for test/service discovery.
    pub fn write_addr_file(&self, path: &Path) -> Result<(), RegistryError> {
        let addr = self.local_addr()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        write_atomic_synced(parent, path, format!("{addr}\n").as_bytes())
    }

    /// Accept connections and serve HTTP/1.1 requests until the process exits or listener errors.
    pub fn serve_forever(self) -> Result<(), RegistryError> {
        let handler = Arc::new(self.handler);
        let tls_config = self.tls_config;
        for incoming in self.listener.incoming() {
            match incoming {
                Ok(stream) => {
                    let handler = Arc::clone(&handler);
                    let tls_config = tls_config.clone();
                    thread::spawn(move || {
                        handle_connection(stream, &handler, tls_config);
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(RegistryError::Io(err)),
            }
        }
        Ok(())
    }

    /// Spawn the accept loop on a background thread and return a [`RegistryHttpServerHandle`]
    /// that stops the server cleanly on drop.
    pub fn spawn_until_stopped(self) -> io::Result<RegistryHttpServerHandle> {
        let addr = self.listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let listener = self.listener;
        let handler = Arc::new(self.handler);
        let tls_config = self.tls_config;

        let join = thread::spawn(move || {
            while !shutdown_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        if shutdown_thread.load(Ordering::Acquire) {
                            break;
                        }
                        let handler = Arc::clone(&handler);
                        let tls_config = tls_config.clone();
                        thread::spawn(move || {
                            handle_connection(stream, &handler, tls_config);
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        Ok(RegistryHttpServerHandle {
            addr,
            shutdown,
            join: Some(join),
        })
    }
}

/// Parsed HTTP/1.1 response received over mTLS by [`RegistryMtlsClient`].
#[derive(Clone, Debug)]
pub struct MtlsHttpResponse {
    pub status: u16,
    pub reason: String,
    pub content_type: String,
    pub body: Vec<u8>,
    pub peer_certificates: Vec<CertificateDer<'static>>,
}

impl MtlsHttpResponse {
    /// Returns the server's peer certificate chain presented during the TLS 1.3 handshake.
    pub fn peer_certificates(&self) -> &[CertificateDer<'static>] {
        &self.peer_certificates
    }
}

/// Synchronous mTLS 1.3 HTTP/1.1 client for [`RegistryHttpServer`].
#[derive(Clone)]
pub struct RegistryMtlsClient {
    addr: SocketAddr,
    server_name: ServerName<'static>,
    tls_config: Arc<rustls::ClientConfig>,
    timeout: Duration,
}

impl RegistryMtlsClient {
    /// Construct a new synchronous mTLS HTTP/1.1 client targeting `addr`.
    pub fn new(
        addr: SocketAddr,
        server_name: ServerName<'static>,
        tls_config: Arc<rustls::ClientConfig>,
        timeout: Duration,
    ) -> Result<Self, RegistryError> {
        if timeout.is_zero() {
            return Err(RegistryError::InvalidInput(
                "mTLS HTTP client timeout must be non-zero".into(),
            ));
        }
        Ok(Self {
            addr,
            server_name,
            tls_config,
            timeout,
        })
    }

    /// Execute a single HTTP/1.1 request over a fresh TLS 1.3 mTLS connection.
    pub fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> Result<MtlsHttpResponse, RegistryError> {
        send_mtls_http_request(
            self.addr,
            self.server_name.clone(),
            Arc::clone(&self.tls_config),
            method,
            path_and_query,
            body,
            self.timeout,
        )
    }
}

/// Execute a single synchronous HTTP/1.1 request over TLS 1.3 mTLS against [`RegistryHttpServer`].
pub fn send_mtls_http_request(
    addr: SocketAddr,
    server_name: ServerName<'static>,
    tls_config: Arc<rustls::ClientConfig>,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<MtlsHttpResponse, RegistryError> {
    if timeout.is_zero() {
        return Err(RegistryError::InvalidInput(
            "mTLS HTTP client timeout must be non-zero".into(),
        ));
    }
    if method.is_empty()
        || method
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err(RegistryError::InvalidInput(format!(
            "invalid HTTP method {method:?}"
        )));
    }
    if !path_and_query.starts_with('/')
        || path_and_query
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err(RegistryError::InvalidInput(format!(
            "invalid HTTP request target {path_and_query:?}"
        )));
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(RegistryError::InvalidInput(format!(
            "HTTP request body exceeds {MAX_BODY_BYTES} bytes"
        )));
    }

    let deadline = Instant::now() + timeout;
    let stream = TcpStream::connect_timeout(&addr, timeout)?;

    let conn = rustls::ClientConnection::new(tls_config, server_name)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let mut tls_stream = rustls::StreamOwned::new(conn, stream);

    while tls_stream.conn.is_handshaking() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "registry mTLS client handshake timed out",
            )
            .into());
        }
        tls_stream.sock.set_read_timeout(Some(rem))?;
        tls_stream.sock.set_write_timeout(Some(rem))?;
        match tls_stream.conn.complete_io(&mut tls_stream.sock) {
            Ok((0, 0)) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during registry mTLS client handshake",
                )
                .into());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("registry mTLS client handshake timed out: {err}"),
                )
                .into());
            }
            Err(err) => return Err(err.into()),
        }
    }

    let io_rem = deadline.saturating_duration_since(Instant::now());
    if io_rem.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "registry mTLS request timed out after handshake",
        )
        .into());
    }
    tls_stream.sock.set_read_timeout(Some(io_rem))?;
    tls_stream.sock.set_write_timeout(Some(io_rem))?;

    let header = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    tls_stream.write_all(header.as_bytes())?;
    if !body.is_empty() {
        tls_stream.write_all(body)?;
    }
    tls_stream.flush()?;

    let (status, reason, content_type, resp_body) = read_http_response(&mut tls_stream)?;
    let peer_certificates = tls_stream
        .conn
        .peer_certificates()
        .map(|certs| certs.iter().map(|c| c.clone().into_owned()).collect())
        .unwrap_or_default();

    tls_stream.conn.send_close_notify();
    let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);

    Ok(MtlsHttpResponse {
        status,
        reason,
        content_type,
        body: resp_body,
        peer_certificates,
    })
}

fn read_http_response<R: Read>(
    stream: &mut R,
) -> Result<(u16, String, String, Vec<u8>), RegistryError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            if pos > MAX_HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response headers exceed limit",
                )
                .into());
            }
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES + 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceed limit",
            )
            .into());
        }
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF before HTTP response headers",
            )
            .into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_str = std::str::from_utf8(&buf[..header_end]).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP response headers are not valid UTF-8",
        )
    })?;

    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "empty HTTP response status line",
        )
    })?;
    let mut status_parts = status_line.splitn(3, ' ');
    let version = status_parts.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing HTTP response version")
    })?;
    if !version.starts_with("HTTP/1.") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported HTTP response version {version:?}"),
        )
        .into());
    }
    let status_str = status_parts.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing HTTP response status")
    })?;
    let status: u16 = status_str.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid HTTP response status {status_str:?}"),
        )
    })?;
    let reason = status_parts.next().unwrap_or("").to_owned();

    let mut content_length: Option<usize> = None;
    let mut content_type = String::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed HTTP response header line",
            )
            .into());
        };
        let name = name.trim();
        let val = val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported Transfer-Encoding in registry HTTP response",
            )
            .into());
        } else if name.eq_ignore_ascii_case("content-length") {
            let parsed = val.parse::<usize>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid Content-Length in HTTP response",
                )
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting Content-Length headers in HTTP response",
                )
                .into());
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("content-type") {
            content_type = val.to_owned();
        }
    }

    let body_start = header_end + 4;
    let body = match content_length {
        Some(len) => {
            if len > MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("HTTP response body exceeds {MAX_BODY_BYTES} bytes"),
                )
                .into());
            }
            let mut body = Vec::with_capacity(len);
            if buf.len() > body_start {
                let already = &buf[body_start..];
                let take = already.len().min(len);
                body.extend_from_slice(&already[..take]);
            }
            while body.len() < len {
                let remaining = len - body.len();
                let to_read = remaining.min(chunk.len());
                let n = match stream.read(&mut chunk[..to_read]) {
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err.into()),
                };
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while reading HTTP response body",
                    )
                    .into());
                }
                body.extend_from_slice(&chunk[..n]);
            }
            body
        }
        None => {
            let mut body = Vec::new();
            if buf.len() > body_start {
                body.extend_from_slice(&buf[body_start..]);
            }
            if body.len() > MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("HTTP response body exceeds {MAX_BODY_BYTES} bytes"),
                )
                .into());
            }
            loop {
                let n = match stream.read(&mut chunk) {
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err.into()),
                };
                if n == 0 {
                    break;
                }
                if body.len().saturating_add(n) > MAX_BODY_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("HTTP response body exceeds {MAX_BODY_BYTES} bytes"),
                    )
                    .into());
                }
                body.extend_from_slice(&chunk[..n]);
            }
            body
        }
    };

    Ok((status, reason, content_type, body))
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &RegistryHttpHandler,
    tls_config: Option<Arc<rustls::ServerConfig>>,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let Some(tls_config) = tls_config else {
        let response = match read_http_request(&mut stream) {
            Ok(req) => handler.handle(&req),
            Err((status, reason, msg)) => HttpResponse::json_error(status, reason, &msg),
        };
        let _ = response.write_to(&mut stream);
        return;
    };

    let Ok(conn) = rustls::ServerConnection::new(tls_config) else {
        return;
    };
    let mut tls_stream = rustls::StreamOwned::new(conn, stream);
    let handshake_deadline = Instant::now() + IO_TIMEOUT;
    while tls_stream.conn.is_handshaking() {
        let rem = handshake_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return;
        }
        if tls_stream.sock.set_read_timeout(Some(rem)).is_err()
            || tls_stream.sock.set_write_timeout(Some(rem)).is_err()
        {
            return;
        }
        match tls_stream.conn.complete_io(&mut tls_stream.sock) {
            Ok((0, 0)) => return,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = tls_stream
                    .sock
                    .set_write_timeout(Some(Duration::from_secs(1).min(rem)));
                while tls_stream.conn.wants_write() {
                    match tls_stream.conn.write_tls(&mut tls_stream.sock) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = tls_stream.sock.flush();
                return;
            }
        }
    }
    let _ = tls_stream.sock.set_read_timeout(Some(IO_TIMEOUT));
    let _ = tls_stream.sock.set_write_timeout(Some(IO_TIMEOUT));

    let response = match read_http_request(&mut tls_stream) {
        Ok(req) => handler.handle(&req),
        Err((status, reason, msg)) => HttpResponse::json_error(status, reason, &msg),
    };

    if response.write_to(&mut tls_stream).is_ok() {
        tls_stream.conn.send_close_notify();
        let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
    }
}

fn read_http_request<R: Read>(stream: &mut R) -> Result<HttpRequest, (u16, &'static str, String)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((
                431,
                "Request Header Fields Too Large",
                "HTTP headers exceed limit".into(),
            ));
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| (400, "Bad Request", format!("read error: {e}")))?;
        if n == 0 {
            return Err((
                400,
                "Bad Request",
                "unexpected EOF before HTTP headers".into(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = &buf[..header_end];
    let header_str = std::str::from_utf8(header_bytes).map_err(|_| {
        (
            400,
            "Bad Request",
            "HTTP headers are not valid UTF-8".into(),
        )
    })?;

    let mut lines = header_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| (400, "Bad Request", "empty HTTP request".into()))?;

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "Bad Request", "missing HTTP method".into()))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| (400, "Bad Request", "missing HTTP request target".into()))?;
    let version = parts
        .next()
        .ok_or_else(|| (400, "Bad Request", "missing HTTP version".into()))?;
    if !version.starts_with("HTTP/1.") {
        return Err((
            505,
            "HTTP Version Not Supported",
            format!("unsupported HTTP version {version}"),
        ));
    }

    let mut content_length: usize = 0;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err((400, "Bad Request", "malformed HTTP header line".into()));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = val
                .trim()
                .parse::<usize>()
                .map_err(|_| (400, "Bad Request", "invalid Content-Length header".into()))?;
        }
    }

    if content_length > MAX_BODY_BYTES {
        return Err((
            413,
            "Payload Too Large",
            format!("request body exceeds {MAX_BODY_BYTES} bytes"),
        ));
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        let already = &buf[body_start..];
        let take = already.len().min(content_length);
        body.extend_from_slice(&already[..take]);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        let n = stream
            .read(&mut chunk[..to_read])
            .map_err(|e| (400, "Bad Request", format!("body read error: {e}")))?;
        if n == 0 {
            return Err((
                400,
                "Bad Request",
                "unexpected EOF while reading body".into(),
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    Ok(HttpRequest {
        method,
        path,
        query,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

const MAX_SEGMENT_LEN: usize = 256;

fn is_valid_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= MAX_SEGMENT_LEN
        && !seg.contains('/')
        && !seg.contains('\\')
        && seg != "."
        && seg != ".."
        && !seg.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn parse_family_id_segment(seg: &str) -> Result<FamilyId, String> {
    if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid family id {seg:?}"));
    }
    let id = seg
        .parse::<u64>()
        .map_err(|_| format!("family id {seg:?} exceeds u64"))?;
    if id == 0 {
        return Err("family id must be >= 1".into());
    }
    Ok(FamilyId(id))
}

fn parse_blob_id_param(raw: &str) -> Result<BlobId, String> {
    let id = if raw.starts_with("d/") || raw.starts_with("i/") {
        parse_key(raw).map_err(|err| format!("invalid blob key: {err}"))?
    } else if raw.len() == 66 {
        let bytes = raw.as_bytes();
        let tag_hi = decode_lower_hex_nibble(bytes[0])?;
        let tag_lo = decode_lower_hex_nibble(bytes[1])?;
        let digest = hex_decode_32(&raw[2..]).map_err(|err| format!("invalid blob hex: {err}"))?;
        let mut wire = [0u8; BlobId::WIRE_LEN];
        wire[0] = (tag_hi << 4) | tag_lo;
        wire[1..].copy_from_slice(&digest);
        BlobId::from_bytes(wire)
    } else {
        return Err(format!(
            "invalid blob id {raw:?}: expected 'd/<64-hex>', 'i/<64-hex>', or 66 lowercase hex chars"
        ));
    };
    validate_blob_id(&id).map_err(|err| err.to_string())?;
    Ok(id)
}

fn decode_lower_hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(format!(
            "invalid lowercase hex byte {b:#04x} (expected '0'-'9' or 'a'-'f')"
        )),
    }
}

fn decode_any_hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex escape byte {b:#04x}")),
    }
}

fn percent_decode(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("truncated percent-escape in URL".into());
            }
            let hi = decode_any_hex_nibble(bytes[i + 1])?;
            let lo = decode_any_hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "percent-decoded URL component is not valid UTF-8".into())
}

enum TemplateGetQuery {
    Current,
    ExactEpoch(u32),
    EpochRange { min_epoch: u32, max_epoch: u32 },
}

fn parse_template_get_query(query: Option<&str>) -> Result<TemplateGetQuery, String> {
    let Some(q) = query.filter(|q| !q.is_empty()) else {
        return Ok(TemplateGetQuery::Current);
    };

    let mut epoch: Option<&str> = None;
    let mut min_epoch: Option<&str> = None;
    let mut max_epoch: Option<&str> = None;

    for pair in q.split('&') {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| format!("query pair {pair:?} is missing '='"))?;
        match k {
            "epoch" => {
                if epoch.replace(v).is_some() {
                    return Err("duplicate query parameter 'epoch'".into());
                }
            }
            "min_epoch" => {
                if min_epoch.replace(v).is_some() {
                    return Err("duplicate query parameter 'min_epoch'".into());
                }
            }
            "max_epoch" => {
                if max_epoch.replace(v).is_some() {
                    return Err("duplicate query parameter 'max_epoch'".into());
                }
            }
            _ => return Err(format!("unknown query parameter {k:?}")),
        }
    }

    if epoch.is_some() && (min_epoch.is_some() || max_epoch.is_some()) {
        return Err("cannot combine 'epoch' with 'min_epoch'/'max_epoch'".into());
    }

    if let Some(epoch_str) = epoch {
        let parsed = parse_decimal_u32(epoch_str)
            .ok_or_else(|| "invalid query parameter 'epoch'".to_owned())?;
        return Ok(TemplateGetQuery::ExactEpoch(parsed));
    }

    match (min_epoch, max_epoch) {
        (Some(min_str), Some(max_str)) => {
            let min_val = parse_decimal_u32(min_str)
                .ok_or_else(|| "invalid query parameter 'min_epoch'".to_owned())?;
            let max_val = parse_decimal_u32(max_str)
                .ok_or_else(|| "invalid query parameter 'max_epoch'".to_owned())?;
            if min_val > max_val {
                return Err("'min_epoch' must be <= 'max_epoch'".into());
            }
            Ok(TemplateGetQuery::EpochRange {
                min_epoch: min_val,
                max_epoch: max_val,
            })
        }
        (Some(_), None) | (None, Some(_)) => {
            Err("both 'min_epoch' and 'max_epoch' are required".into())
        }
        (None, None) => Ok(TemplateGetQuery::Current),
    }
}

fn reject_unknown_json_keys(
    obj: &BTreeMap<String, JsonVal>,
    allowed: &[&str],
) -> Result<(), HttpResponse> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("unknown JSON field '{key}'"),
            ));
        }
    }
    Ok(())
}

fn parse_required_u32_field(
    obj: &BTreeMap<String, JsonVal>,
    field: &str,
) -> Result<u32, HttpResponse> {
    match obj.get(field) {
        Some(JsonVal::Num(n)) => u32::try_from(*n).map_err(|_| {
            HttpResponse::json_error(400, "Bad Request", &format!("field '{field}' exceeds u32"))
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
fn parse_template_body(
    obj: &BTreeMap<String, JsonVal>,
    require_schema_epoch: bool,
) -> Result<(BlobId, u32, Option<u32>, Option<String>), HttpResponse> {
    let manifest_str = match obj.get("manifest") {
        Some(JsonVal::Str(s)) => s.as_str(),
        _ => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "missing string field 'manifest'",
            ));
        }
    };
    let manifest = parse_key(manifest_str).map_err(|err| {
        HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("invalid manifest blob key: {err}"),
        )
    })?;
    validate_blob_id(&manifest).map_err(map_registry_error)?;
    if manifest.tag.class() != BlobClass::Index {
        return Err(HttpResponse::json_error(
            400,
            "Bad Request",
            "field 'manifest' must be an index blob key",
        ));
    }

    let schema_epoch = if require_schema_epoch {
        parse_required_u32_field(obj, "schema_epoch")?
    } else {
        match obj.get("schema_epoch") {
            None => 0u32,
            Some(JsonVal::Num(n)) => u32::try_from(*n).map_err(|_| {
                HttpResponse::json_error(400, "Bad Request", "field 'schema_epoch' exceeds u32")
            })?,
            Some(_) => {
                return Err(HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'schema_epoch' must be an unsigned integer",
                ));
            }
        }
    };

    let shape_class = match obj.get("shape_class") {
        None | Some(JsonVal::Null) => None,
        Some(JsonVal::Num(n)) => Some(u32::try_from(*n).map_err(|_| {
            HttpResponse::json_error(400, "Bad Request", "field 'shape_class' exceeds u32")
        })?),
        Some(_) => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'shape_class' must be an unsigned integer",
            ));
        }
    };

    let min_build = match obj.get("min_build") {
        None | Some(JsonVal::Null) => None,
        Some(JsonVal::Str(s)) if s.is_empty() => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'min_build' must not be empty",
            ));
        }
        Some(JsonVal::Str(s)) => Some(s.clone()),
        Some(_) => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'min_build' must be a string",
            ));
        }
    };

    Ok((manifest, schema_epoch, shape_class, min_build))
}

/// Parse `query` in one pass into exactly the values of `keys`: every pair needs `=`, keys are
/// matched literally, and missing, duplicate, or unknown keys are rejected.
fn strict_query<'a, const N: usize>(
    query: Option<&'a str>,
    keys: [&str; N],
) -> Result<[&'a str; N], String> {
    let mut vals: [Option<&'a str>; N] = [None; N];
    for pair in query.into_iter().flat_map(|q| q.split('&')) {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| format!("query pair {pair:?} is missing '='"))?;
        let idx = keys
            .iter()
            .position(|key| *key == k)
            .ok_or_else(|| format!("unknown query parameter {k:?}"))?;
        if vals[idx].replace(v).is_some() {
            return Err(format!("duplicate query parameter '{k}'"));
        }
    }
    let mut out = [""; N];
    for (i, val) in vals.into_iter().enumerate() {
        out[i] = val.ok_or_else(|| format!("missing required query parameter '{}'", keys[i]))?;
    }
    Ok(out)
}

fn parse_profile_key_query(query: Option<&str>) -> Result<ProfileHintKey, String> {
    let [raw_target, raw_workload, raw_tenant] =
        strict_query(query, ["target_blob", "workload_key", "tenant_id"])?;
    let target_blob = parse_blob_id_param(&percent_decode(raw_target)?)?;
    let workload_key = percent_decode(raw_workload)?;
    validate_workload_key(&workload_key)?;
    let tenant_id = parse_decimal_u64(raw_tenant)
        .ok_or_else(|| "invalid query parameter 'tenant_id'".to_owned())?;
    Ok(ProfileHintKey {
        target_blob,
        workload_key,
        tenant_id,
    })
}

fn parse_decimal_u32(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn parse_decimal_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn map_registry_error(err: RegistryError) -> HttpResponse {
    match err {
        RegistryError::InvalidInput(msg)
        | RegistryError::InvalidGcConfig(msg)
        | RegistryError::BuildVerificationFailed(msg) => {
            HttpResponse::json_error(400, "Bad Request", &msg)
        }
        RegistryError::UnauthorizedBuild(msg) => HttpResponse::json_error(403, "Forbidden", &msg),
        RegistryError::NotFound(msg) => HttpResponse::json_error(404, "Not Found", &msg),
        RegistryError::MarkAborted { .. }
        | RegistryError::BlobNotUploaded(_)
        | RegistryError::LeaseLapsed(_)
        | RegistryError::BaseImageInUse(_)
        | RegistryError::SweepPaused { .. }
        | RegistryError::RegionBlackout { .. } => {
            HttpResponse::json_error(409, "Conflict", &err.to_string())
        }
        other => HttpResponse::json_error(500, "Internal Server Error", &other.to_string()),
    }
}

fn format_opt_blob_json(id: Option<BlobId>) -> String {
    match id {
        Some(blob) => format!(
            "\"{}\"",
            json_escape(&format_key(&blob).unwrap_or_default())
        ),
        None => "null".to_owned(),
    }
}

fn format_opt_u64_json(val: Option<u64>) -> String {
    match val {
        Some(v) => v.to_string(),
        None => "null".to_owned(),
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
            format_opt_u64_json(fam.earliest_death_ms),
            format_opt_u64_json(fam.last_death_ms),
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
        lease.pinned,
        lease.pin_count,
        lease.lease_expires_ms,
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
        hint.lease_expires_ms,
    )
}

fn format_family_gc_report_json(report: &FamilyGcReport) -> String {
    let failed: Vec<String> = report
        .failed_families
        .iter()
        .map(|(fid, err)| {
            format!(
                "{{\"family_id\":{},\"error\":\"{}\"}}",
                fid.0,
                json_escape(err)
            )
        })
        .collect();
    format!(
        "{{\"dead_families_purged\":{},\"live_families_swept\":{},\"blobs_deleted\":{},\"bytes_deleted\":{},\"blobs_condemned_to_staging\":{},\"bytes_condemned_to_staging\":{},\"metadata_bytes_read\":{},\"index_blobs_read\":{},\"max_reclaim_lag_ms\":{},\"failed_families\":[{}]}}\n",
        report.dead_families_purged,
        report.live_families_swept,
        report.blobs_deleted,
        report.bytes_deleted,
        report.blobs_condemned_to_staging,
        report.bytes_condemned_to_staging,
        report.metadata_bytes_read,
        report.index_blobs_read,
        report.max_reclaim_lag_ms,
        failed.join(","),
    )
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

fn format_gc_report_json(report: &GcReport) -> String {
    format!(
        "{{\"mark_start_ms\":{},\"root_count\":{},\"marked_count\":{},\"scanned_count\":{},\"deleted_count\":{},\"deleted_bytes\":{},\"skipped_fresh_count\":{},\"skipped_reserved_count\":{},\"skipped_version_race_count\":{},\"dangling_ref_count\":{}}}\n",
        report.mark_start_ms,
        report.root_count,
        report.marked_count,
        report.scanned_count,
        report.deleted_count,
        report.deleted_bytes,
        report.skipped_fresh_count,
        report.skipped_reserved_count,
        report.skipped_version_race_count,
        report.dangling_refs.len(),
    )
}

fn format_string_array_json(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(&json_escape(item));
        out.push('"');
    }
    out.push(']');
    out
}

fn format_replication_status_json(status: &ReplicationStatus) -> String {
    let mut groups_json = String::from("{");
    for (idx, (group, members)) in status.groups.iter().enumerate() {
        if idx > 0 {
            groups_json.push(',');
        }
        groups_json.push('"');
        groups_json.push_str(&json_escape(group));
        groups_json.push_str("\":");
        groups_json.push_str(&format_string_array_json(members));
    }
    groups_json.push('}');

    let mut states_json = String::from("{");
    for (idx, (region, state)) in status.region_states.iter().enumerate() {
        if idx > 0 {
            states_json.push(',');
        }
        states_json.push('"');
        states_json.push_str(&json_escape(region));
        states_json.push_str("\":\"");
        states_json.push_str(state.as_str());
        states_json.push('"');
    }
    states_json.push('}');

    let pause_reason = match &status.sweep_pause_reason {
        Some(reason) => format!("\"{}\"", json_escape(reason)),
        None => "null".to_owned(),
    };

    let s = &status.stats;
    format!(
        "{{\"local_region\":\"{}\",\"groups\":{},\"same_group_peers\":{},\"region_states\":{},\"blackout_regions\":{},\"sweep_paused\":{},\"sweep_pause_reason\":{},\"stats\":{{\"enqueued\":{},\"replicated\":{},\"skipped_existing\":{},\"retried\":{},\"failed\":{},\"dropped_queue_full\":{},\"pending\":{},\"eager_fetches\":{},\"eager_fetch_hits\":{},\"blackout_skips\":{}}}}}\n",
        json_escape(&status.local_region),
        groups_json,
        format_string_array_json(&status.same_group_peers),
        states_json,
        format_string_array_json(&status.blackout_regions),
        status.sweep_paused,
        pause_reason,
        s.enqueued,
        s.replicated,
        s.skipped_existing,
        s.retried,
        s.failed,
        s.dropped_queue_full,
        s.pending,
        s.eager_fetches,
        s.eager_fetch_hits,
        s.blackout_skips,
    )
}

fn format_region_state_transition_json(transition: &RegionStateTransition) -> String {
    format!(
        "{{\"region\":\"{}\",\"previous_state\":\"{}\",\"state\":\"{}\",\"blackout\":{}}}\n",
        json_escape(&transition.region),
        transition.previous_state.as_str(),
        transition.state.as_str(),
        transition.blackout,
    )
}

fn format_evacuation_report_json(report: &EvacuationReport) -> String {
    format!(
        "{{\"passes\":{},\"roots_inspected\":{},\"blobs_inspected\":{},\"blobs_copied\":{},\"blobs_already_present\":{},\"bytes_copied\":{},\"converged\":{}}}\n",
        report.passes,
        report.roots_inspected,
        report.blobs_inspected,
        report.blobs_copied,
        report.blobs_already_present,
        report.bytes_copied,
        report.converged,
    )
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// -----------------------------------------------------------------------------
// Minimal flat JSON object parser (zero external dependencies)
// -----------------------------------------------------------------------------

#[derive(Debug, Eq, PartialEq)]
enum JsonVal {
    Str(String),
    Num(u64),
    Bool(bool),
    Null,
}

fn parse_json_object(body: &[u8]) -> Result<BTreeMap<String, JsonVal>, String> {
    let input =
        std::str::from_utf8(body).map_err(|_| "request body is not valid UTF-8".to_owned())?;
    let mut p = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    p.skip_ws();
    p.expect_byte(b'{')?;
    p.skip_ws();

    let mut map = BTreeMap::new();
    if p.peek() == Some(b'}') {
        p.pos += 1;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err("trailing characters after JSON object".into());
        }
        return Ok(map);
    }

    loop {
        p.skip_ws();
        let key = p.parse_string()?;
        p.skip_ws();
        p.expect_byte(b':')?;
        p.skip_ws();
        let val = p.parse_value()?;
        if map.contains_key(&key) {
            return Err(format!("duplicate JSON key {key:?}"));
        }
        map.insert(key, val);
        p.skip_ws();
        match p.peek() {
            Some(b',') => {
                p.pos += 1;
            }
            Some(b'}') => {
                p.pos += 1;
                break;
            }
            _ => return Err("expected ',' or '}' in JSON object".into()),
        }
    }

    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err("trailing characters after JSON object".into());
    }
    Ok(map)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        match self.peek() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(format!(
                "expected '{}' at offset {}",
                expected as char, self.pos
            )),
        }
    }

    /// `self.bytes` is valid UTF-8 and every delimiter is ASCII, so copying raw bytes between
    /// delimiters keeps `out` valid UTF-8 in one pass.
    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = Vec::new();
        loop {
            let b = self.peek().ok_or("unterminated JSON string")?;
            self.pos += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let esc = self.peek().ok_or("unterminated escape in JSON string")?;
                    self.pos += 1;
                    let ch = match esc {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{0008}',
                        b'f' => '\u{000C}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let code = self
                                .bytes
                                .get(self.pos..self.pos + 4)
                                .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
                                .and_then(|h| std::str::from_utf8(h).ok())
                                .and_then(|h| u32::from_str_radix(h, 16).ok())
                                .ok_or("invalid \\u escape in JSON string")?;
                            self.pos += 4;
                            char::from_u32(code).ok_or("invalid unicode scalar in \\u escape")?
                        }
                        other => {
                            return Err(format!(
                                "invalid escape character '\\{}' in JSON string",
                                other as char
                            ));
                        }
                    };
                    out.extend_from_slice(ch.encode_utf8(&mut [0u8; 4]).as_bytes());
                }
                c if c < 0x20 => return Err("unescaped control character in JSON string".into()),
                c => out.push(c),
            }
        }
        String::from_utf8(out).map_err(|_| "invalid UTF-8 in JSON string".into())
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b'0'..=b'9') => self.parse_u64().map(JsonVal::Num),
            Some(b't') if self.consume_literal(b"true") => Ok(JsonVal::Bool(true)),
            Some(b'f') if self.consume_literal(b"false") => Ok(JsonVal::Bool(false)),
            Some(b'n') if self.consume_literal(b"null") => Ok(JsonVal::Null),
            _ => Err(format!("unexpected JSON value at offset {}", self.pos)),
        }
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        let start = self.pos;
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        let digits = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid integer".to_owned())?;
        digits
            .parse::<u64>()
            .map_err(|_| format!("invalid unsigned integer '{digits}'"))
    }

    fn consume_literal(&mut self, lit: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_invalid_data(
        res: Result<(u16, String, String, Vec<u8>), RegistryError>,
        substr: &str,
    ) {
        let err = res.expect_err("expected InvalidData error");
        match err {
            RegistryError::Io(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
                assert!(
                    io_err.to_string().contains(substr),
                    "expected error containing {substr:?}, got {io_err:?}"
                );
            }
            other => panic!("expected RegistryError::Io(InvalidData), got {other:?}"),
        }
    }

    #[test]
    fn read_http_response_rejects_transfer_encoding_alone() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let mut cursor = io::Cursor::new(&raw[..]);
        assert_invalid_data(
            read_http_response(&mut cursor),
            "unsupported Transfer-Encoding in registry HTTP response",
        );
    }

    #[test]
    fn read_http_response_rejects_transfer_encoding_with_content_length() {
        let cases: &[&[u8]] = &[
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\nhello",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nContent-Length: 5\r\n\r\nhello",
        ];
        for raw in cases {
            let mut cursor = io::Cursor::new(*raw);
            assert_invalid_data(
                read_http_response(&mut cursor),
                "unsupported Transfer-Encoding in registry HTTP response",
            );
        }
    }

    #[test]
    fn read_http_response_rejects_conflicting_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello";
        let mut cursor = io::Cursor::new(&raw[..]);
        assert_invalid_data(
            read_http_response(&mut cursor),
            "conflicting Content-Length headers",
        );
    }

    #[test]
    fn read_http_response_enforces_exact_max_header_bytes() {
        let prefix = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Pad: ";
        let exact_pad = MAX_HEADER_BYTES - prefix.len();
        let mut exact_raw = format!("{prefix}{}\r\n\r\nhello", "a".repeat(exact_pad)).into_bytes();
        let mut exact_cursor = io::Cursor::new(&exact_raw[..]);
        let (status, reason, _ct, body) =
            read_http_response(&mut exact_cursor).expect("exact MAX_HEADER_BYTES should succeed");
        assert_eq!(status, 200);
        assert_eq!(reason, "OK");
        assert_eq!(body, b"hello");

        exact_raw.clear();
        let over_raw = format!("{prefix}{}\r\n\r\nhello", "a".repeat(exact_pad + 1)).into_bytes();
        let mut over_cursor = io::Cursor::new(&over_raw[..]);
        assert_invalid_data(
            read_http_response(&mut over_cursor),
            "HTTP response headers exceed limit",
        );
    }
}
