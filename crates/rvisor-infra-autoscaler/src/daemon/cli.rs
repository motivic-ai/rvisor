//! CLI argument parsing, fail-closed validation, and usage text for `rvisor-infra-autoscaler`.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use crate::error::AutoscalerError;
use crate::function_actuator::DEFAULT_FUNCTION_INTERVAL_MS;

/// Default region used when `--region` is omitted.
pub const DEFAULT_REGION: &str = "us-east-1";

/// Default tick interval in milliseconds (`1000` ms).
pub const DEFAULT_TICK_INTERVAL_MS: u64 = 1_000;

/// Default reconciliation interval in milliseconds (`5000` ms).
pub const DEFAULT_RECONCILE_INTERVAL_MS: u64 = 5_000;

/// Default TLS PEM reload poll interval in seconds (`5` s).
pub const DEFAULT_TLS_RELOAD_INTERVAL_SECS: u64 = 5;

/// Cloud driver backend selectable via `--driver`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum DriverKind {
    #[default]
    Static,
    Sim,
    AwsFleet,
    Gcp,
    Azure,
    Burst,
}

impl DriverKind {
    /// Canonical lowercase CLI string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Sim => "sim",
            Self::AwsFleet => "aws-fleet",
            Self::Gcp => "gcp",
            Self::Azure => "azure",
            Self::Burst => "burst",
        }
    }

    /// Parse a CLI `--driver` value.
    pub fn parse(raw: &str) -> Result<Self, AutoscalerError> {
        match raw.trim() {
            "static" => Ok(Self::Static),
            "sim" | "simulated" => Ok(Self::Sim),
            "aws" => Err(AutoscalerError::InvalidInput(
                "driver `aws` is not supported; use `--driver aws-fleet` for AWS EC2 Fleet \
                 (SigV4/XML) or `--driver sim` (`--driver simulated`) for local simulation"
                    .to_owned(),
            )),
            "aws-fleet" => Ok(Self::AwsFleet),
            "gcp" => Ok(Self::Gcp),
            "azure" => Ok(Self::Azure),
            "burst" => Ok(Self::Burst),
            other => Err(AutoscalerError::InvalidInput(format!(
                "unknown driver `{other}` (expected static|sim|simulated|aws-fleet|gcp|azure|burst)"
            ))),
        }
    }
}

impl fmt::Display for DriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Mutual TLS (X.509-SVID) configuration parsed from `--tls-*` flags.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlsCliConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub ca_path: PathBuf,
    pub trust_domain: String,
    pub region: String,
    /// Periodic PEM reload poll interval in seconds (`0` disables periodic polling; SIGHUP still reloads on Unix).
    pub reload_interval_secs: u64,
}

/// Effective authentication mode for the control and spot-notice HTTP listeners.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ControlAuthMode {
    /// Default fail-closed mode: mutating endpoints (`POST /v1/shutdown`, `POST /v1/notices*`)
    /// are rejected with `403 Forbidden` because neither mTLS nor a Bearer token file is configured.
    #[default]
    FailClosed,
    /// Mutual TLS client certificate verification via SPIFFE SVIDs.
    Mtls,
    /// Constant-time `Authorization: Bearer <token>` authentication from a token file.
    BearerToken,
    /// Both mTLS client SVID verification and Bearer token verification are required.
    MtlsAndBearerToken,
    /// Explicit loopback-only unauthenticated HTTP opt-in (`--allow-insecure-local-http`) for local dev/tests.
    InsecureLoopbackOptIn,
}

/// Action decoded from CLI arguments by [`parse_args_from`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliAction {
    Help,
    Version,
    Run(Box<AutoscalerCliConfig>),
}

/// Optional driver-specific CLI configuration (takes precedence over environment fallbacks).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DriverCliOptions {
    pub cluster_tag: Option<String>,
    pub aws_launch_template_id: Option<String>,
    pub aws_launch_template_version: Option<String>,
    pub aws_subnet_ids: Vec<String>,
    pub gcp_project_id: Option<String>,
    pub gcp_zone: Option<String>,
    pub gcp_instance_template: Option<String>,
    pub azure_subscription_id: Option<String>,
    pub azure_resource_group: Option<String>,
    pub azure_managed_identity: bool,
    pub azure_client_id: Option<String>,
    pub azure_subnet_id: Option<String>,
    pub azure_image_id: Option<String>,
    pub burst_tiers: Vec<String>,
}

/// Parsed and validated CLI configuration for `rvisor-infra-autoscaler`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutoscalerCliConfig {
    pub driver: DriverKind,
    pub region: String,
    pub status_listen: Option<SocketAddr>,
    pub addr_file: Option<PathBuf>,
    pub spot_notice_listen: Option<SocketAddr>,
    pub spot_notice_addr_file: Option<PathBuf>,
    pub tls: Option<TlsCliConfig>,
    pub control_token_file: Option<PathBuf>,
    pub notice_token_file: Option<PathBuf>,
    pub allow_insecure_local_http: bool,
    pub shadow: bool,
    pub tick_interval_ms: u64,
    pub reconcile_interval_ms: u64,
    pub membership_addrs: Vec<SocketAddr>,
    pub api_addr: Option<SocketAddr>,
    pub api_key_file: Option<PathBuf>,
    pub data_addr: Option<String>,
    pub function_interval_ms: u64,
    pub max_ticks: Option<u64>,
    pub spillover_regions: Vec<String>,
    pub rollout_max_unavailable: Option<u32>,
    pub driver_opts: DriverCliOptions,
}

impl Default for AutoscalerCliConfig {
    fn default() -> Self {
        Self {
            driver: DriverKind::Static,
            region: DEFAULT_REGION.to_owned(),
            status_listen: None,
            addr_file: None,
            spot_notice_listen: None,
            spot_notice_addr_file: None,
            tls: None,
            control_token_file: None,
            notice_token_file: None,
            allow_insecure_local_http: false,
            shadow: false,
            tick_interval_ms: DEFAULT_TICK_INTERVAL_MS,
            reconcile_interval_ms: DEFAULT_RECONCILE_INTERVAL_MS,
            membership_addrs: Vec::new(),
            api_addr: None,
            api_key_file: None,
            data_addr: None,
            function_interval_ms: DEFAULT_FUNCTION_INTERVAL_MS,
            max_ticks: None,
            spillover_regions: Vec::new(),
            rollout_max_unavailable: None,
            driver_opts: DriverCliOptions::default(),
        }
    }
}

impl AutoscalerCliConfig {
    /// Effective authentication mode for the status/control listener.
    pub fn control_auth_mode(&self) -> ControlAuthMode {
        match (
            self.tls.is_some(),
            self.control_token_file.is_some(),
            self.allow_insecure_local_http,
        ) {
            (true, true, _) => ControlAuthMode::MtlsAndBearerToken,
            (true, false, _) => ControlAuthMode::Mtls,
            (false, true, _) => ControlAuthMode::BearerToken,
            (false, false, true) => ControlAuthMode::InsecureLoopbackOptIn,
            (false, false, false) => ControlAuthMode::FailClosed,
        }
    }

    /// Effective authentication mode for the spot-notice webhook listener.
    pub fn notice_auth_mode(&self) -> ControlAuthMode {
        match (
            self.tls.is_some(),
            self.notice_token_file.is_some(),
            self.allow_insecure_local_http,
        ) {
            (true, true, _) => ControlAuthMode::MtlsAndBearerToken,
            (true, false, _) => ControlAuthMode::Mtls,
            (false, true, _) => ControlAuthMode::BearerToken,
            (false, false, true) => ControlAuthMode::InsecureLoopbackOptIn,
            (false, false, false) => ControlAuthMode::FailClosed,
        }
    }

    /// Validate invariants across all configuration fields.
    pub fn validate(&self) -> Result<(), AutoscalerError> {
        if self.region.trim().is_empty() {
            return Err(AutoscalerError::InvalidInput(
                "--region must be non-empty".to_owned(),
            ));
        }
        if self.tick_interval_ms == 0 {
            return Err(AutoscalerError::InvalidInput(
                "--tick-interval-ms must be > 0".to_owned(),
            ));
        }
        if self.reconcile_interval_ms == 0 {
            return Err(AutoscalerError::InvalidInput(
                "--reconcile-interval-ms must be > 0".to_owned(),
            ));
        }
        if self.function_interval_ms == 0 {
            return Err(AutoscalerError::InvalidInput(
                "--function-interval-ms must be > 0".to_owned(),
            ));
        }
        if let Some(0) = self.max_ticks {
            return Err(AutoscalerError::InvalidInput(
                "--max-ticks must be > 0".to_owned(),
            ));
        }
        if let Some(0) = self.rollout_max_unavailable {
            return Err(AutoscalerError::InvalidInput(
                "--rollout-max-unavailable must be >= 1".to_owned(),
            ));
        }
        if self.api_addr.is_some() && self.data_addr.is_none() {
            return Err(AutoscalerError::InvalidInput(
                "--api-addr requires --data-addr".to_owned(),
            ));
        }
        if let Some(ref addr) = self.data_addr {
            if self.api_addr.is_none() {
                return Err(AutoscalerError::InvalidInput(
                    "--data-addr requires --api-addr".to_owned(),
                ));
            }
            if addr.trim().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--data-addr must be non-empty".to_owned(),
                ));
            }
        }
        if let Some(ref path) = self.api_key_file {
            if self.api_addr.is_none() {
                return Err(AutoscalerError::InvalidInput(
                    "--api-key-file requires --api-addr".to_owned(),
                ));
            }
            if path.as_os_str().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--api-key-file must be non-empty".to_owned(),
                ));
            }
        }
        if let Some(ref path) = self.addr_file {
            if self.status_listen.is_none() {
                return Err(AutoscalerError::InvalidInput(
                    "--addr-file requires --listen (or --status-listen)".to_owned(),
                ));
            }
            if path.as_os_str().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--addr-file must be non-empty".to_owned(),
                ));
            }
        }
        if let Some(ref path) = self.spot_notice_addr_file {
            if self.spot_notice_listen.is_none() {
                return Err(AutoscalerError::InvalidInput(
                    "--spot-notice-addr-file requires --spot-notice-listen".to_owned(),
                ));
            }
            if path.as_os_str().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--spot-notice-addr-file must be non-empty".to_owned(),
                ));
            }
        }
        if let Some(ref path) = self.control_token_file
            && path.as_os_str().is_empty()
        {
            return Err(AutoscalerError::InvalidInput(
                "--control-token-file must be non-empty".to_owned(),
            ));
        }
        if let Some(ref path) = self.notice_token_file
            && path.as_os_str().is_empty()
        {
            return Err(AutoscalerError::InvalidInput(
                "--notice-token-file must be non-empty".to_owned(),
            ));
        }
        if self.allow_insecure_local_http {
            if let Some(addr) = self.status_listen
                && !addr.ip().is_loopback()
            {
                return Err(AutoscalerError::InvalidInput(format!(
                    "--allow-insecure-local-http requires loopback --listen address, got {addr}"
                )));
            }
            if let Some(addr) = self.spot_notice_listen
                && !addr.ip().is_loopback()
            {
                return Err(AutoscalerError::InvalidInput(format!(
                    "--allow-insecure-local-http requires loopback --spot-notice-listen address, got {addr}"
                )));
            }
        }
        if let Some(ref tls) = self.tls {
            if tls.cert_path.as_os_str().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--tls-cert must be non-empty".to_owned(),
                ));
            }
            if tls.key_path.as_os_str().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--tls-key must be non-empty".to_owned(),
                ));
            }
            if tls.ca_path.as_os_str().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--tls-ca must be non-empty".to_owned(),
                ));
            }
            if tls.trust_domain.trim().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--tls-trust-domain must be non-empty".to_owned(),
                ));
            }
            if tls.region.trim().is_empty() {
                return Err(AutoscalerError::InvalidInput(
                    "--tls-region must be non-empty".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// CLI help text printed on `-h` / `--help` / `help`.
pub fn usage_text() -> &'static str {
    "Usage: rvisor-infra-autoscaler [OPTIONS]\n\n\
     Runs the rvisor fleet autoscaler daemon, cloud driver reconciliation loop,\n\
     regional blackout guard, rollout controller, status server, and spot-notice webhook.\n\n\
     Options:\n\
       --driver <static|sim|simulated|aws-fleet|gcp|azure|burst>\n\
                                     Cloud driver backend (default: static)\n\
       --region <name>               Region name (default: us-east-1)\n\
       --listen <host:port>          Status & control listener (alias: --status-listen; supports :0)\n\
       --addr-file <path>            Atomic file for bound --listen address\n\
       --spot-notice-listen <addr>   Spot-notice webhook listener (supports :0)\n\
       --spot-notice-addr-file <p>   Atomic file for bound --spot-notice-listen address\n\
       --control-token-file <path>   File holding Bearer token for /status and /v1/shutdown\n\
       --notice-token-file <path>    File holding Bearer token for /v1/notices*\n\
       --allow-insecure-local-http   Allow unauthenticated loopback-only HTTP for local dev/tests\n\
       --tls-cert <pem>              Leaf X.509-SVID certificate chain PEM (enables mTLS)\n\
       --tls-key <pem>               Leaf X.509-SVID private key PEM\n\
       --tls-ca <pem>                Trust bundle CA PEM (alias: --tls-trust-bundle)\n\
       --tls-trust-domain <domain>   SPIFFE trust domain for mTLS peer verification\n\
       --tls-region <region>         SPIFFE region for mTLS peer verification\n\
       --tls-reload-interval-secs <s>\n\
                                     PEM reload poll interval in seconds (default: 5, 0 disables)\n\
       --shadow                      Run in live shadow / dry-run mode (no cloud mutations)\n\
       --tick-interval-ms <ms>       Main loop tick interval in ms (default: 1000)\n\
       --reconcile-interval-ms <ms>  Cloud reconciliation interval in ms (default: 5000)\n\
       --membership-addr <addr>      Membership server addr (repeatable or comma-separated)\n\
       --spillover-region <region>   Healthy fallback region for blackout spillover (repeatable/CSV)\n\
       --rollout-max-unavailable <n> Maximum concurrent in-flight worker upgrades (default: 2)\n\
       --api-addr <host:port>        Control-plane API address (enables Function pool loop).\n\
                                     Run only one autoscaler per API, or two will post conflicting decisions.\n\
       --api-key-file <path>         File holding the admin Bearer API key (requires --api-addr)\n\
       --data-addr <endpoint>        Data service endpoint for queue stats (requires --api-addr)\n\
       --function-interval-ms <ms>   Function pool loop interval in ms (default: 1000)\n\
       --max-ticks <n>               Exit cleanly after <n> ticks (default: run until signal)\n\
       --once                        Shorthand for --max-ticks 1\n\
       --cluster-tag <tag>           Cluster ownership tag for cloud instances (default: rvisor)\n\
       --aws-launch-template-id <id> AWS EC2 Launch Template ID (for --driver aws-fleet)\n\
       --aws-launch-template-version <v>\n\
                                     AWS EC2 Launch Template version (default: $Default)\n\
       --aws-subnet-ids <csv>        Comma-separated AWS subnet IDs\n\
       --gcp-project-id <id>         GCP project ID (for --driver gcp)\n\
       --gcp-zone <zone>             GCP compute zone (for --driver gcp)\n\
       --gcp-instance-template <url> Optional GCP source instance template\n\
       --azure-subscription-id <id>  Azure subscription ID (for --driver azure)\n\
       --azure-resource-group <rg>   Azure resource group (for --driver azure)\n\
       --azure-managed-identity      Use Azure IMDS managed identity instead of bearer token\n\
       --azure-client-id <id>        User-assigned Azure managed identity client ID\n\
       --azure-subnet-id <id>        Azure subnet ARM resource ID\n\
       --azure-image-id <id>         Azure VM image ARM resource ID\n\
       --burst-tiers <csv>           Ordered burst tiers: sim|aws-fleet|gcp|azure (for --driver burst)\n\
       -V, --version                 Print version and exit\n\
       -h, --help, help              Print this help and exit\n\n\
     Environment variables (credentials, endpoints, and CLI flag fallbacks):\n\
       AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN\n\
                                     AWS SigV4 credentials for --driver aws-fleet\n\
       RVISOR_AWS_EC2_ENDPOINT       Custom AWS EC2 endpoint URL override\n\
       RVISOR_AWS_LAUNCH_TEMPLATE_ID, RVISOR_AWS_LAUNCH_TEMPLATE_VERSION, RVISOR_AWS_SUBNET_IDS\n\
                                     Fallbacks for --aws-* flags\n\
       RVISOR_GCP_ACCESS_TOKEN / GCP_ACCESS_TOKEN\n\
                                     GCP OAuth2 access token for --driver gcp\n\
       RVISOR_GCP_ENDPOINT           Custom GCP Compute API endpoint URL override\n\
       RVISOR_GCP_PROJECT_ID / GCP_PROJECT_ID, RVISOR_GCP_ZONE / GCP_ZONE, RVISOR_GCP_INSTANCE_TEMPLATE\n\
                                     Fallbacks for --gcp-* flags\n\
       RVISOR_AZURE_ACCESS_TOKEN / AZURE_ACCESS_TOKEN\n\
                                     Azure ARM bearer token for --driver azure\n\
       RVISOR_AZURE_API_ENDPOINT     Custom Azure ARM endpoint URL override\n\
       RVISOR_AZURE_SUBSCRIPTION_ID / AZURE_SUBSCRIPTION_ID, RVISOR_AZURE_RESOURCE_GROUP / AZURE_RESOURCE_GROUP,\n\
       RVISOR_AZURE_USE_MANAGED_IDENTITY, RVISOR_AZURE_CLIENT_ID, RVISOR_AZURE_SUBNET_ID, RVISOR_AZURE_IMAGE_ID\n\
                                     Fallbacks for --azure-* flags\n\
       RVISOR_CLUSTER_TAG            Fallback for --cluster-tag\n\
       RVISOR_BURST_TIERS            Fallback for --burst-tiers"
}

/// Parse CLI arguments (excluding `argv[0]`) into a [`CliAction`].
pub fn parse_args_from<I, S>(args: I) -> Result<CliAction, AutoscalerError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut config = AutoscalerCliConfig::default();

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_ca: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_reload_interval_secs: Option<u64> = None;

    let mut i = 0usize;
    while i < items.len() {
        let raw = items[i].as_str();
        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw, None),
        };

        let next_value = |idx: &mut usize,
                          inline: Option<&str>,
                          name: &str|
         -> Result<String, AutoscalerError> {
            if let Some(v) = inline {
                return Ok(v.to_owned());
            }
            *idx += 1;
            items
                .get(*idx)
                .cloned()
                .ok_or_else(|| AutoscalerError::InvalidInput(format!("missing value for {name}")))
        };

        match flag {
            "-h" | "--help" | "help" => return Ok(CliAction::Help),
            "-V" | "--version" => return Ok(CliAction::Version),
            "--driver" => {
                let val = next_value(&mut i, inline_val, "--driver")?;
                config.driver = DriverKind::parse(&val)?;
            }
            "--region" => {
                let val = next_value(&mut i, inline_val, "--region")?;
                if val.trim().is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--region must be non-empty".to_owned(),
                    ));
                }
                config.region = val.trim().to_owned();
            }
            "--listen" | "--status-listen" => {
                let val = next_value(&mut i, inline_val, flag)?;
                let addr: SocketAddr = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!("invalid {flag} `{val}`: {e}"))
                })?;
                config.status_listen = Some(addr);
            }
            "--addr-file" => {
                let val = next_value(&mut i, inline_val, "--addr-file")?;
                if val.trim().is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--addr-file must be non-empty".to_owned(),
                    ));
                }
                config.addr_file = Some(PathBuf::from(val));
            }
            "--spot-notice-listen" => {
                let val = next_value(&mut i, inline_val, "--spot-notice-listen")?;
                let addr: SocketAddr = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!(
                        "invalid --spot-notice-listen `{val}`: {e}"
                    ))
                })?;
                config.spot_notice_listen = Some(addr);
            }
            "--spot-notice-addr-file" => {
                let val = next_value(&mut i, inline_val, "--spot-notice-addr-file")?;
                if val.trim().is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--spot-notice-addr-file must be non-empty".to_owned(),
                    ));
                }
                config.spot_notice_addr_file = Some(PathBuf::from(val));
            }
            "--control-token-file" => {
                let val = next_value(&mut i, inline_val, "--control-token-file")?;
                if val.trim().is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--control-token-file must be non-empty".to_owned(),
                    ));
                }
                config.control_token_file = Some(PathBuf::from(val));
            }
            "--notice-token-file" => {
                let val = next_value(&mut i, inline_val, "--notice-token-file")?;
                if val.trim().is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--notice-token-file must be non-empty".to_owned(),
                    ));
                }
                config.notice_token_file = Some(PathBuf::from(val));
            }
            "--allow-insecure-local-http" => {
                if inline_val.is_some() {
                    return Err(AutoscalerError::InvalidInput(
                        "--allow-insecure-local-http does not accept a value".to_owned(),
                    ));
                }
                config.allow_insecure_local_http = true;
            }
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(next_value(&mut i, inline_val, "--tls-cert")?));
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(next_value(&mut i, inline_val, "--tls-key")?));
            }
            "--tls-ca" | "--tls-trust-bundle" => {
                tls_ca = Some(PathBuf::from(next_value(&mut i, inline_val, flag)?));
            }
            "--tls-trust-domain" => {
                tls_trust_domain = Some(next_value(&mut i, inline_val, "--tls-trust-domain")?);
            }
            "--tls-region" => {
                tls_region = Some(next_value(&mut i, inline_val, "--tls-region")?);
            }
            "--tls-reload-interval-secs" => {
                let val = next_value(&mut i, inline_val, "--tls-reload-interval-secs")?;
                let secs: u64 = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!(
                        "invalid --tls-reload-interval-secs `{val}`: {e}"
                    ))
                })?;
                tls_reload_interval_secs = Some(secs);
            }
            "--shadow" => {
                if inline_val.is_some() {
                    return Err(AutoscalerError::InvalidInput(
                        "--shadow does not accept a value".to_owned(),
                    ));
                }
                config.shadow = true;
            }
            "--tick-interval-ms" => {
                let val = next_value(&mut i, inline_val, "--tick-interval-ms")?;
                let ms: u64 = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!(
                        "invalid --tick-interval-ms `{val}`: {e}"
                    ))
                })?;
                config.tick_interval_ms = ms;
            }
            "--reconcile-interval-ms" => {
                let val = next_value(&mut i, inline_val, "--reconcile-interval-ms")?;
                let ms: u64 = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!(
                        "invalid --reconcile-interval-ms `{val}`: {e}"
                    ))
                })?;
                config.reconcile_interval_ms = ms;
            }
            "--membership-addr" => {
                let val = next_value(&mut i, inline_val, "--membership-addr")?;
                let mut added = 0usize;
                for part in val.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let addr: SocketAddr = trimmed.parse().map_err(|e| {
                        AutoscalerError::InvalidInput(format!(
                            "invalid --membership-addr `{trimmed}`: {e}"
                        ))
                    })?;
                    config.membership_addrs.push(addr);
                    added += 1;
                }
                if added == 0 {
                    return Err(AutoscalerError::InvalidInput(
                        "--membership-addr requires at least one host:port".to_owned(),
                    ));
                }
            }
            "--spillover-region" => {
                let val = next_value(&mut i, inline_val, "--spillover-region")?;
                let mut added = 0usize;
                for part in val.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        config.spillover_regions.push(trimmed.to_owned());
                        added += 1;
                    }
                }
                if added == 0 {
                    return Err(AutoscalerError::InvalidInput(
                        "--spillover-region requires at least one non-empty region".to_owned(),
                    ));
                }
            }
            "--rollout-max-unavailable" => {
                let val = next_value(&mut i, inline_val, "--rollout-max-unavailable")?;
                let n: u32 = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!(
                        "invalid --rollout-max-unavailable `{val}`: {e}"
                    ))
                })?;
                config.rollout_max_unavailable = Some(n);
            }
            "--api-addr" => {
                let val = next_value(&mut i, inline_val, "--api-addr")?;
                let addr: SocketAddr = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!("invalid --api-addr `{val}`: {e}"))
                })?;
                config.api_addr = Some(addr);
            }
            "--api-key-file" => {
                let val = next_value(&mut i, inline_val, "--api-key-file")?;
                if val.trim().is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--api-key-file must be non-empty".to_owned(),
                    ));
                }
                config.api_key_file = Some(PathBuf::from(val));
            }
            "--data-addr" => {
                let val = next_value(&mut i, inline_val, "--data-addr")?;
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    return Err(AutoscalerError::InvalidInput(
                        "--data-addr must be non-empty".to_owned(),
                    ));
                }
                config.data_addr = Some(trimmed.to_owned());
            }
            "--function-interval-ms" => {
                let val = next_value(&mut i, inline_val, "--function-interval-ms")?;
                let ms: u64 = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!(
                        "invalid --function-interval-ms `{val}`: {e}"
                    ))
                })?;
                config.function_interval_ms = ms;
            }
            "--max-ticks" => {
                let val = next_value(&mut i, inline_val, "--max-ticks")?;
                let n: u64 = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!("invalid --max-ticks `{val}`: {e}"))
                })?;
                config.max_ticks = Some(n);
            }
            "--once" => {
                if inline_val.is_some() {
                    return Err(AutoscalerError::InvalidInput(
                        "--once does not accept a value".to_owned(),
                    ));
                }
                config.max_ticks = Some(1);
            }
            "--cluster-tag" => {
                config.driver_opts.cluster_tag =
                    Some(next_value(&mut i, inline_val, "--cluster-tag")?);
            }
            "--aws-launch-template-id" => {
                config.driver_opts.aws_launch_template_id =
                    Some(next_value(&mut i, inline_val, "--aws-launch-template-id")?);
            }
            "--aws-launch-template-version" => {
                config.driver_opts.aws_launch_template_version = Some(next_value(
                    &mut i,
                    inline_val,
                    "--aws-launch-template-version",
                )?);
            }
            "--aws-subnet-ids" => {
                let val = next_value(&mut i, inline_val, "--aws-subnet-ids")?;
                config.driver_opts.aws_subnet_ids.extend(
                    val.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            "--gcp-project-id" => {
                config.driver_opts.gcp_project_id =
                    Some(next_value(&mut i, inline_val, "--gcp-project-id")?);
            }
            "--gcp-zone" => {
                config.driver_opts.gcp_zone = Some(next_value(&mut i, inline_val, "--gcp-zone")?);
            }
            "--gcp-instance-template" => {
                config.driver_opts.gcp_instance_template =
                    Some(next_value(&mut i, inline_val, "--gcp-instance-template")?);
            }
            "--azure-subscription-id" => {
                config.driver_opts.azure_subscription_id =
                    Some(next_value(&mut i, inline_val, "--azure-subscription-id")?);
            }
            "--azure-resource-group" => {
                config.driver_opts.azure_resource_group =
                    Some(next_value(&mut i, inline_val, "--azure-resource-group")?);
            }
            "--azure-managed-identity" => {
                if inline_val.is_some() {
                    return Err(AutoscalerError::InvalidInput(
                        "--azure-managed-identity does not accept a value".to_owned(),
                    ));
                }
                config.driver_opts.azure_managed_identity = true;
            }
            "--azure-client-id" => {
                config.driver_opts.azure_client_id =
                    Some(next_value(&mut i, inline_val, "--azure-client-id")?);
            }
            "--azure-subnet-id" => {
                config.driver_opts.azure_subnet_id =
                    Some(next_value(&mut i, inline_val, "--azure-subnet-id")?);
            }
            "--azure-image-id" => {
                config.driver_opts.azure_image_id =
                    Some(next_value(&mut i, inline_val, "--azure-image-id")?);
            }
            "--burst-tiers" => {
                let val = next_value(&mut i, inline_val, "--burst-tiers")?;
                config.driver_opts.burst_tiers.extend(
                    val.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            other => {
                return Err(AutoscalerError::InvalidInput(format!(
                    "unknown argument `{other}` (run with --help)"
                )));
            }
        }
        i += 1;
    }

    let any_required_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_ca.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();

    if any_required_tls {
        let cert_path = tls_cert.ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "partial TLS configuration: missing --tls-cert (all of --tls-cert, --tls-key, --tls-ca, --tls-trust-domain, --tls-region are required)".to_owned(),
            )
        })?;
        let key_path = tls_key.ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "partial TLS configuration: missing --tls-key (all of --tls-cert, --tls-key, --tls-ca, --tls-trust-domain, --tls-region are required)".to_owned(),
            )
        })?;
        let ca_path = tls_ca.ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "partial TLS configuration: missing --tls-ca (all of --tls-cert, --tls-key, --tls-ca, --tls-trust-domain, --tls-region are required)".to_owned(),
            )
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "partial TLS configuration: missing --tls-trust-domain (all of --tls-cert, --tls-key, --tls-ca, --tls-trust-domain, --tls-region are required)".to_owned(),
            )
        })?;
        let region = tls_region.ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-ca, --tls-trust-domain, --tls-region are required)".to_owned(),
            )
        })?;
        config.tls = Some(TlsCliConfig {
            cert_path,
            key_path,
            ca_path,
            trust_domain,
            region,
            reload_interval_secs: tls_reload_interval_secs
                .unwrap_or(DEFAULT_TLS_RELOAD_INTERVAL_SECS),
        });
    } else if tls_reload_interval_secs.is_some() {
        return Err(AutoscalerError::InvalidInput(
            "--tls-reload-interval-secs requires --tls-cert, --tls-key, --tls-ca, --tls-trust-domain, and --tls-region"
                .to_owned(),
        ));
    }

    config.validate()?;
    Ok(CliAction::Run(Box::new(config)))
}
