//! HTTP/1.1 wire parsing, URL/query decoding, error mapping, and flat JSON parsing helpers.

use std::io::{Cursor, Read};

use rvisor_blob::{BlobClass, BlobId, FamilyId, format_key, parse_blob_id_hex, parse_key};
use rvisor_common::json::{Map as JsonMap, Value as JsonValue};

use crate::error::RegistryError;
use crate::family::{ProfileHintKey, validate_workload_key};
use crate::state::validate_blob_id;

use super::{HttpRequest, HttpResponse, MAX_BODY_BYTES, MAX_HEADER_BYTES};

const MAX_SEGMENT_LEN: usize = 256;
const MAX_CHUNK_LINE_BYTES: usize = 1024;
const MAX_TRAILER_LINES: usize = 64;
const MAX_INITIAL_BODY_CAPACITY: usize = 64 * 1024;

pub(crate) fn read_http_request_with_limit<R: Read>(
    stream: &mut R,
    max_oci_body_bytes: usize,
) -> Result<HttpRequest, (u16, &'static str, String)> {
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

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.to_owned(), None),
    };

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err((400, "Bad Request", "malformed HTTP header line".into()));
        };
        let trimmed_name = name.trim();
        let trimmed_val = val.trim();
        headers.push((trimmed_name.to_owned(), trimmed_val.to_owned()));
        if trimmed_name.eq_ignore_ascii_case("content-length") {
            let parsed = trimmed_val
                .parse::<usize>()
                .map_err(|_| (400, "Bad Request", "invalid Content-Length header".into()))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err((
                    400,
                    "Bad Request",
                    "conflicting Content-Length headers".into(),
                ));
            }
            content_length = Some(parsed);
        } else if trimmed_name.eq_ignore_ascii_case("transfer-encoding")
            && trimmed_val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
        {
            is_chunked = true;
        }
    }

    let is_oci_upload_path = (path == "/v2" || path.starts_with("/v2/"))
        && matches!(method.as_str(), "POST" | "PATCH" | "PUT");
    let max_body_bytes = if is_oci_upload_path {
        max_oci_body_bytes
    } else {
        MAX_BODY_BYTES
    };

    let body_start = header_end + 4;
    let body = if is_chunked {
        let mut reader = Cursor::new(&buf[body_start..]).chain(stream);
        read_chunked_body(&mut reader, max_body_bytes)?
    } else {
        let len = content_length.unwrap_or(0);
        if len > max_body_bytes {
            return Err((
                413,
                "Payload Too Large",
                format!("request body exceeds {max_body_bytes} bytes"),
            ));
        }
        let mut body = Vec::with_capacity(len.min(MAX_INITIAL_BODY_CAPACITY));
        if buf.len() > body_start {
            let already = &buf[body_start..];
            let take = already.len().min(len);
            body.extend_from_slice(&already[..take]);
        }
        while body.len() < len {
            let remaining = len - body.len();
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
        body
    };

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
        peer_role: None,
    })
}

fn read_crlf_line<R: Read>(
    reader: &mut R,
    max_len: usize,
) -> Result<String, (u16, &'static str, String)> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if line.len() > max_len {
            return Err((
                400,
                "Bad Request",
                "chunked transfer line exceeds limit".into(),
            ));
        }
        let n = reader
            .read(&mut byte)
            .map_err(|e| (400, "Bad Request", format!("chunked read error: {e}")))?;
        if n == 0 {
            return Err((
                400,
                "Bad Request",
                "unexpected EOF in chunked transfer encoding".into(),
            ));
        }
        line.push(byte[0]);
        if line.ends_with(b"\r\n") {
            line.truncate(line.len() - 2);
            return String::from_utf8(line)
                .map_err(|_| (400, "Bad Request", "non-UTF-8 chunked framing line".into()));
        }
    }
}

fn read_chunked_body<R: Read>(
    reader: &mut R,
    max_body_bytes: usize,
) -> Result<Vec<u8>, (u16, &'static str, String)> {
    let mut body = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let size_line = read_crlf_line(reader, MAX_CHUNK_LINE_BYTES)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() {
            return Err((400, "Bad Request", "empty chunk size line".into()));
        }
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| (400, "Bad Request", "invalid hex chunk size".into()))?;
        if chunk_size == 0 {
            for _ in 0..MAX_TRAILER_LINES {
                let trailer = read_crlf_line(reader, MAX_CHUNK_LINE_BYTES)?;
                if trailer.is_empty() {
                    return Ok(body);
                }
            }
            return Err((400, "Bad Request", "too many chunked trailer lines".into()));
        }
        let new_len = body.len().checked_add(chunk_size).ok_or_else(|| {
            (
                413,
                "Payload Too Large",
                "chunked body size overflow".into(),
            )
        })?;
        if new_len > max_body_bytes {
            return Err((
                413,
                "Payload Too Large",
                format!("request body exceeds {max_body_bytes} bytes"),
            ));
        }
        body.reserve(chunk_size.min(MAX_INITIAL_BODY_CAPACITY));
        let mut remaining = chunk_size;
        while remaining > 0 {
            let to_read = remaining.min(buf.len());
            let n = reader
                .read(&mut buf[..to_read])
                .map_err(|e| (400, "Bad Request", format!("chunk data read error: {e}")))?;
            if n == 0 {
                return Err((
                    400,
                    "Bad Request",
                    "unexpected EOF inside chunk payload".into(),
                ));
            }
            body.extend_from_slice(&buf[..n]);
            remaining -= n;
        }
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|_| {
            (
                400,
                "Bad Request",
                "unexpected EOF after chunk payload".into(),
            )
        })?;
        if &crlf != b"\r\n" {
            return Err((
                400,
                "Bad Request",
                "missing CRLF terminator after chunk payload".into(),
            ));
        }
    }
}

pub(crate) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub(crate) fn is_valid_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= MAX_SEGMENT_LEN
        && !seg.contains('/')
        && !seg.contains('\\')
        && seg != "."
        && seg != ".."
        && !seg.bytes().any(|b| b < 0x20 || b == 0x7f)
}

pub(crate) fn parse_family_id_segment(seg: &str) -> Result<FamilyId, String> {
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

pub(crate) fn parse_blob_id_param(raw: &str) -> Result<BlobId, String> {
    let id = if raw.starts_with("d/") || raw.starts_with("i/") {
        parse_key(raw).map_err(|err| format!("invalid blob key: {err}"))?
    } else if raw.len() == BlobId::WIRE_LEN * 2 {
        parse_blob_id_hex(raw).map_err(|err| format!("invalid blob hex: {err}"))?
    } else {
        return Err(format!(
            "invalid blob id {raw:?}: expected 'd/<64-hex>', 'i/<64-hex>', or 66 hex chars"
        ));
    };
    validate_blob_id(&id).map_err(|err| err.to_string())?;
    Ok(id)
}

pub(crate) fn percent_decode(raw: &str) -> Result<String, String> {
    rvisor_common::http1::percent_decode(raw).map_err(|err| err.to_string())
}

pub(crate) enum TemplateGetQuery {
    Current,
    ExactEpoch(u32),
    EpochRange { min_epoch: u32, max_epoch: u32 },
}

pub(crate) fn parse_template_get_query(query: Option<&str>) -> Result<TemplateGetQuery, String> {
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

#[allow(clippy::result_large_err)]
pub(crate) fn reject_unknown_json_keys(
    obj: &JsonMap<String, JsonValue>,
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

#[allow(clippy::result_large_err)]
pub(crate) fn parse_required_u32_field(
    obj: &JsonMap<String, JsonValue>,
    field: &str,
) -> Result<u32, HttpResponse> {
    match obj.get(field) {
        Some(JsonValue::Number(n)) => match n.as_u64() {
            Some(v) => u32::try_from(v).map_err(|_| {
                HttpResponse::json_error(
                    400,
                    "Bad Request",
                    &format!("field '{field}' exceeds u32"),
                )
            }),
            None => Err(HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("field '{field}' must be an unsigned integer"),
            )),
        },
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
pub(crate) fn parse_template_body(
    obj: &JsonMap<String, JsonValue>,
    require_schema_epoch: bool,
) -> Result<(BlobId, u32, Option<u32>, Option<String>), HttpResponse> {
    let manifest_str = match obj.get("manifest") {
        Some(JsonValue::String(s)) => s.as_str(),
        _ => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "missing string field 'manifest'",
            ));
        }
    };
    let manifest = parse_blob_id_param(manifest_str).map_err(|err| {
        HttpResponse::json_error(
            400,
            "Bad Request",
            &format!("invalid manifest blob key: {err}"),
        )
    })?;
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
            Some(JsonValue::Number(n)) => match n.as_u64() {
                Some(v) => u32::try_from(v).map_err(|_| {
                    HttpResponse::json_error(400, "Bad Request", "field 'schema_epoch' exceeds u32")
                })?,
                None => {
                    return Err(HttpResponse::json_error(
                        400,
                        "Bad Request",
                        "field 'schema_epoch' must be an unsigned integer",
                    ));
                }
            },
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
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Number(n)) => match n.as_u64() {
            Some(v) => Some(u32::try_from(v).map_err(|_| {
                HttpResponse::json_error(400, "Bad Request", "field 'shape_class' exceeds u32")
            })?),
            None => {
                return Err(HttpResponse::json_error(
                    400,
                    "Bad Request",
                    "field 'shape_class' must be an unsigned integer",
                ));
            }
        },
        Some(_) => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'shape_class' must be an unsigned integer",
            ));
        }
    };

    let min_build = match obj.get("min_build") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(s)) if s.is_empty() => {
            return Err(HttpResponse::json_error(
                400,
                "Bad Request",
                "field 'min_build' must not be empty",
            ));
        }
        Some(JsonValue::String(s)) => Some(s.clone()),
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
pub(crate) fn strict_query<'a, const N: usize>(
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

pub(crate) fn parse_profile_key_query(query: Option<&str>) -> Result<ProfileHintKey, String> {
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

pub(crate) fn parse_decimal_u32(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

pub(crate) fn parse_decimal_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

pub(crate) fn map_registry_error(err: RegistryError) -> HttpResponse {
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

pub(crate) fn format_opt_blob_json(id: Option<BlobId>) -> String {
    match id {
        Some(blob) => format!(
            "\"{}\"",
            json_escape(&format_key(&blob).unwrap_or_default())
        ),
        None => "null".to_owned(),
    }
}

pub(crate) fn format_opt_u64_json(val: Option<u64>) -> String {
    match val {
        Some(v) => v.to_string(),
        None => "null".to_owned(),
    }
}

pub(crate) fn format_string_array_json(items: &[String]) -> String {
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

pub(crate) fn json_escape(input: &str) -> String {
    let quoted = rvisor_common::json::to_string(&JsonValue::String(input.to_owned()));
    quoted[1..quoted.len() - 1].to_owned()
}

pub(crate) fn parse_json_object(body: &[u8]) -> Result<JsonMap<String, JsonValue>, String> {
    let val = rvisor_common::json::parse_slice(body, MAX_BODY_BYTES).map_err(|e| e.to_string())?;
    reject_duplicate_json_keys(body)?;
    match val {
        JsonValue::Object(map) => Ok(map),
        _ => Err("JSON root must be an object".to_owned()),
    }
}

/// Reject duplicate object keys anywhere in a previously RFC-8259-validated JSON payload.
fn reject_duplicate_json_keys(body: &[u8]) -> Result<(), String> {
    let mut stack: Vec<Option<std::collections::HashSet<String>>> = Vec::new();
    let mut expect_key = false;
    let mut i = 0usize;
    while i < body.len() {
        match body[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'{' => {
                stack.push(Some(std::collections::HashSet::new()));
                expect_key = true;
                i += 1;
            }
            b'[' => {
                stack.push(None);
                expect_key = false;
                i += 1;
            }
            b'}' | b']' => {
                stack.pop();
                expect_key = false;
                i += 1;
            }
            b',' => {
                expect_key = matches!(stack.last(), Some(Some(_)));
                i += 1;
            }
            b':' => {
                expect_key = false;
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                let mut has_escape = false;
                while i < body.len() {
                    let b = body[i];
                    i += 1;
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                        has_escape = true;
                    } else if b == b'"' {
                        break;
                    }
                }
                if expect_key {
                    let key = if has_escape {
                        match rvisor_common::json::parse_slice(&body[start..i], MAX_BODY_BYTES)
                            .map_err(|e| e.to_string())?
                        {
                            JsonValue::String(s) => s,
                            _ => return Err("invalid JSON object key".to_owned()),
                        }
                    } else {
                        std::str::from_utf8(&body[start + 1..i - 1])
                            .map_err(|_| "invalid UTF-8 in JSON key".to_owned())?
                            .to_owned()
                    };
                    if let Some(Some(keys)) = stack.last_mut()
                        && !keys.insert(key.clone())
                    {
                        return Err(format!("duplicate JSON key '{key}'"));
                    }
                    expect_key = false;
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}
