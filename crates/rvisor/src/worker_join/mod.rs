//! Pull-mode `rvisor worker join` enrollment, `/etc/rvisor/worker.toml` generation, and supervision.

pub mod config;
pub mod detect;
pub mod supervise;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rvisor_common::http1::HttpRequest;

use crate::fleet::https::{
    DEFAULT_HTTP_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES, HttpClientOptions, ParsedHttpUrl,
    send_http_request,
};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::util::write_file_atomic;

pub use config::{
    ControlPlaneEndpoints, DEFAULT_TRUST_DOMAIN, RelayConfig, SvidPaths, WorkerHardwareConfig,
    WorkerIdentityConfig, WorkerTomlConfig,
};
pub use detect::{HostHardwareProbe, parse_nvidia_smi_list, parse_proc_meminfo_mib};
pub use supervise::{
    DEFAULT_DATA_RELAY_SOCKET, DEFAULT_PAGER_CACHE_DIR, DEFAULT_PAGER_SOCKET, ENV_SYSTEMCTL_BIN,
    SuperviseMode, data_relay_cli_args, materialize_supervision_artifacts, pager_cli_args,
    render_background_supervisor_script, render_data_relay_systemd_unit, render_pager_systemd_unit,
    render_worker_systemd_unit, start_background_supervisor, start_systemd_units,
};

/// Default configuration file path for `rvisor worker join`.
pub const DEFAULT_WORKER_CONFIG_PATH: &str = "/etc/rvisor/worker.toml";
/// Default SVID credential directory.
pub const DEFAULT_SVID_DIR: &str = "/etc/rvisor/svid";
/// Default systemd unit directory.
pub const DEFAULT_SYSTEMD_DIR: &str = "/etc/systemd/system";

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
    pub ca_cert_pem: Option<Vec<u8>>,
    pub start: bool,
    pub dry_run: bool,
}

/// Result of executing `rvisor worker join`.
#[derive(Clone, Debug)]
pub struct WorkerJoinResult {
    pub worker_id: String,
    pub config: WorkerTomlConfig,
    pub effective_supervise: SuperviseMode,
    pub rendered_supervision: String,
    pub written_paths: Vec<PathBuf>,
    pub started: bool,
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

    let config = WorkerTomlConfig {
        spiffe_uri: None,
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
            trust_domain: None,
        },
        relays: RelayConfig::default(),
        supervise: effective_supervise,
        hardware: WorkerHardwareConfig {
            kvm: hw.has_kvm,
            gpu_count: hw.gpu_count,
            labels,
        },
        worker: WorkerIdentityConfig {
            identity: Some(enroll.worker_id.clone()),
            trust_domain: None,
        },
    };
    config.validate()?;

    let rendered_supervision = match effective_supervise {
        SuperviseMode::Systemd => {
            render_worker_systemd_unit(&opts.config_path, "/usr/local/bin/rvisor-worker")?
        }
        SuperviseMode::Background | SuperviseMode::Auto => {
            let state_dir = opts
                .config_path
                .parent()
                .unwrap_or_else(|| Path::new("/var/lib/rvisor"))
                .join("run");
            render_background_supervisor_script(&opts.config_path, &state_dir, &config)?
        }
    };

    let mut written_paths = Vec::new();
    let mut started = false;
    if !opts.dry_run {
        write_file_atomic(&cert_path, &enroll.svid_cert_pem)?;
        written_paths.push(cert_path);
        write_file_atomic(&key_path, &enroll.svid_key_pem)?;
        written_paths.push(key_path);
        write_file_atomic(&bundle_path, &enroll.trust_bundle_pem)?;
        written_paths.push(bundle_path);

        write_file_atomic(&opts.config_path, &config.render_toml())?;
        written_paths.push(opts.config_path.clone());

        let mut bg_script_path: Option<PathBuf> = None;
        if let Some(unit_dir) = opts.unit_out_dir.as_deref() {
            let sup_paths = materialize_supervision_artifacts(
                &config,
                &opts.config_path,
                effective_supervise,
                unit_dir,
            )?;
            if matches!(
                effective_supervise,
                SuperviseMode::Background | SuperviseMode::Auto
            ) {
                bg_script_path = sup_paths.first().cloned();
            }
            written_paths.extend(sup_paths);
        }

        if opts.start {
            match effective_supervise {
                SuperviseMode::Systemd => start_systemd_units(&config)?,
                SuperviseMode::Background | SuperviseMode::Auto => {
                    let script = match bg_script_path {
                        Some(p) => p,
                        None => {
                            let fallback_dir = opts
                                .config_path
                                .parent()
                                .unwrap_or_else(|| Path::new("/var/lib/rvisor"));
                            let sup_paths = materialize_supervision_artifacts(
                                &config,
                                &opts.config_path,
                                effective_supervise,
                                fallback_dir,
                            )?;
                            written_paths.extend(sup_paths.clone());
                            sup_paths.into_iter().next().ok_or_else(|| {
                                "failed to materialize background supervisor script".to_owned()
                            })?
                        }
                    };
                    start_background_supervisor(&script)?;
                }
            }
            started = true;
        }
    }

    Ok(WorkerJoinResult {
        worker_id: enroll.worker_id,
        config,
        effective_supervise,
        rendered_supervision,
        written_paths,
        started,
        dry_run: opts.dry_run,
    })
}

fn call_enroll_http(
    base_url: &str,
    opts: &WorkerJoinOptions,
    hw: &HostHardwareProbe,
) -> Result<EnrollResponse, String> {
    let parsed = ParsedHttpUrl::parse(base_url)?;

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

    let target = format!("{}/internal/v1/workers/enroll", parsed.base_path);
    let mut req = HttpRequest::new("POST", target);
    req.headers
        .push(("Host".to_owned(), parsed.host_header.clone()));
    req.headers
        .push(("Content-Type".to_owned(), "application/json".to_owned()));
    req.headers
        .push(("Connection".to_owned(), "close".to_owned()));
    req.body = body;

    let http_opts = HttpClientOptions {
        connect_timeout: DEFAULT_HTTP_TIMEOUT,
        io_timeout: DEFAULT_HTTP_TIMEOUT,
        max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        ca_cert_pem: opts.ca_cert_pem.as_deref(),
    };
    let resp = send_http_request(&parsed, &req, &http_opts)?;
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
