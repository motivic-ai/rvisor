//! Pure-Rust AWS Signature Version 4 (HMAC-SHA256) presigning and HTTP/1.1 S3 PUT uploader.

use std::io::BufReader;
use std::net::TcpStream;
use std::time::Duration;

use ring::hmac;
use rvisor_common::clock::{Clock, SystemClock};
use rvisor_common::hex;
use rvisor_common::http1::{HttpLimits, HttpRequest, percent_encode, read_response, write_request};

use super::manifest::sha256_bytes;

const AWS4_ALGORITHM: &str = "AWS4-HMAC-SHA256";
const S3_SERVICE: &str = "s3";
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// AWS / S3-compatible credentials (never transmitted to remote worker nodes).
#[derive(Clone, Eq, PartialEq)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl S3Credentials {
    /// Load credentials from `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optional `AWS_SESSION_TOKEN`.
    pub fn from_env() -> Result<Self, String> {
        let access_key_id = std::env::var("AWS_ACCESS_KEY_ID")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| "missing AWS_ACCESS_KEY_ID environment variable".to_owned())?;
        let secret_access_key = std::env::var("AWS_SECRET_ACCESS_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| "missing AWS_SECRET_ACCESS_KEY environment variable".to_owned())?;
        let session_token = std::env::var("AWS_SESSION_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty());
        Ok(Self {
            access_key_id,
            secret_access_key,
            session_token,
        })
    }
}

/// Target bucket and endpoint configuration for S3 / R2 / GCS-compat / MinIO.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct S3Location {
    pub bucket: String,
    pub region: String,
    /// Optional custom endpoint, e.g. `https://<account>.r2.cloudflarestorage.com` or `http://127.0.0.1:9000`.
    pub endpoint: Option<String>,
    /// Use path-style (`/<bucket>/<key>`) instead of virtual-hosted (`<bucket>.<host>/<key>`).
    pub path_style: bool,
}

impl S3Location {
    /// Resolve `(scheme, host_header, canonical_uri)` for `object_key`.
    pub fn resolve_target(&self, object_key: &str) -> Result<(String, String, String), String> {
        if self.bucket.trim().is_empty() {
            return Err("S3 bucket must not be empty".to_owned());
        }
        let clean_key = object_key.trim_start_matches('/');
        if clean_key.is_empty() {
            return Err("S3 object key must not be empty".to_owned());
        }
        let (scheme, base_host) = match self.endpoint.as_deref() {
            Some(ep) => parse_endpoint_scheme_host(ep)?,
            None => (
                "https".to_owned(),
                format!("s3.{}.amazonaws.com", self.region),
            ),
        };
        let encoded_key = encode_s3_key_path(clean_key);
        if self.path_style {
            let encoded_bucket = percent_encode(&self.bucket);
            Ok((
                scheme,
                base_host,
                format!("/{encoded_bucket}/{encoded_key}"),
            ))
        } else {
            Ok((
                scheme,
                format!("{}.{base_host}", self.bucket),
                format!("/{encoded_key}"),
            ))
        }
    }
}

/// UTC timestamp formatted for AWS SigV4 (`YYYYMMDDTHHMMSSZ` and `YYYYMMDD`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SigV4Timestamp {
    pub amz_date: String,
    pub date_stamp: String,
}

impl SigV4Timestamp {
    /// Current UTC timestamp from [`SystemClock`].
    pub fn now() -> Self {
        Self::from_unix_secs(SystemClock.now_unix_secs())
    }

    /// Construct a SigV4 UTC timestamp from seconds since the Unix epoch.
    pub fn from_unix_secs(unix_secs: u64) -> Self {
        let days = (unix_secs / 86_400) as i64;
        let secs_of_day = unix_secs % 86_400;
        let hour = secs_of_day / 3_600;
        let minute = (secs_of_day % 3_600) / 60;
        let second = secs_of_day % 60;
        let (year, month, day) = civil_from_days(days);
        let date_stamp = format!("{year:04}{month:02}{day:02}");
        let amz_date = format!("{date_stamp}T{hour:02}{minute:02}{second:02}Z");
        Self {
            amz_date,
            date_stamp,
        }
    }
}

/// Signed HTTP PUT request metadata ready for wire transmission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignedPutRequest {
    pub scheme: String,
    pub host: String,
    pub target_path: String,
    pub headers: Vec<(String, String)>,
}

/// Mint a short-lived SigV4 presigned GET URL for an S3-compatible object.
///
/// `expires_secs` must be between 1 and 604800 (7 days, AWS SigV4 limit).
pub fn presign_get_url(
    loc: &S3Location,
    object_key: &str,
    creds: &S3Credentials,
    ts: &SigV4Timestamp,
    expires_secs: u64,
) -> Result<String, String> {
    if expires_secs == 0 || expires_secs > 604_800 {
        return Err(format!(
            "SigV4 presigned URL expiry must be 1..=604800 seconds (got {expires_secs})"
        ));
    }
    let (scheme, host, canonical_uri) = loc.resolve_target(object_key)?;
    let scope = credential_scope(&ts.date_stamp, &loc.region);
    let credential = format!("{}/{scope}", creds.access_key_id);

    let mut params: Vec<(&str, String)> = vec![
        ("X-Amz-Algorithm", AWS4_ALGORITHM.to_owned()),
        ("X-Amz-Credential", credential),
        ("X-Amz-Date", ts.amz_date.clone()),
        ("X-Amz-Expires", expires_secs.to_string()),
        ("X-Amz-SignedHeaders", "host".to_owned()),
    ];
    if let Some(token) = creds.session_token.as_deref() {
        params.push(("X-Amz-Security-Token", token.to_owned()));
    }
    params.sort_by(|a, b| a.0.cmp(b.0));

    let canonical_query = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let canonical_headers = format!("host:{host}\n");
    let canonical_request = format!(
        "GET\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\nhost\n{UNSIGNED_PAYLOAD}"
    );
    let string_to_sign = build_string_to_sign(&ts.amz_date, &scope, &canonical_request);
    let signature = compute_sigv4_signature(
        &creds.secret_access_key,
        &ts.date_stamp,
        &loc.region,
        &string_to_sign,
    );

    Ok(format!(
        "{scheme}://{host}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}"
    ))
}

/// Build SigV4-signed HTTP headers for an S3 `PUT` object upload.
pub fn sign_put_headers(
    loc: &S3Location,
    object_key: &str,
    payload_sha256: &str,
    content_type: &str,
    creds: &S3Credentials,
    ts: &SigV4Timestamp,
) -> Result<SignedPutRequest, String> {
    let (scheme, host, canonical_uri) = loc.resolve_target(object_key)?;
    let scope = credential_scope(&ts.date_stamp, &loc.region);

    let mut signed_pairs: Vec<(String, String)> = vec![
        ("content-type".to_owned(), content_type.trim().to_owned()),
        ("host".to_owned(), host.clone()),
        (
            "x-amz-content-sha256".to_owned(),
            payload_sha256.to_ascii_lowercase(),
        ),
        ("x-amz-date".to_owned(), ts.amz_date.clone()),
    ];
    if let Some(token) = creds.session_token.as_deref() {
        signed_pairs.push(("x-amz-security-token".to_owned(), token.trim().to_owned()));
    }
    signed_pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let canonical_headers = signed_pairs
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let signed_headers = signed_pairs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request = format!(
        "PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{}",
        payload_sha256.to_ascii_lowercase()
    );
    let string_to_sign = build_string_to_sign(&ts.amz_date, &scope, &canonical_request);
    let signature = compute_sigv4_signature(
        &creds.secret_access_key,
        &ts.date_stamp,
        &loc.region,
        &string_to_sign,
    );
    let authorization = format!(
        "{AWS4_ALGORITHM} Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );

    let mut headers = vec![
        ("Host".to_owned(), host.clone()),
        ("Content-Type".to_owned(), content_type.to_owned()),
        (
            "X-Amz-Content-Sha256".to_owned(),
            payload_sha256.to_ascii_lowercase(),
        ),
        ("X-Amz-Date".to_owned(), ts.amz_date.clone()),
    ];
    if let Some(token) = creds.session_token.as_deref() {
        headers.push(("X-Amz-Security-Token".to_owned(), token.to_owned()));
    }
    headers.push(("Authorization".to_owned(), authorization));
    headers.push(("Connection".to_owned(), "close".to_owned()));

    Ok(SignedPutRequest {
        scheme,
        host,
        target_path: canonical_uri,
        headers,
    })
}

/// Upload a release bundle over plain HTTP/1.1 (`http://` endpoint, e.g. local MinIO or mock S3).
///
/// Uploads binary/tarball artifacts first, then `SHA256SUMS`, then `manifest.json` last so
/// concurrent readers only observe a complete release once `manifest.json` lands.
pub fn upload_release_http(
    loc: &S3Location,
    key_prefix: &str,
    files: &[(String, Vec<u8>, &'static str)],
    creds: &S3Credentials,
    ts: &SigV4Timestamp,
) -> Result<Vec<String>, String> {
    let endpoint = loc
        .endpoint
        .as_deref()
        .ok_or_else(|| "upload_release_http requires an explicit `http://` endpoint".to_owned())?;
    let (scheme, host_port) = parse_endpoint_scheme_host(endpoint)?;
    if scheme != "http" {
        return Err(format!(
            "upload_release_http only supports plain `http://` endpoints (got `{scheme}://`)"
        ));
    }
    let connect_addr = if host_port.contains(':') {
        host_port
    } else {
        format!("{host_port}:80")
    };

    // Enforce atomic commit order: regular artifacts -> SHA256SUMS -> manifest.json last.
    let mut ordered: Vec<&(String, Vec<u8>, &'static str)> = files.iter().collect();
    ordered.sort_by_key(|(name, _, _)| match name.as_str() {
        "manifest.json" => (2u8, name.as_str()),
        "SHA256SUMS" => (1u8, name.as_str()),
        _ => (0u8, name.as_str()),
    });

    let clean_prefix = key_prefix.trim_matches('/');
    let mut uploaded = Vec::with_capacity(ordered.len());

    for (filename, bytes, content_type) in ordered {
        let key = if clean_prefix.is_empty() {
            filename.clone()
        } else {
            format!("{clean_prefix}/{filename}")
        };
        let digest = sha256_bytes(bytes);
        let signed = sign_put_headers(loc, &key, &digest, content_type, creds, ts)?;

        let mut stream = TcpStream::connect(&connect_addr)
            .map_err(|e| format!("failed to connect to S3 endpoint `{connect_addr}`: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let mut req = HttpRequest::new("PUT", &signed.target_path);
        req.headers = signed.headers;
        req.headers
            .push(("Content-Length".to_owned(), bytes.len().to_string()));
        req.body = bytes.clone();
        write_request(&mut stream, &req)
            .map_err(|e| format!("failed to send S3 PUT for `{key}`: {e}"))?;

        let mut reader = BufReader::new(stream);
        let resp = read_response(&mut reader, &HttpLimits::default())
            .map_err(|e| format!("failed to read S3 PUT response for `{key}`: {e}"))?;
        if !(200..300).contains(&resp.status) {
            let body = String::from_utf8_lossy(&resp.body);
            return Err(format!(
                "S3 PUT `{key}` failed with HTTP {} {}: {}",
                resp.status,
                resp.reason,
                body.trim()
            ));
        }
        uploaded.push(key);
    }

    Ok(uploaded)
}

fn credential_scope(date_stamp: &str, region: &str) -> String {
    format!("{date_stamp}/{region}/{S3_SERVICE}/aws4_request")
}

fn build_string_to_sign(amz_date: &str, scope: &str, canonical_request: &str) -> String {
    let hashed_request = sha256_bytes(canonical_request.as_bytes());
    format!("{AWS4_ALGORITHM}\n{amz_date}\n{scope}\n{hashed_request}")
}

fn compute_sigv4_signature(
    secret_access_key: &str,
    date_stamp: &str,
    region: &str,
    string_to_sign: &str,
) -> String {
    let k_secret = format!("AWS4{secret_access_key}");
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, S3_SERVICE.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = hmac_sha256(&k_signing, string_to_sign.as_bytes());
    hex::encode_lower(&sig)
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&signing_key, msg);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn encode_s3_key_path(key: &str) -> String {
    key.split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

fn parse_endpoint_scheme_host(endpoint: &str) -> Result<(String, String), String> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err(format!(
            "S3 endpoint `{trimmed}` must start with `https://` or `http://`"
        ));
    };
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() {
        return Err(format!("S3 endpoint `{trimmed}` is missing a host"));
    }
    Ok((scheme.to_owned(), host.to_owned()))
}

/// Howard Hinnant's civil-from-days algorithm: days since 1970-01-01 -> `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}
