//! HTTP/1.1 wire parsing, URL/query decoding, error mapping, and flat JSON parsing helpers.

use std::collections::BTreeMap;
use std::io::Read;

use rvisor_blob::{BlobClass, BlobId, FamilyId, format_key, hex_decode_32, parse_key};

use crate::error::RegistryError;
use crate::family::{ProfileHintKey, validate_workload_key};
use crate::state::validate_blob_id;

use super::{HttpRequest, HttpResponse, MAX_BODY_BYTES, MAX_HEADER_BYTES};

const MAX_SEGMENT_LEN: usize = 256;

pub(crate) fn read_http_request<R: Read>(
    stream: &mut R,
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
        peer_role: None,
    })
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

pub(crate) fn percent_decode(raw: &str) -> Result<String, String> {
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

#[allow(clippy::result_large_err)]
pub(crate) fn parse_required_u32_field(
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
pub(crate) fn parse_template_body(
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
pub(crate) enum JsonVal {
    Str(String),
    Num(u64),
    Bool(bool),
    Null,
}

pub(crate) fn parse_json_object(body: &[u8]) -> Result<BTreeMap<String, JsonVal>, String> {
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
