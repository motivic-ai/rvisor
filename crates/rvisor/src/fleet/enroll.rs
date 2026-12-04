//! Live HTTP/1.1 client for the control-plane SVID enrollment server (`#2969` / `#3100`)
//! and atomic writer for worker SVID PEMs and `#3100`-compliant `worker.toml`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::BufReader;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use rvisor_common::http1::{HttpLimits, HttpRequest, read_response, write_request};
use rvisor_common::json::{
    Map, Number, Value, as_object, opt_bool, opt_str, parse_slice, req_object, req_str, req_u64,
    to_string,
};

use crate::util::write_file_atomic;
use crate::worker_join::SuperviseMode;
use crate::worker_join::config::toml_quote;

/// Default output directory for enrolled worker artifacts (`worker.toml` and `svid/`).
pub const DEFAULT_OUTPUT_DIR: &str = "/etc/rvisor";

const ENROLL_IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ENROLL_RESPONSE_BYTES: usize = 256 * 1024;

/// Request body for `POST /v1/join-tokens`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MintJoinTokenSpec {
    pub ttl_secs: Option<u64>,
    pub max_uses: Option<u32>,
    pub region: Option<String>,
    pub az: Option<String>,
    pub spot_only: Option<bool>,
}

/// Response returned by `POST /v1/join-tokens`.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedJoinTokenInfo {
    pub token_id: String,
    pub token: String,
    pub issued_at_unix_secs: u64,
    pub expires_at_unix_secs: u64,
    pub max_uses: u32,
    pub region: Option<String>,
    pub az: Option<String>,
    pub spot_only: Option<bool>,
}

impl fmt::Debug for IssuedJoinTokenInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedJoinTokenInfo")
            .field("token_id", &self.token_id)
            .field("token", &"<redacted>")
            .field("issued_at_unix_secs", &self.issued_at_unix_secs)
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("max_uses", &self.max_uses)
            .field("region", &self.region)
            .field("az", &self.az)
            .field("spot_only", &self.spot_only)
            .finish()
    }
}

/// Node attestation payload for `POST /v1/enroll`.
#[derive(Clone, Eq, PartialEq)]
pub struct AttestationSpec {
    pub provider: String,
    pub evidence: String,
}

impl fmt::Debug for AttestationSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttestationSpec")
            .field("provider", &self.provider)
            .field("evidence", &"<redacted>")
            .finish()
    }
}

/// Request body for `POST /v1/enroll`.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct WorkerEnrollParams {
    pub join_token: Option<String>,
    pub attestation: Option<AttestationSpec>,
    pub region: Option<String>,
    pub az: Option<String>,
    pub spot: Option<bool>,
    pub hostname: Option<String>,
}

impl fmt::Debug for WorkerEnrollParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerEnrollParams")
            .field("has_join_token", &self.join_token.is_some())
            .field(
                "attestation_provider",
                &self.attestation.as_ref().map(|a| a.provider.as_str()),
            )
            .field("region", &self.region)
            .field("az", &self.az)
            .field("spot", &self.spot)
            .field("hostname", &self.hostname)
            .finish()
    }
}

/// Control-plane service endpoints returned by `POST /v1/enroll`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnrolledControlPlane {
    pub api_internal_url: String,
    pub scheduler_addr: String,
    pub edge_addr: Option<String>,
    pub data_addr: Option<String>,
    pub registry_addr: Option<String>,
    pub volume_addr: Option<String>,
}

/// Response returned by `POST /v1/enroll`.
#[derive(Clone, Eq, PartialEq)]
pub struct EnrolledWorkerBundle {
    pub version: String,
    pub worker_id: String,
    pub spiffe_uri: String,
    pub svid_cert_pem: String,
    pub svid_key_pem: String,
    pub trust_bundle_pem: String,
    pub expires_at_unix_secs: u64,
    pub control_plane: EnrolledControlPlane,
}

impl fmt::Debug for EnrolledWorkerBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrolledWorkerBundle")
            .field("version", &self.version)
            .field("worker_id", &self.worker_id)
            .field("spiffe_uri", &self.spiffe_uri)
            .field("svid_cert_pem_len", &self.svid_cert_pem.len())
            .field("svid_key_pem", &"<redacted>")
            .field("trust_bundle_pem_len", &self.trust_bundle_pem.len())
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("control_plane", &self.control_plane)
            .finish()
    }
}

/// Options controlling how enrolled SVID PEMs and `worker.toml` are written to disk.
#[derive(Clone, Debug)]
pub struct WorkerArtifactWriteOptions {
    pub output_dir: PathBuf,
    pub region: String,
    pub az: Option<String>,
    pub spot: bool,
    pub private_addr: Option<String>,
    pub advertise_addr: Option<String>,
    pub supervise: SuperviseMode,
    pub renew_url: Option<String>,
    pub hardware_kvm: bool,
    pub hardware_gpu_count: u32,
    pub hardware_labels: BTreeMap<String, String>,
}

/// Concrete paths written by [`write_enrolled_worker_artifacts`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WrittenWorkerArtifacts {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub trust_bundle_path: PathBuf,
    pub config_path: PathBuf,
}

/// Mint a short-lived worker join token via `POST /v1/join-tokens`.
pub fn mint_join_token(
    enroll_url: &str,
    admin_token: &str,
    spec: &MintJoinTokenSpec,
) -> Result<IssuedJoinTokenInfo, String> {
    if admin_token.trim().is_empty() {
        return Err("admin bearer token must not be empty".to_owned());
    }
    if admin_token.bytes().any(|b| b.is_ascii_control()) {
        return Err("admin bearer token must not contain ASCII control characters".to_owned());
    }
    let parsed = parse_http_base_url(enroll_url)?;

    let mut body_map = Map::new();
    if let Some(ttl_secs) = spec.ttl_secs {
        body_map.insert("ttl_secs".to_owned(), Value::Number(Number::from(ttl_secs)));
    }
    if let Some(max_uses) = spec.max_uses {
        body_map.insert("max_uses".to_owned(), Value::Number(Number::from(max_uses)));
    }
    if let Some(ref region) = spec.region
        && !region.trim().is_empty()
    {
        body_map.insert("region".to_owned(), Value::String(region.clone()));
    }
    if let Some(ref az) = spec.az
        && !az.trim().is_empty()
    {
        body_map.insert("az".to_owned(), Value::String(az.clone()));
    }
    if let Some(spot_only) = spec.spot_only {
        body_map.insert("spot_only".to_owned(), Value::Bool(spot_only));
    }

    let target = format!("{}/v1/join-tokens", parsed.base_path);
    let mut req = HttpRequest::new("POST", target);
    req.headers.push(("Host".to_owned(), parsed.host_header));
    req.headers.push((
        "Authorization".to_owned(),
        format!("Bearer {}", admin_token.trim()),
    ));
    req.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    req.headers
        .push(("Connection".to_owned(), "close".to_owned()));
    req.body = to_string(&Value::Object(body_map)).into_bytes();

    let resp = send_http_request(&parsed.connect_addr, &req)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "mint join token failed with HTTP {} {}: {}",
            resp.status,
            resp.reason,
            extract_error_message(&resp.body)
        ));
    }

    parse_issued_join_token(&resp.body)
}

/// Enroll a worker via `POST /v1/enroll`, returning its X.509-SVID bundle and control-plane endpoints.
pub fn enroll_worker(
    enroll_url: &str,
    params: &WorkerEnrollParams,
) -> Result<EnrolledWorkerBundle, String> {
    if params.join_token.is_none() && params.attestation.is_none() {
        return Err("either join_token or attestation is required to enroll".to_owned());
    }
    if params.join_token.is_some() && params.attestation.is_some() {
        return Err("specify either join_token or attestation, not both".to_owned());
    }
    let parsed = parse_http_base_url(enroll_url)?;

    let mut body_map = Map::new();
    if let Some(ref token) = params.join_token {
        body_map.insert("join_token".to_owned(), Value::String(token.clone()));
    }
    if let Some(ref att) = params.attestation {
        let mut att_map = Map::new();
        att_map.insert("provider".to_owned(), Value::String(att.provider.clone()));
        att_map.insert("evidence".to_owned(), Value::String(att.evidence.clone()));
        body_map.insert("attestation".to_owned(), Value::Object(att_map));
    }
    if let Some(ref region) = params.region
        && !region.trim().is_empty()
    {
        body_map.insert("region".to_owned(), Value::String(region.clone()));
    }
    if let Some(ref az) = params.az
        && !az.trim().is_empty()
    {
        body_map.insert("az".to_owned(), Value::String(az.clone()));
    }
    if let Some(spot) = params.spot {
        body_map.insert("spot".to_owned(), Value::Bool(spot));
    }
    if let Some(ref hostname) = params.hostname
        && !hostname.trim().is_empty()
    {
        body_map.insert("hostname".to_owned(), Value::String(hostname.clone()));
    }

    let target = format!("{}/v1/enroll", parsed.base_path);
    let mut req = HttpRequest::new("POST", target);
    req.headers.push(("Host".to_owned(), parsed.host_header));
    req.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    req.headers
        .push(("Connection".to_owned(), "close".to_owned()));
    req.body = to_string(&Value::Object(body_map)).into_bytes();

    let resp = send_http_request(&parsed.connect_addr, &req)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "worker enrollment failed with HTTP {} {}: {}",
            resp.status,
            resp.reason,
            extract_error_message(&resp.body)
        ));
    }

    parse_enrolled_worker_bundle(&resp.body)
}

/// Fetch the current root CA trust bundle PEM via `GET /v1/trust-bundle`.
pub fn fetch_trust_bundle(enroll_url: &str) -> Result<String, String> {
    let parsed = parse_http_base_url(enroll_url)?;
    let target = format!("{}/v1/trust-bundle", parsed.base_path);
    let mut req = HttpRequest::new("GET", target);
    req.headers.push(("Host".to_owned(), parsed.host_header));
    req.headers
        .push(("Connection".to_owned(), "close".to_owned()));

    let resp = send_http_request(&parsed.connect_addr, &req)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "fetch trust bundle failed with HTTP {} {}: {}",
            resp.status,
            resp.reason,
            extract_error_message(&resp.body)
        ));
    }

    let pem = String::from_utf8(resp.body)
        .map_err(|e| format!("trust bundle response is not valid UTF-8: {e}"))?;
    if pem.trim().is_empty() {
        return Err("trust bundle response was empty".to_owned());
    }
    Ok(pem)
}

/// Atomically write `<output_dir>/svid/{cert.pem,key.pem,trust-bundle.pem}` (with `0600`
/// permissions on `key.pem` on Unix) and `<output_dir>/worker.toml` formatted to match
/// `rvisor-worker`'s `#3100` TOML config loader verbatim.
pub fn write_enrolled_worker_artifacts(
    bundle: &EnrolledWorkerBundle,
    opts: &WorkerArtifactWriteOptions,
) -> Result<WrittenWorkerArtifacts, String> {
    if opts.region.trim().is_empty() {
        return Err("worker region must not be empty".to_owned());
    }
    if bundle.version.trim().is_empty() {
        return Err("enrolled bundle `version` must not be empty".to_owned());
    }
    if bundle.worker_id.trim().is_empty() {
        return Err("enrolled bundle `worker_id` must not be empty".to_owned());
    }

    let svid_dir = opts.output_dir.join("svid");
    let paths = WrittenWorkerArtifacts {
        cert_path: svid_dir.join("cert.pem"),
        key_path: svid_dir.join("key.pem"),
        trust_bundle_path: svid_dir.join("trust-bundle.pem"),
        config_path: opts.output_dir.join("worker.toml"),
    };

    write_file_atomic(&paths.cert_path, &bundle.svid_cert_pem)?;
    write_file_atomic(&paths.key_path, &bundle.svid_key_pem)?;
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&paths.key_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            format!(
                "failed to enforce 0600 permissions on `{}`: {e}",
                paths.key_path.display()
            )
        })?;
    }
    write_file_atomic(&paths.trust_bundle_path, &bundle.trust_bundle_pem)?;

    let toml_text = render_enrolled_worker_toml(bundle, &paths, opts);
    write_file_atomic(&paths.config_path, &toml_text)?;

    Ok(paths)
}

/// Render a `#3100`-compliant `worker.toml` matching `rvisor_worker::parse_worker_toml` verbatim.
pub fn render_enrolled_worker_toml(
    bundle: &EnrolledWorkerBundle,
    paths: &WrittenWorkerArtifacts,
    opts: &WorkerArtifactWriteOptions,
) -> String {
    let mut out = String::new();
    out.push_str("# Generated by `rvisor worker join`\n");
    if !bundle.spiffe_uri.is_empty() {
        let sanitized: String = bundle
            .spiffe_uri
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if !sanitized.is_empty() {
            out.push_str(&format!("# spiffe_uri = {sanitized}\n"));
        }
    }
    out.push_str(&format!("version = {}\n", toml_quote(&bundle.version)));
    out.push_str(&format!("region = {}\n", toml_quote(&opts.region)));
    out.push_str(&format!(
        "az = {}\n",
        toml_quote(opts.az.as_deref().unwrap_or(""))
    ));
    out.push_str(&format!("spot = {}\n", opts.spot));
    out.push_str(&format!(
        "private_addr = {}\n",
        toml_quote(opts.private_addr.as_deref().unwrap_or(""))
    ));
    out.push_str(&format!(
        "advertise_addr = {}\n",
        toml_quote(opts.advertise_addr.as_deref().unwrap_or(""))
    ));
    out.push_str(&format!(
        "supervise = {}\n\n",
        toml_quote(opts.supervise.as_str())
    ));

    out.push_str("[control_plane]\n");
    out.push_str(&format!(
        "api_internal_url = {}\n",
        toml_quote(&bundle.control_plane.api_internal_url)
    ));
    out.push_str(&format!(
        "scheduler_addr = {}\n",
        toml_quote(&bundle.control_plane.scheduler_addr)
    ));
    out.push_str(&format!(
        "edge_addr = {}\n",
        toml_quote(bundle.control_plane.edge_addr.as_deref().unwrap_or(""))
    ));
    out.push_str(&format!(
        "data_addr = {}\n",
        toml_quote(bundle.control_plane.data_addr.as_deref().unwrap_or(""))
    ));
    out.push_str(&format!(
        "registry_addr = {}\n",
        toml_quote(bundle.control_plane.registry_addr.as_deref().unwrap_or(""))
    ));
    out.push_str(&format!(
        "volume_addr = {}\n\n",
        toml_quote(bundle.control_plane.volume_addr.as_deref().unwrap_or(""))
    ));

    let trust_domain = extract_trust_domain_from_spiffe(&bundle.spiffe_uri);
    let renew_url = opts.renew_url.clone().unwrap_or_else(|| {
        let base = bundle.control_plane.api_internal_url.trim_end_matches('/');
        if base.is_empty() {
            String::new()
        } else {
            format!("{base}/v1/renew")
        }
    });

    out.push_str("[svid]\n");
    out.push_str(&format!(
        "cert_path = {}\n",
        toml_quote(&paths.cert_path.display().to_string())
    ));
    out.push_str(&format!(
        "key_path = {}\n",
        toml_quote(&paths.key_path.display().to_string())
    ));
    out.push_str(&format!(
        "trust_bundle_path = {}\n",
        toml_quote(&paths.trust_bundle_path.display().to_string())
    ));
    out.push_str(&format!("renew_url = {}\n", toml_quote(&renew_url)));
    if let Some(td) = trust_domain {
        out.push_str(&format!("trust_domain = {}\n", toml_quote(td)));
    }
    out.push('\n');

    out.push_str("[relays]\n");
    out.push_str("enable_data_relay = true\n");
    out.push_str("enable_pager = true\n\n");

    out.push_str("[hardware]\n");
    out.push_str(&format!("kvm = {}\n", opts.hardware_kvm));
    out.push_str(&format!("gpu_count = {}\n", opts.hardware_gpu_count));

    if !opts.hardware_labels.is_empty() {
        out.push_str("\n[hardware.labels]\n");
        for (k, v) in &opts.hardware_labels {
            out.push_str(&format!("{} = {}\n", format_toml_key(k), toml_quote(v)));
        }
    }

    out.push_str("\n[worker]\n");
    out.push_str(&format!("identity = {}\n", toml_quote(&bundle.worker_id)));
    if let Some(td) = trust_domain {
        out.push_str(&format!("trust_domain = {}\n", toml_quote(td)));
    }

    out
}

/// Extract the SPIFFE trust domain from `spiffe://<trust_domain>/...`.
pub fn extract_trust_domain_from_spiffe(spiffe_uri: &str) -> Option<&str> {
    let rest = spiffe_uri.strip_prefix("spiffe://")?;
    let td = rest.split('/').next()?;
    if td.is_empty() { None } else { Some(td) }
}

struct ParsedHttpBaseUrl {
    host_header: String,
    connect_addr: String,
    base_path: String,
}

fn parse_http_base_url(raw: &str) -> Result<ParsedHttpBaseUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("enrollment URL must not be empty".to_owned());
    }
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("enrollment URL must not contain control characters or whitespace".to_owned());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("enrollment URL must not contain query strings or fragments".to_owned());
    }
    let trimmed = trimmed.trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("enrollment URL must use `http://` scheme (got `{trimmed}`)"))?;
    if rest.is_empty() {
        return Err("enrollment URL must include a host".to_owned());
    }
    let (host_port, base_path) = match rest.split_once('/') {
        Some((h, p)) => {
            let p_trimmed = p.trim_end_matches('/');
            let bp = if p_trimmed.is_empty() {
                String::new()
            } else {
                format!("/{p_trimmed}")
            };
            (h, bp)
        }
        None => (rest, String::new()),
    };
    if host_port.is_empty() {
        return Err(format!("enrollment URL `{trimmed}` has empty host"));
    }
    if host_port.contains('@') {
        return Err("enrollment URL must not contain userinfo (`@`)".to_owned());
    }
    let connect_addr = if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6_host, tail)) = after_open.split_once(']') else {
            return Err(format!(
                "enrollment URL `{trimmed}` has unclosed IPv6 bracket"
            ));
        };
        if ipv6_host.is_empty() || ipv6_host.contains('[') || ipv6_host.contains(']') {
            return Err(format!("enrollment URL `{trimmed}` has invalid IPv6 host"));
        }
        if tail.is_empty() {
            format!("[{ipv6_host}]:80")
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let port: u16 = port_str
                .parse()
                .map_err(|_| format!("enrollment URL `{trimmed}` has invalid port `{port_str}`"))?;
            if port == 0 {
                return Err(format!("enrollment URL `{trimmed}` has invalid port `0`"));
            }
            format!("[{ipv6_host}]:{port}")
        } else {
            return Err(format!(
                "enrollment URL `{trimmed}` has malformed authority `{host_port}`"
            ));
        }
    } else {
        if host_port.contains('[') || host_port.contains(']') {
            return Err(format!(
                "enrollment URL `{trimmed}` has misplaced brackets in host"
            ));
        }
        match host_port.rsplit_once(':') {
            Some((host, port_str)) => {
                if host.is_empty() || host.contains(':') {
                    return Err(format!(
                        "enrollment URL `{trimmed}` has malformed host `{host_port}`"
                    ));
                }
                let port: u16 = port_str.parse().map_err(|_| {
                    format!("enrollment URL `{trimmed}` has invalid port `{port_str}`")
                })?;
                if port == 0 {
                    return Err(format!("enrollment URL `{trimmed}` has invalid port `0`"));
                }
                format!("{host}:{port}")
            }
            None => format!("{host_port}:80"),
        }
    };
    Ok(ParsedHttpBaseUrl {
        host_header: host_port.to_owned(),
        connect_addr,
        base_path,
    })
}

fn send_http_request(
    connect_addr: &str,
    req: &HttpRequest,
) -> Result<rvisor_common::http1::HttpResponse, String> {
    let addrs: Vec<_> = connect_addr
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve enrollment server `{connect_addr}`: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!(
            "enrollment server `{connect_addr}` resolved to no addresses"
        ));
    }
    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, ENROLL_IO_TIMEOUT) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = connected.ok_or_else(|| {
        let detail = last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no reachable address".to_owned());
        format!("failed to connect to enrollment server `{connect_addr}`: {detail}")
    })?;
    let _ = stream.set_read_timeout(Some(ENROLL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ENROLL_IO_TIMEOUT));

    write_request(&mut stream, req)
        .map_err(|e| format!("failed to write enrollment HTTP request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let limits = HttpLimits {
        max_body_bytes: MAX_ENROLL_RESPONSE_BYTES,
        ..HttpLimits::default()
    };
    read_response(&mut reader, &limits)
        .map_err(|e| format!("failed to read enrollment HTTP response: {e}"))
}

fn extract_error_message(body: &[u8]) -> String {
    if let Ok(val) = parse_slice(body, MAX_ENROLL_RESPONSE_BYTES)
        && let Ok(obj) = as_object(&val)
        && let Ok(Some(msg)) = opt_str(obj, "error")
    {
        return msg.to_owned();
    }
    String::from_utf8_lossy(body).trim().to_owned()
}

fn parse_issued_join_token(body: &[u8]) -> Result<IssuedJoinTokenInfo, String> {
    let val = parse_slice(body, MAX_ENROLL_RESPONSE_BYTES)
        .map_err(|e| format!("invalid join-token JSON response: {e}"))?;
    let obj = as_object(&val).map_err(|e| format!("invalid join-token JSON response: {e}"))?;

    let token_id = req_str(obj, "token_id")
        .map_err(|e| e.to_string())?
        .to_owned();
    let token = req_str(obj, "token").map_err(|e| e.to_string())?.to_owned();
    let issued_at_unix_secs = req_u64(obj, "issued_at_unix_secs").map_err(|e| e.to_string())?;
    let expires_at_unix_secs = req_u64(obj, "expires_at_unix_secs").map_err(|e| e.to_string())?;
    let max_uses_u64 = req_u64(obj, "max_uses").map_err(|e| e.to_string())?;
    let max_uses = u32::try_from(max_uses_u64)
        .map_err(|_| "response `max_uses` exceeds u32::MAX".to_owned())?;
    let region = opt_str(obj, "region")
        .map_err(|e| e.to_string())?
        .map(str::to_owned);
    let az = opt_str(obj, "az")
        .map_err(|e| e.to_string())?
        .map(str::to_owned);
    let spot_only = opt_bool(obj, "spot_only").map_err(|e| e.to_string())?;

    Ok(IssuedJoinTokenInfo {
        token_id,
        token,
        issued_at_unix_secs,
        expires_at_unix_secs,
        max_uses,
        region,
        az,
        spot_only,
    })
}

fn parse_enrolled_worker_bundle(body: &[u8]) -> Result<EnrolledWorkerBundle, String> {
    let val = parse_slice(body, MAX_ENROLL_RESPONSE_BYTES)
        .map_err(|e| format!("invalid enroll JSON response: {e}"))?;
    let obj = as_object(&val).map_err(|e| format!("invalid enroll JSON response: {e}"))?;

    let version = req_str(obj, "version")
        .map_err(|e| e.to_string())?
        .to_owned();
    let worker_id = req_str(obj, "worker_id")
        .map_err(|e| e.to_string())?
        .to_owned();
    let spiffe_uri = req_str(obj, "spiffe_uri")
        .map_err(|e| e.to_string())?
        .to_owned();
    let svid_cert_pem = req_str(obj, "svid_cert_pem")
        .map_err(|e| e.to_string())?
        .to_owned();
    let svid_key_pem = req_str(obj, "svid_key_pem")
        .map_err(|e| e.to_string())?
        .to_owned();
    let trust_bundle_pem = req_str(obj, "trust_bundle_pem")
        .map_err(|e| e.to_string())?
        .to_owned();
    let expires_at_unix_secs = req_u64(obj, "expires_at_unix_secs").map_err(|e| e.to_string())?;

    let cp_obj = req_object(obj, "control_plane").map_err(|e| e.to_string())?;
    let control_plane = EnrolledControlPlane {
        api_internal_url: req_str(cp_obj, "api_internal_url")
            .map_err(|e| e.to_string())?
            .to_owned(),
        scheduler_addr: req_str(cp_obj, "scheduler_addr")
            .map_err(|e| e.to_string())?
            .to_owned(),
        edge_addr: opt_str(cp_obj, "edge_addr")
            .map_err(|e| e.to_string())?
            .map(str::to_owned),
        data_addr: opt_str(cp_obj, "data_addr")
            .map_err(|e| e.to_string())?
            .map(str::to_owned),
        registry_addr: opt_str(cp_obj, "registry_addr")
            .map_err(|e| e.to_string())?
            .map(str::to_owned),
        volume_addr: opt_str(cp_obj, "volume_addr")
            .map_err(|e| e.to_string())?
            .map(str::to_owned),
    };

    Ok(EnrolledWorkerBundle {
        version,
        worker_id,
        spiffe_uri,
        svid_cert_pem,
        svid_key_pem,
        trust_bundle_pem,
        expires_at_unix_secs,
        control_plane,
    })
}

fn format_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key.to_owned()
    } else {
        toml_quote(key)
    }
}

#[cfg(test)]
#[path = "enroll_test.rs"]
mod tests;
