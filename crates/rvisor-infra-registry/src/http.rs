//! Minimal zero-dependency HTTP/1.1 server for `rvisor-infra-registry`.
//!
//! Endpoints:
//! - `GET /healthz`
//! - `POST /v1/templates/<name>`
//! - `GET /v1/templates/<name>[?epoch=<u32>]`
//! - `DELETE /v1/templates/<name>[?epoch=<u32>]`
//! - `POST /v1/snapshots/<id>`
//! - `GET /v1/snapshots/<id>`
//! - `DELETE /v1/snapshots/<id>`
//! - `POST /v1/gc/run`

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_blob::{format_key, parse_key};

use crate::error::RegistryError;
use crate::gc::{GarbageCollector, GcReport};
use crate::registry::ManifestRegistry;
use crate::state::{ManifestMetadata, SnapshotEntry, TemplateEntry, write_atomic_synced};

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

    fn write_to(&self, stream: &mut TcpStream) -> io::Result<()> {
        let header = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len(),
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
}

impl RegistryHttpHandler {
    /// Create a new HTTP handler backed by `registry` and `gc`.
    pub fn new(registry: Arc<ManifestRegistry>, gc: Arc<GarbageCollector>) -> Self {
        Self { registry, gc }
    }

    /// Dispatch a parsed [`HttpRequest`] into an [`HttpResponse`].
    pub fn handle(&self, req: &HttpRequest) -> HttpResponse {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/healthz") => HttpResponse::text(200, "OK", "ok\n"),
            ("POST", "/v1/gc/run") => self.handle_gc_run(),
            (method, path) if path.starts_with("/v1/templates/") => {
                let name = &path["/v1/templates/".len()..];
                if !is_valid_segment(name) {
                    return HttpResponse::json_error(400, "Bad Request", "invalid template name");
                }
                match method {
                    "POST" => self.handle_post_template(name, &req.body),
                    "GET" => self.handle_get_template(name, req.query.as_deref()),
                    "DELETE" => self.handle_delete_template(name, req.query.as_deref()),
                    _ => HttpResponse::json_error(
                        405,
                        "Method Not Allowed",
                        "unsupported method for /v1/templates/<name>",
                    ),
                }
            }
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

    fn handle_post_template(&self, name: &str, body: &[u8]) -> HttpResponse {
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
            Ok(id) => id,
            Err(err) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    &format!("invalid manifest blob key: {err}"),
                );
            }
        };

        let schema_epoch = match obj.get("schema_epoch") {
            None => 0u32,
            Some(JsonVal::Num(n)) => match u32::try_from(*n) {
                Ok(v) => v,
                Err(_) => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'schema_epoch' exceeds u32",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'schema_epoch' must be an unsigned integer",
                );
            }
        };

        let shape_class = match obj.get("shape_class") {
            None | Some(JsonVal::Null) => None,
            Some(JsonVal::Num(n)) => match u32::try_from(*n) {
                Ok(v) => Some(v),
                Err(_) => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'shape_class' exceeds u32",
                    );
                }
            },
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'shape_class' must be an unsigned integer",
                );
            }
        };

        let min_build = match obj.get("min_build") {
            None | Some(JsonVal::Null) => None,
            Some(JsonVal::Str(s)) => Some(s.clone()),
            Some(_) => {
                return HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'min_build' must be a string",
                );
            }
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

    fn handle_get_template(&self, name: &str, query: Option<&str>) -> HttpResponse {
        if let Some(epoch_str) = query_param(query, "epoch") {
            let epoch: u32 = match epoch_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "invalid query parameter 'epoch'",
                    );
                }
            };
            let Some((manifest, meta)) = self
                .registry
                .resolve_template_with_metadata(name, Some(epoch))
            else {
                return HttpResponse::json_error(404, "Not Found", "template or epoch not found");
            };
            let manifest_key = format_key(&manifest).unwrap_or_default();
            let mut out = format!(
                "{{\"name\":\"{}\",\"schema_epoch\":{},\"manifest\":\"{}\"",
                json_escape(name),
                epoch,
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
            return HttpResponse::json(200, "OK", out);
        }

        let Some(entry) = self.registry.get_template(name) else {
            return HttpResponse::json_error(404, "Not Found", "template not found");
        };
        let meta = self.registry.get_manifest_metadata(&entry.current_manifest);
        HttpResponse::json(200, "OK", format_template_json(&entry, meta.as_ref()))
    }

    fn handle_delete_template(&self, name: &str, query: Option<&str>) -> HttpResponse {
        if let Some(epoch_str) = query_param(query, "epoch") {
            let epoch: u32 = match epoch_str.parse() {
                Ok(v) => v,
                Err(_) => {
                    return HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "invalid query parameter 'epoch'",
                    );
                }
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
}

/// Listening HTTP/1.1 server for `rvisor-infra-registry`.
pub struct RegistryHttpServer {
    listener: TcpListener,
    handler: Arc<RegistryHttpHandler>,
}

impl RegistryHttpServer {
    /// Bind a new HTTP server on `listen_addr` (supports ephemeral `"127.0.0.1:0"`).
    pub fn bind(
        listen_addr: &str,
        registry: Arc<ManifestRegistry>,
        gc: Arc<GarbageCollector>,
    ) -> Result<Self, RegistryError> {
        let listener = TcpListener::bind(listen_addr)?;
        let handler = Arc::new(RegistryHttpHandler::new(registry, gc));
        Ok(Self { listener, handler })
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
        for incoming in self.listener.incoming() {
            match incoming {
                Ok(stream) => {
                    let handler = Arc::clone(&self.handler);
                    thread::spawn(move || {
                        handle_connection(stream, &handler);
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(RegistryError::Io(err)),
            }
        }
        Ok(())
    }
}

fn handle_connection(mut stream: TcpStream, handler: &RegistryHttpHandler) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let response = match read_http_request(&mut stream) {
        Ok(req) => handler.handle(&req),
        Err((status, reason, msg)) => HttpResponse::json_error(status, reason, &msg),
    };

    let _ = response.write_to(&mut stream);
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, (u16, &'static str, String)> {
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

fn is_valid_segment(seg: &str) -> bool {
    !seg.is_empty() && !seg.contains('/') && seg != "." && seg != ".."
}

fn query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

fn map_registry_error(err: RegistryError) -> HttpResponse {
    match err {
        RegistryError::InvalidInput(msg) | RegistryError::InvalidGcConfig(msg) => {
            HttpResponse::json_error(400, "Bad Request", &msg)
        }
        RegistryError::NotFound(msg) => HttpResponse::json_error(404, "Not Found", &msg),
        RegistryError::MarkAborted { .. } => {
            HttpResponse::json_error(409, "Conflict", &err.to_string())
        }
        other => HttpResponse::json_error(500, "Internal Server Error", &other.to_string()),
    }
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

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated escape in JSON string".into());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err("truncated \\u escape in JSON string".into());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| "invalid \\u escape".to_owned())?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| "invalid hex in \\u escape".to_owned())?;
                            let ch = char::from_u32(code)
                                .ok_or_else(|| "invalid unicode scalar in \\u escape".to_owned())?;
                            out.push(ch);
                            self.pos += 4;
                        }
                        other => {
                            return Err(format!(
                                "invalid escape character '\\{}' in JSON string",
                                other as char
                            ));
                        }
                    }
                }
                c if c < 0x20 => {
                    return Err("unescaped control character in JSON string".into());
                }
                _ => {
                    // Decode full UTF-8 character starting at self.pos - 1.
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|_| "invalid UTF-8 in JSON string".to_owned())?;
                    let ch = rest.chars().next().expect("non-empty UTF-8 slice");
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err("unterminated JSON string".into())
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
