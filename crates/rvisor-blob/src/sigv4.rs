//! Pure-Rust HMAC-SHA256, AWS Signature Version 4 (`AWS4-HMAC-SHA256`) request signing,
//! URI percent-encoding, and RFC 7231 / ISO-8601 UTC timestamp utilities.
//!
//! Zero extra external dependencies: built strictly on `sha2::Sha256` and `std`.

use std::collections::BTreeMap;
use std::fmt;

use sha2::{Digest as _, Sha256};

use crate::error::BlobError;
use crate::key::hex_encode;

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// AWS / S3-compatible signing credentials.
///
/// [`fmt::Debug`] redacts `access_key_id`, `secret_access_key` and `session_token` so secrets are never
/// accidentally written to logs or error displays.
#[derive(Clone, Eq, PartialEq)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl S3Credentials {
    /// Construct static access key credentials without a session token.
    pub fn new(access_key_id: impl Into<String>, secret_access_key: impl Into<String>) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
        }
    }

    /// Attach a temporary STS `x-amz-security-token`.
    pub fn with_session_token(mut self, token: impl Into<String>) -> Self {
        self.session_token = Some(token.into());
        self
    }
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Parameters for signing an HTTP request with AWS Signature Version 4.
#[derive(Clone, Debug)]
pub struct SigV4Request<'a> {
    /// HTTP method (`"GET"`, `"HEAD"`, `"PUT"`, `"DELETE"`, ...).
    pub method: &'a str,
    /// Raw (unencoded) URI path starting with `'/'` (e.g. `"/bucket/d/0123..."`).
    pub canonical_path: &'a str,
    /// Raw (unencoded) query parameter `(key, value)` pairs; sorted and encoded during signing.
    pub query: &'a [(String, String)],
    /// HTTP `Host` header value (e.g. `"127.0.0.1:9000"` or `"bucket.s3.amazonaws.com"`).
    pub host: &'a str,
    /// Additional headers to include in the signature (e.g. `range`, `if-match`, `content-type`).
    pub extra_headers: &'a [(String, String)],
    /// Request body bytes (empty slice for `GET`/`HEAD`/`DELETE`).
    pub payload: &'a [u8],
    /// AWS signing region (e.g. `"us-east-1"`).
    pub region: &'a str,
    /// AWS service name (e.g. `"s3"`).
    pub service: &'a str,
    /// Credentials used to derive the signing key.
    pub credentials: &'a S3Credentials,
    /// UTC timestamp in basic ISO-8601 format `"YYYYMMDDTHHMMSSZ"`.
    pub amz_date: &'a str,
}

/// Result of AWS SigV4 signing containing headers to send and intermediate artifacts.
///
/// [`fmt::Debug`] redacts `authorization` and `x_amz_security_token`, and `canonical_request`
/// when it carries a session token.
#[derive(Clone, Eq, PartialEq)]
pub struct SignedHeaders {
    /// Full `Authorization` header value (`AWS4-HMAC-SHA256 Credential=..., SignedHeaders=..., Signature=...`).
    pub authorization: String,
    /// `x-amz-date` header value (`YYYYMMDDTHHMMSSZ`).
    pub x_amz_date: String,
    /// `x-amz-content-sha256` hex payload digest.
    pub x_amz_content_sha256: String,
    /// Optional `x-amz-security-token` value when temporary credentials are used.
    pub x_amz_security_token: Option<String>,
    /// Semicolon-separated sorted lowercase header names covered by the signature.
    pub signed_header_names: String,
    /// Lowercase hex HMAC-SHA256 signature.
    pub signature: String,
    /// Canonical request string (useful for deterministic verification and debugging).
    pub canonical_request: String,
    /// String-to-sign fed into the final HMAC-SHA256.
    pub string_to_sign: String,
}

impl fmt::Debug for SignedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let canonical_request: &dyn fmt::Debug = match self.x_amz_security_token {
            Some(_) => &"[REDACTED]",
            None => &self.canonical_request,
        };
        f.debug_struct("SignedHeaders")
            .field("authorization", &"[REDACTED]")
            .field("x_amz_date", &self.x_amz_date)
            .field("x_amz_content_sha256", &self.x_amz_content_sha256)
            .field(
                "x_amz_security_token",
                &self.x_amz_security_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("signed_header_names", &self.signed_header_names)
            .field("signature", &self.signature)
            .field("canonical_request", canonical_request)
            .field("string_to_sign", &self.string_to_sign)
            .finish()
    }
}

/// Parsed fields from an incoming `Authorization: AWS4-HMAC-SHA256 ...` header.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedAuthorization {
    pub access_key_id: String,
    pub date_stamp: String,
    pub region: String,
    pub service: String,
    pub signed_headers: Vec<String>,
    pub signature: String,
}

/// Compute RFC 2104 HMAC-SHA256 over `data` using `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5Cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Compute lowercase hexadecimal SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(data).into();
    hex_encode(&digest)
}

/// Percent-encode `input` according to AWS SigV4 / RFC 3986 unreserved rules.
///
/// Unreserved bytes (`A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~`) pass through unchanged.
/// Forward slash `'/'` passes through when `encode_slash` is `false` (canonical URI paths)
/// and is encoded as `%2F` when `encode_slash` is `true` (query parameters).
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let keep = matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        ) || (!encode_slash && b == b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Decode a percent-encoded UTF-8 string (`%XX` -> byte).
pub fn uri_decode(input: &str) -> Result<String, BlobError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(BlobError::InvalidFormat(format!(
                    "truncated percent escape in {input:?}"
                )));
            }
            let hi = decode_hex_nibble(bytes[i + 1])?;
            let lo = decode_hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|e| BlobError::InvalidFormat(format!("invalid UTF-8 after URI decode: {e}")))
}

fn decode_hex_nibble(b: u8) -> Result<u8, BlobError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(BlobError::InvalidFormat(format!(
            "invalid hex byte {b:#04x} in percent escape"
        ))),
    }
}

/// Build the SigV4 canonical URI from a raw path.
pub fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('/') {
        uri_encode(path, false)
    } else {
        let mut s = String::with_capacity(path.len() + 1);
        s.push('/');
        s.push_str(&uri_encode(path, false));
        s
    }
}

/// Build the SigV4 canonical query string (sorted by encoded key, then encoded value).
pub fn canonical_query_string(query: &[(String, String)]) -> String {
    if query.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    pairs.sort();
    let mut out = String::new();
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

/// Normalize a header value per SigV4 `trimall`: trim leading/trailing ASCII whitespace
/// and collapse internal runs of spaces/tabs to a single space.
fn normalize_header_value(value: &str) -> String {
    let trimmed = value.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut in_ws = false;
    for ch in trimmed.chars() {
        if ch == ' ' || ch == '\t' {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

/// Derive the SigV4 signing key `HMAC(HMAC(HMAC(HMAC("AWS4" + secret, date), region), service), "aws4_request")`.
fn derive_signing_key(
    secret_access_key: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> [u8; 32] {
    let mut k_secret = Vec::with_capacity(4 + secret_access_key.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret_access_key.as_bytes());

    let k_date = hmac_sha256(&k_secret, date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Sign an HTTP request using AWS Signature Version 4 (`AWS4-HMAC-SHA256`).
pub fn sign_request(req: &SigV4Request<'_>) -> SignedHeaders {
    sign(req, true)
}

/// SigV4 core; `sign_content_sha256` adds the S3-required signed `x-amz-content-sha256` header.
fn sign(req: &SigV4Request<'_>, sign_content_sha256: bool) -> SignedHeaders {
    let payload_hash = sha256_hex(req.payload);

    let mut header_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in req.extra_headers {
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization"
                | "host"
                | "x-amz-content-sha256"
                | "x-amz-date"
                | "x-amz-security-token"
        ) {
            continue;
        }
        header_map
            .entry(lower)
            .or_default()
            .push(normalize_header_value(v));
    }

    header_map.insert("host".into(), vec![normalize_header_value(req.host)]);
    if sign_content_sha256 {
        header_map.insert("x-amz-content-sha256".into(), vec![payload_hash.clone()]);
    }
    header_map.insert(
        "x-amz-date".into(),
        vec![normalize_header_value(req.amz_date)],
    );
    if let Some(tok) = &req.credentials.session_token {
        header_map.insert(
            "x-amz-security-token".into(),
            vec![normalize_header_value(tok)],
        );
    }

    let mut canonical_headers = String::new();
    let mut signed_names = Vec::with_capacity(header_map.len());
    for (name, values) in &header_map {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(&values.join(","));
        canonical_headers.push('\n');
        signed_names.push(name.as_str());
    }
    let signed_header_names = signed_names.join(";");

    let canon_uri = canonical_uri(req.canonical_path);
    let canon_query = canonical_query_string(req.query);
    let method_upper = req.method.to_ascii_uppercase();

    let canonical_request = format!(
        "{method_upper}\n{canon_uri}\n{canon_query}\n{canonical_headers}\n{signed_header_names}\n{payload_hash}"
    );

    let date_stamp = if req.amz_date.len() >= 8 && req.amz_date.is_ascii() {
        &req.amz_date[..8]
    } else {
        req.amz_date
    };
    let credential_scope = format!("{date_stamp}/{}/{}/aws4_request", req.region, req.service);
    let canonical_hash = sha256_hex(canonical_request.as_bytes());
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{credential_scope}\n{canonical_hash}",
        req.amz_date
    );

    let signing_key = derive_signing_key(
        &req.credentials.secret_access_key,
        date_stamp,
        req.region,
        req.service,
    );
    let signature = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_header_names}, Signature={signature}",
        req.credentials.access_key_id
    );

    SignedHeaders {
        authorization,
        x_amz_date: req.amz_date.to_owned(),
        x_amz_content_sha256: payload_hash,
        x_amz_security_token: req.credentials.session_token.clone(),
        signed_header_names,
        signature,
        canonical_request,
        string_to_sign,
    }
}

/// Parse an `Authorization: AWS4-HMAC-SHA256 ...` header value.
pub fn parse_authorization_header(header: &str) -> Option<ParsedAuthorization> {
    let rest = header.trim().strip_prefix("AWS4-HMAC-SHA256 ")?;
    let mut credential: Option<&str> = None;
    let mut signed_headers: Option<&str> = None;
    let mut signature: Option<&str> = None;

    for part in rest.split(',') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("Credential=") {
            credential = Some(val);
        } else if let Some(val) = part.strip_prefix("SignedHeaders=") {
            signed_headers = Some(val);
        } else if let Some(val) = part.strip_prefix("Signature=") {
            signature = Some(val);
        }
    }

    let cred_parts: Vec<&str> = credential?.split('/').collect();
    if cred_parts.len() != 5 || cred_parts[4] != "aws4_request" {
        return None;
    }
    let sh_str = signed_headers?;
    if sh_str.is_empty() {
        return None;
    }
    let sig = signature?;
    if sig.len() != 64 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    Some(ParsedAuthorization {
        access_key_id: cred_parts[0].to_owned(),
        date_stamp: cred_parts[1].to_owned(),
        region: cred_parts[2].to_owned(),
        service: cred_parts[3].to_owned(),
        signed_headers: sh_str.split(';').map(str::to_owned).collect(),
        signature: sig.to_ascii_lowercase(),
    })
}

/// Verify an incoming HTTP request's AWS SigV4 signature against known `credentials`.
pub fn verify_request_signature(
    method: &str,
    raw_path: &str,
    query: &[(String, String)],
    headers: &[(String, String)],
    payload: &[u8],
    credentials: &S3Credentials,
) -> bool {
    let Some(auth_val) = header_lookup(headers, "authorization") else {
        return false;
    };
    let Some(parsed) = parse_authorization_header(auth_val) else {
        return false;
    };
    if parsed.access_key_id != credentials.access_key_id {
        return false;
    }
    let Some(amz_date) = header_lookup(headers, "x-amz-date") else {
        return false;
    };
    if !amz_date.starts_with(&parsed.date_stamp) {
        return false;
    }

    // Enforce session token match if credentials carry a session token.
    if credentials.session_token.as_deref() != header_lookup(headers, "x-amz-security-token") {
        return false;
    }

    let payload_hash = sha256_hex(payload);
    if let Some(sent_hash) = header_lookup(headers, "x-amz-content-sha256")
        && !constant_time_eq(sent_hash.as_bytes(), payload_hash.as_bytes())
        && sent_hash != "UNSIGNED-PAYLOAD"
    {
        return false;
    }
    let effective_payload_hash =
        header_lookup(headers, "x-amz-content-sha256").unwrap_or(&payload_hash);

    // Build canonical headers strictly from the headers listed in SignedHeaders.
    let mut header_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in headers {
        header_map
            .entry(k.to_ascii_lowercase())
            .or_default()
            .push(normalize_header_value(v));
    }

    let mut canonical_headers = String::new();
    for name in &parsed.signed_headers {
        let Some(vals) = header_map.get(name) else {
            return false;
        };
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(&vals.join(","));
        canonical_headers.push('\n');
    }

    let signed_header_names = parsed.signed_headers.join(";");
    let canon_uri = canonical_uri(raw_path);
    let canon_query = canonical_query_string(query);
    let canonical_request = format!(
        "{}\n{canon_uri}\n{canon_query}\n{canonical_headers}\n{signed_header_names}\n{effective_payload_hash}",
        method.to_ascii_uppercase()
    );
    let credential_scope = format!(
        "{}/{}/{}/aws4_request",
        parsed.date_stamp, parsed.region, parsed.service
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signing_key = derive_signing_key(
        &credentials.secret_access_key,
        &parsed.date_stamp,
        &parsed.region,
        &parsed.service,
    );
    let expected = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    constant_time_eq(expected.as_bytes(), parsed.signature.as_bytes())
}

fn header_lookup<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Pure-integer UTC date/time formatting and parsing (Howard Hinnant algorithm)
// ---------------------------------------------------------------------------

/// Convert days since Unix epoch (`1970-01-01`) to proleptic Gregorian `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u32, d as u32)
}

/// Convert proleptic Gregorian `(year, month 1..=12, day 1..=31)` to days since `1970-01-01`.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + (doe as i64) - 719_468
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Format Unix seconds as AWS SigV4 `x-amz-date` (`"YYYYMMDDTHHMMSSZ"`).
pub fn format_amz_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Format Unix seconds as RFC 7231 IMF-fixdate (`"Sun, 06 Nov 1994 08:49:37 GMT"`).
pub fn format_http_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    let weekday = (days + 4).rem_euclid(7) as usize;
    let wd_str = WEEKDAYS[weekday];
    let mon_str = MONTHS[(month - 1) as usize];
    format!("{wd_str}, {day:02} {mon_str} {year:04} {hour:02}:{minute:02}:{second:02} GMT")
}

/// Format Unix milliseconds as ISO-8601 UTC (`"2013-05-24T00:00:00.000Z"`).
pub fn format_iso8601_utc_ms(unix_ms: u64) -> String {
    let unix_secs = unix_ms / 1_000;
    let ms = unix_ms % 1_000;
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// Parse an RFC 7231 IMF-fixdate (`"Sun, 06 Nov 1994 08:49:37 GMT"`) into Unix milliseconds.
pub fn parse_http_date_ms(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    let (_, rest) = trimmed.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }

    let day: u32 = parts[0].parse().ok()?;
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(parts[1]))
        .map(|idx| (idx + 1) as u32)?;
    let year: i32 = parts[2].parse().ok()?;
    if year < 1970 || day == 0 || day > days_in_month(year, month) {
        return None;
    }

    let time_parts: Vec<&str> = parts[3].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: u64 = time_parts[0].parse().ok()?;
    let minute: u64 = time_parts[1].parse().ok()?;
    let second: u64 = time_parts[2].parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    secs.checked_mul(1_000)
}

/// Parse an ISO-8601 UTC timestamp (`"2013-05-24T00:00:00Z"`, `"2013-05-24T00:00:00.123Z"`,
/// or `"+00:00"` UTC offset) into Unix milliseconds.
pub fn parse_iso8601_utc_ms(input: &str) -> Option<u64> {
    let raw = input.trim();
    let trimmed = raw
        .strip_suffix('Z')
        .or_else(|| raw.strip_suffix("+00:00"))?;
    let (date_part, time_part) = trimmed.split_once('T')?;
    let d: Vec<&str> = date_part.split('-').collect();
    if d.len() != 3 {
        return None;
    }
    let year: i32 = d[0].parse().ok()?;
    let month: u32 = d[1].parse().ok()?;
    let day: u32 = d[2].parse().ok()?;
    if year < 1970 || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }

    let (hms, frac_ms) = if let Some((hms, frac)) = time_part.split_once('.') {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Scale fractional seconds to milliseconds (pad right with zeros or truncate beyond 3).
        let mut ms_digits = [b'0'; 3];
        for (dst, &src) in ms_digits.iter_mut().zip(frac.as_bytes().iter()) {
            *dst = src;
        }
        let ms_str = std::str::from_utf8(&ms_digits).ok()?;
        let ms: u64 = ms_str.parse().ok()?;
        (hms, ms)
    } else {
        (time_part, 0u64)
    };

    let t: Vec<&str> = hms.split(':').collect();
    if t.len() != 3 {
        return None;
    }
    let hour: u64 = t[0].parse().ok()?;
    let minute: u64 = t[1].parse().ok()?;
    let second: u64 = t[2].parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    secs.checked_mul(1_000)?.checked_add(frac_ms)
}

// ---------------------------------------------------------------------------
// Minimal RFC 1321 MD5 & RFC 4648 Base64 (for S3 Content-MD5 headers)
// ---------------------------------------------------------------------------

/// Compute RFC 1321 MD5 digest over `data` (used strictly for S3 `Content-MD5` integrity
/// headers such as `PUT /<bucket>?lifecycle`, never for cryptographic security).
pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    #[rustfmt::skip]
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            let off = i * 4;
            *w = u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Encode `data` using standard RFC 4648 base64 with `=` padding.
pub(crate) fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let (chunks, rem) = data.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match rem {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4231_hmac_sha256_vectors() {
        // Test Case 1: Key = 20 bytes of 0x0b, Data = "Hi There"
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        assert_eq!(
            hex_encode(&mac1),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // Test Case 2: Key = "Jefe", Data = "what do ya want for nothing?"
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac2),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        // Test Case 6: Key > 64 bytes (131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &key6,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex_encode(&mac6),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn official_aws_s3_sigv4_vectors() {
        let creds = S3Credentials::new(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );

        // Official AWS S3 SigV4 Example 1: GET Object with Range header
        let signed_get = sign_request(&SigV4Request {
            method: "GET",
            canonical_path: "/test.txt",
            query: &[],
            host: "examplebucket.s3.amazonaws.com",
            extra_headers: &[("Range".into(), "bytes=0-9".into())],
            payload: b"",
            region: "us-east-1",
            service: "s3",
            credentials: &creds,
            amz_date: "20130524T000000Z",
        });
        assert_eq!(
            signed_get.signature,
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(
            signed_get.signed_header_names,
            "host;range;x-amz-content-sha256;x-amz-date"
        );

        // Official AWS S3 SigV4 Example 2: PUT Object with special char '$' and payload
        let signed_put = sign_request(&SigV4Request {
            method: "PUT",
            canonical_path: "/test$file.text",
            query: &[],
            host: "examplebucket.s3.amazonaws.com",
            extra_headers: &[
                ("Date".into(), "Fri, 24 May 2013 00:00:00 GMT".into()),
                ("x-amz-storage-class".into(), "REDUCED_REDUNDANCY".into()),
            ],
            payload: b"Welcome to Amazon S3.",
            region: "us-east-1",
            service: "s3",
            credentials: &creds,
            amz_date: "20130524T000000Z",
        });
        assert_eq!(
            signed_put.signature,
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );

        // Official AWS S3 SigV4 Example 3: GET Bucket (List Objects) with query params
        let signed_list = sign_request(&SigV4Request {
            method: "GET",
            canonical_path: "/",
            query: &[
                ("prefix".into(), "J".into()),
                ("max-keys".into(), "2".into()),
            ],
            host: "examplebucket.s3.amazonaws.com",
            extra_headers: &[],
            payload: b"",
            region: "us-east-1",
            service: "s3",
            credentials: &creds,
            amz_date: "20130524T000000Z",
        });
        assert_eq!(
            signed_list.signature,
            "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
    }

    // AWS SigV4 test suite (`aws-sig-v4-test-suite`, as vendored in awslabs/aws-c-auth
    // `tests/aws-signing-test-suite/v4/<name>/header-*.txt`): service `service`, unsigned body.
    fn aws_suite_vector(
        method: &str,
        token: Option<&str>,
        expected_canonical: &str,
        expected_sig: &str,
    ) {
        let mut creds =
            S3Credentials::new("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY");
        if let Some(t) = token {
            creds = creds.with_session_token(t);
        }
        let signed = sign(
            &SigV4Request {
                method,
                canonical_path: "/",
                query: &[],
                host: "example.amazonaws.com",
                extra_headers: &[],
                payload: b"",
                region: "us-east-1",
                service: "service",
                credentials: &creds,
                amz_date: "20150830T123600Z",
            },
            false,
        );
        assert_eq!(signed.canonical_request, expected_canonical);
        assert_eq!(signed.signature, expected_sig);
        assert_eq!(signed.x_amz_security_token.as_deref(), token);
    }

    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn aws_suite_get_vanilla() {
        aws_suite_vector(
            "GET",
            None,
            &format!(
                "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\n{EMPTY_SHA256}"
            ),
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31",
        );
    }

    #[test]
    fn aws_suite_get_vanilla_with_session_token() {
        let token = "6e86291e8372ff2a2260956d9b8aae1d763fbf315fa00fa31553b73ebf194267";
        aws_suite_vector(
            "GET",
            Some(token),
            &format!(
                "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\nx-amz-security-token:{token}\n\nhost;x-amz-date;x-amz-security-token\n{EMPTY_SHA256}"
            ),
            "07ec1639c89043aa0e3e2de82b96708f198cceab042d4a97044c66dd9f74e7f8",
        );
    }

    #[test]
    fn aws_suite_post_sts_header_before() {
        let token = "AQoDYXdzEPT//////////wEXAMPLEtc764bNrC9SAPBSM22wDOk4x4HIZ8j4FZTwdQWLWsKWHGBuFqwAeMicRXmxfpSPfIeoIYRqTflfKD8YUuwthAx7mSEI/qkPpKPi/kMcGdQrmGdeehM4IC1NtBmUpp2wUE8phUZampKsburEDy0KPkyQDYwT7WZ0wq5VSXDvp75YU9HFvlRd8Tx6q6fE8YQcHNVXAkiY9q6d+xo0rKwT38xVqr7ZD0u0iPPkUL64lIZbqBAz+scqKmlzm8FDrypNC9Yjc8fPOLn9FX9KSYvKTr4rvx3iSIlTJabIQwj2ICCR/oLxBA==";
        aws_suite_vector(
            "POST",
            Some(token),
            &format!(
                "POST\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\nx-amz-security-token:{token}\n\nhost;x-amz-date;x-amz-security-token\n{EMPTY_SHA256}"
            ),
            "85d96828115b5dc0cfc3bd16ad9e210dd772bbebba041836c64533a82be05ead",
        );
    }

    #[test]
    fn s3_session_token_is_signed_and_returned() {
        let creds = S3Credentials::new(
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        )
        .with_session_token("tok/en+==");
        let signed = sign_request(&SigV4Request {
            method: "GET",
            canonical_path: "/test.txt",
            query: &[],
            host: "examplebucket.s3.amazonaws.com",
            extra_headers: &[("x-amz-security-token".into(), "spoofed".into())],
            payload: b"",
            region: "us-east-1",
            service: "s3",
            credentials: &creds,
            amz_date: "20130524T000000Z",
        });
        assert_eq!(
            signed.signed_header_names,
            "host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
        );
        assert!(
            signed
                .canonical_request
                .contains("\nx-amz-security-token:tok/en+==\n")
        );
        assert_eq!(signed.x_amz_security_token.as_deref(), Some("tok/en+=="));
    }

    #[test]
    fn http_and_iso8601_date_roundtrips() {
        // RFC 7231 example date: Sun, 06 Nov 1994 08:49:37 GMT == 784111777
        let secs = 784_111_777u64;
        let http = format_http_date(secs);
        assert_eq!(http, "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(parse_http_date_ms(&http), Some(secs * 1_000));

        // 2013-05-24T00:00:00Z == 1369353600
        let s3_secs = 1_369_353_600u64;
        assert_eq!(format_amz_date(s3_secs), "20130524T000000Z");
        assert_eq!(format_http_date(s3_secs), "Fri, 24 May 2013 00:00:00 GMT");
        let iso = format_iso8601_utc_ms(s3_secs * 1_000 + 456);
        assert_eq!(iso, "2013-05-24T00:00:00.456Z");
        assert_eq!(parse_iso8601_utc_ms(&iso), Some(s3_secs * 1_000 + 456));
        assert_eq!(
            parse_iso8601_utc_ms("2013-05-24T00:00:00Z"),
            Some(s3_secs * 1_000)
        );
        assert_eq!(
            parse_iso8601_utc_ms("2013-05-24T00:00:00+00:00"),
            Some(s3_secs * 1_000)
        );
    }

    #[test]
    fn rfc1321_md5_and_base64_vectors() {
        assert_eq!(hex_encode(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex_encode(&md5(b"a")), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(hex_encode(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex_encode(&md5(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            hex_encode(&md5(b"abcdefghijklmnopqrstuvwxyz")),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            hex_encode(&md5(
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
            )),
            "d174ab98d277d9f5a5611c2c9f419d9f"
        );
        assert_eq!(base64_encode(&md5(b"")), "1B2M2Y8AsgTpgAmY7PhCfg==");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
    }
}
