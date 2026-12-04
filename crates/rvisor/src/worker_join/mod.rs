//! Pull-mode `rvisor worker join` enrollment, `/etc/rvisor/worker.toml` generation, and supervision.

pub mod config;
pub mod detect;
pub mod supervise;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io::BufReader;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rvisor_common::http1::{HttpLimits, HttpRequest, read_response, write_request};

use crate::json::{JsonObject, JsonValue, parse_json};
use crate::util::write_file_atomic;

pub use config::{
    ControlPlaneEndpoints, RelayConfig, SvidPaths, WorkerConfig, WorkerHardwareConfig,
};
pub use detect::{HostHardwareProbe, parse_nvidia_smi_list, parse_proc_meminfo_mib};
pub use supervise::{
    SuperviseMode, render_background_supervisor_script, render_relay_systemd_unit,
    render_worker_systemd_unit,
};

/// Default configuration file path for `rvisor worker join`.
pub const DEFAULT_WORKER_CONFIG_PATH: &str = "/etc/rvisor/worker.toml";
/// Default SVID credential directory.
pub const DEFAULT_SVID_DIR: &str = "/etc/rvisor/svid";

/// Authentication mechanism for `POST /internal/v1/workers/enroll`.
#[derive(Clone, Eq, PartialEq)]
pub enum JoinAuth {
    /// Short-lived operator-minted join token (`rvj_...`).
    Token(String),
    /// Cloud instance identity attestation (`aws` or `gcp`).
    Attestation(String),
}

impl std::fmt::Debug for JoinAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Token(_) => f.debug_tuple("Token").field(&"<redacted>").finish(),
            Self::Attestation(a) => f.debug_tuple("Attestation").field(a).finish(),
        }
    }
}

impl JoinAuth {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Token(tok) => {
                if !tok.starts_with("rvj_") || tok.len() < 8 {
                    return Err(
                        "join token must start with `rvj_` and contain at least 8 characters"
                            .to_owned(),
                    );
                }
                Ok(())
            }
            Self::Attestation(provider) => match provider.as_str() {
                "aws" | "gcp" => Ok(()),
                other => Err(format!(
                    "unsupported attestation provider `{other}` (expected `aws` or `gcp`)"
                )),
            },
        }
    }
}

/// Options for [`execute_worker_join`].
#[derive(Clone, Debug)]
pub struct WorkerJoinOptions {
    pub api_internal_url: String,
    pub auth: JoinAuth,
    pub config_path: PathBuf,
    pub svid_dir: PathBuf,
    pub region: String,
    pub az: String,
    pub spot: bool,
    pub private_addr: Option<String>,
    pub advertise_addr: Option<String>,
    pub supervise: SuperviseMode,
    pub unit_out_dir: Option<PathBuf>,
    pub dry_run: bool,
}

/// Result of executing `rvisor worker join`.
#[derive(Clone, Debug)]
pub struct WorkerJoinResult {
    pub worker_id: String,
    pub config: WorkerConfig,
    pub effective_supervise: SuperviseMode,
    pub rendered_supervision: String,
    pub written_paths: Vec<PathBuf>,
    pub dry_run: bool,
}

struct EnrollResponse {
    worker_id: String,
    version: String,
    svid_cert_pem: String,
    svid_key_pem: String,
    trust_bundle_pem: String,
    control_plane: ControlPlaneEndpoints,
}

/// Execute pull-mode worker enrollment, writing mode-`0600` SVIDs, `worker.toml`, and
/// supervision unit/script (or returning a preview without side effects when `opts.dry_run`).
pub fn execute_worker_join(
    opts: &WorkerJoinOptions,
    probe: Option<HostHardwareProbe>,
) -> Result<WorkerJoinResult, String> {
    if opts.api_internal_url.trim().is_empty() {
        return Err("`--api-internal-url` is required".to_owned());
    }
    opts.auth.validate()?;
    if opts.region.trim().is_empty() {
        return Err("`--region` must not be empty".to_owned());
    }

    let hw = probe.unwrap_or_else(HostHardwareProbe::detect);
    let effective_supervise = opts.supervise.resolve(hw.has_systemd);

    let cert_path = opts.svid_dir.join("worker.crt");
    let key_path = opts.svid_dir.join("worker.key");
    let bundle_path = opts.svid_dir.join("trust-bundle.pem");
    let base_url = opts.api_internal_url.trim_end_matches('/');

    let enroll = if opts.dry_run {
        EnrollResponse {
            worker_id: "wrk_dryrun00000000000000".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            svid_cert_pem: String::new(),
            svid_key_pem: String::new(),
            trust_bundle_pem: String::new(),
            control_plane: ControlPlaneEndpoints {
                api_internal_url: base_url.to_owned(),
                scheduler_addr: String::new(),
                edge_addr: String::new(),
                data_addr: String::new(),
                registry_addr: String::new(),
                volume_addr: String::new(),
            },
        }
    } else {
        call_enroll_http(base_url, opts, &hw)?
    };

    let mut labels = BTreeMap::new();
    labels.insert("arch".to_owned(), hw.arch.clone());
    labels.insert("cpu_cores".to_owned(), hw.cpu_cores.to_string());
    if hw.ram_mib > 0 {
        labels.insert("ram_mib".to_owned(), hw.ram_mib.to_string());
    }

    let config = WorkerConfig {
        version: enroll.version,
        region: opts.region.clone(),
        az: opts.az.clone(),
        spot: opts.spot,
        private_addr: opts.private_addr.clone().unwrap_or_default(),
        advertise_addr: opts.advertise_addr.clone().unwrap_or_default(),
        control_plane: enroll.control_plane,
        svid: SvidPaths {
            cert_path: cert_path.display().to_string(),
            key_path: key_path.display().to_string(),
            trust_bundle_path: bundle_path.display().to_string(),
            renew_url: format!("{base_url}/internal/v1/workers/svid/renew"),
        },
        relays: RelayConfig::default(),
        supervise: effective_supervise,
        hardware: WorkerHardwareConfig {
            kvm: hw.has_kvm,
            gpu_count: hw.gpu_count,
            labels,
        },
    };
    config.validate()?;

    let rendered_supervision = match effective_supervise {
        SuperviseMode::Systemd => {
            render_worker_systemd_unit(&opts.config_path, "/usr/local/bin/rvisor-worker")
        }
        SuperviseMode::Background | SuperviseMode::Auto => {
            let state_dir = opts
                .config_path
                .parent()
                .unwrap_or_else(|| Path::new("/var/lib/rvisor"))
                .join("run");
            render_background_supervisor_script(
                &opts.config_path,
                &state_dir,
                config.relays.enable_data_relay,
                config.relays.enable_pager,
            )
        }
    };

    let mut written_paths = Vec::new();
    if !opts.dry_run {
        write_file_atomic(&cert_path, &enroll.svid_cert_pem)?;
        written_paths.push(cert_path);
        write_file_atomic(&key_path, &enroll.svid_key_pem)?;
        written_paths.push(key_path);
        write_file_atomic(&bundle_path, &enroll.trust_bundle_pem)?;
        written_paths.push(bundle_path);

        write_file_atomic(&opts.config_path, &config.to_toml())?;
        written_paths.push(opts.config_path.clone());

        if let Some(unit_dir) = opts.unit_out_dir.as_deref() {
            match effective_supervise {
                SuperviseMode::Systemd => {
                    let worker_unit = unit_dir.join("rvisor-worker.service");
                    write_file_atomic(&worker_unit, &rendered_supervision)?;
                    written_paths.push(worker_unit);
                    if config.relays.enable_data_relay {
                        let p = unit_dir.join("rvisor-worker-data.service");
                        write_file_atomic(
                            &p,
                            &render_relay_systemd_unit(
                                "rvisor-worker-data",
                                "/usr/local/bin/rvisor-worker-data",
                                &opts.config_path,
                            ),
                        )?;
                        written_paths.push(p);
                    }
                    if config.relays.enable_pager {
                        let p = unit_dir.join("rvisor-worker-pager.service");
                        write_file_atomic(
                            &p,
                            &render_relay_systemd_unit(
                                "rvisor-worker-pager",
                                "/usr/local/bin/rvisor-worker-pager",
                                &opts.config_path,
                            ),
                        )?;
                        written_paths.push(p);
                    }
                }
                SuperviseMode::Background | SuperviseMode::Auto => {
                    let script_path = unit_dir.join("rvisor-worker-supervise.sh");
                    write_file_atomic(&script_path, &rendered_supervision)?;
                    written_paths.push(script_path);
                }
            }
        }
    }

    Ok(WorkerJoinResult {
        worker_id: enroll.worker_id,
        config,
        effective_supervise,
        rendered_supervision,
        written_paths,
        dry_run: opts.dry_run,
    })
}

fn call_enroll_http(
    base_url: &str,
    opts: &WorkerJoinOptions,
    hw: &HostHardwareProbe,
) -> Result<EnrollResponse, String> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or_else(|| format!("enroll HTTP client requires `http://` URL (got `{base_url}`)"))?;
    let (host_port, base_path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{}", p.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let connect_addr = if host_port.contains(':') {
        host_port.to_owned()
    } else {
        format!("{host_port}:80")
    };

    let mut payload = JsonObject::new();
    match &opts.auth {
        JoinAuth::Token(tok) => {
            payload.insert("join_token".into(), JsonValue::from(tok.as_str()));
        }
        JoinAuth::Attestation(provider) => {
            payload.insert("attestation".into(), JsonValue::from(provider.as_str()));
        }
    }
    payload.insert("region".into(), JsonValue::from(opts.region.as_str()));
    payload.insert("az".into(), JsonValue::from(opts.az.as_str()));
    payload.insert("spot".into(), JsonValue::from(opts.spot));
    payload.insert("arch".into(), JsonValue::from(hw.arch.as_str()));
    payload.insert("cpu_cores".into(), JsonValue::from(hw.cpu_cores));
    payload.insert("ram_mib".into(), JsonValue::from(hw.ram_mib));
    payload.insert("kvm".into(), JsonValue::from(hw.has_kvm));
    payload.insert("gpu_count".into(), JsonValue::from(hw.gpu_count));
    if let Some(addr) = opts.private_addr.as_deref() {
        payload.insert("private_addr".into(), JsonValue::from(addr));
    }
    if let Some(addr) = opts.advertise_addr.as_deref() {
        payload.insert("advertise_addr".into(), JsonValue::from(addr));
    }
    let body = JsonValue::Object(payload).to_json_string().into_bytes();

    let mut stream = TcpStream::connect(&connect_addr)
        .map_err(|e| format!("failed to connect to enroll endpoint `{connect_addr}`: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let target = format!("{base_path}/internal/v1/workers/enroll");
    let mut req = HttpRequest::new("POST", target);
    req.headers.push(("Host".to_owned(), host_port.to_owned()));
    req.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    req.headers
        .push(("Connection".to_owned(), "close".to_owned()));
    req.body = body;
    write_request(&mut stream, &req)
        .map_err(|e| format!("failed to send worker enroll request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let resp = read_response(&mut reader, &HttpLimits::default())
        .map_err(|e| format!("failed to read worker enroll response: {e}"))?;
    let resp_text = String::from_utf8_lossy(&resp.body);
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "worker enroll failed with HTTP {} {}: {}",
            resp.status,
            resp.reason,
            resp_text.trim()
        ));
    }
    parse_enroll_response(base_url, &resp_text)
}

fn parse_enroll_response(base_url: &str, body: &str) -> Result<EnrollResponse, String> {
    let val = parse_json(body).map_err(|e| format!("invalid enroll JSON response: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "enroll response must be a JSON object".to_owned())?;
    let worker_id = obj
        .get("worker_id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "enroll response missing `worker_id`".to_owned())?
        .to_owned();
    let version = obj
        .get("version")
        .and_then(JsonValue::as_str)
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_owned();
    let svid_cert_pem = obj
        .get("svid_cert_pem")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "enroll response missing `svid_cert_pem`".to_owned())?
        .to_owned();
    let svid_key_pem = obj
        .get("svid_key_pem")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "enroll response missing `svid_key_pem`".to_owned())?
        .to_owned();
    let trust_bundle_pem = obj
        .get("trust_bundle_pem")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "enroll response missing `trust_bundle_pem`".to_owned())?
        .to_owned();

    let cp_obj = obj.get("control_plane").and_then(JsonValue::as_object);
    let cp_str = |k: &str| -> String {
        cp_obj
            .and_then(|m| m.get(k))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let api_internal_url = {
        let u = cp_str("api_internal_url");
        if u.is_empty() { base_url.to_owned() } else { u }
    };

    Ok(EnrollResponse {
        worker_id,
        version,
        svid_cert_pem,
        svid_key_pem,
        trust_bundle_pem,
        control_plane: ControlPlaneEndpoints {
            api_internal_url,
            scheduler_addr: cp_str("scheduler_addr"),
            edge_addr: cp_str("edge_addr"),
            data_addr: cp_str("data_addr"),
            registry_addr: cp_str("registry_addr"),
            volume_addr: cp_str("volume_addr"),
        },
    })
}
