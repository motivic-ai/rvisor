//! Production daemon runtime and CLI for `rvisor-infra-autoscaler` (Phase 3B.2).
//!
//! Wires together:
//! - CLI configuration parsing and fail-closed validation ([`AutoscalerCliConfig`],
//!   [`parse_args_from`])
//! - Multi-cloud driver selection (`static`, `sim`, `aws`, `aws-fleet`, `gcp`, `azure`, `burst`)
//! - Periodic fleet reconciliation and scaling loop ([`AutoscalerCore`], [`CloudReconciler`],
//!   [`ShadowPolicyRunner`])
//! - Optional C0 membership polling ([`MembershipAutoscalerClient`])
//! - Pure-`std` HTTP/1.1 observability & control server (`GET /healthz`, `GET /status`,
//!   `POST /v1/shutdown`) with atomic `--addr-file` publication
//! - Pure-`std` HTTP/1.1 spot-notice webhook server (`POST /v1/notices`, `/v1/notices/aws`,
//!   `/v1/notices/gcp`, `/v1/notices/azure`) feeding [`SpotNoticeHub`] and [`AutoscalerCore`]
//!   with atomic `--spot-notice-addr-file` publication
//! - RAII [`AutoscalerDaemonHandle`] for clean in-process and binary lifecycle management

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::HostArch;

use crate::azure_spot::{AzureAuthConfig, AzureSpotConfig, AzureSpotDriver};
use crate::bursting::{BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy};
use crate::cloud::{
    AwsDriver, AwsDriverConfig, CloudDriver as LegacyCloudDriver, CloudEvent, CloudInstanceId,
    ReclaimNotice, StaticDriver, parse_eventbridge_event,
};
use crate::ec2_fleet::{AwsCredentials, AwsEc2FleetDriver, Ec2FleetConfig};
use crate::error::AutoscalerError;
use crate::fleet_cloud::{
    Clock, CloudDriver as FleetCloudDriver, CloudError, CloudInstance as FleetCloudInstance,
    CloudQuota, FleetLaunchRequest, FleetLaunchResult, MachineCatalogEntry, QuotaLimit,
    SimulatedCloudDriver, SystemClock,
};
use crate::fleet_core::{AutoscalerCore, AutoscalerCoreConfig, FleetDemandSnapshot, LeaseToken};
use crate::function_actuator::{
    DEFAULT_FUNCTION_INTERVAL_MS, FunctionPoolActuator, FunctionPoolsStatusSnapshot,
    HttpFunctionApiClient,
};
use crate::function_discovery::FunctionDiscoveryConfig;
use crate::gcp_spot::{
    GcpCredentials, GcpSpotConfig, GcpSpotDriver, parse_azure_scheduled_events,
    parse_gcp_preempted_metadata,
};
use crate::host::AutoscalerHost;
use crate::json::{JsonValue, json_quote, parse_json};
use crate::membership_adapter::{MembershipAutoscalerClient, MembershipAutoscalerConfig};
use crate::policy::TargetBandScalePolicy;
use crate::pool_scaler::QueueSignalPoller;
use crate::reconcile::{CloudReconciler, MembershipWorkerView, ReconcileConfig, SpotNoticeHub};
use crate::shadow::ShadowPolicyRunner;
use crate::signals::FleetSignals;
use crate::state_machine::WorkerLifecycleState;

/// Default region used when `--region` is omitted.
pub const DEFAULT_REGION: &str = "us-east-1";

/// Default tick interval in milliseconds (`1000` ms).
pub const DEFAULT_TICK_INTERVAL_MS: u64 = 1_000;

/// Default reconciliation interval in milliseconds (`5000` ms).
pub const DEFAULT_RECONCILE_INTERVAL_MS: u64 = 5_000;

/// Maximum accepted HTTP request header size (16 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

/// Maximum accepted HTTP request body size (64 KiB).
pub const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;

/// Per-connection HTTP read/write timeout.
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Non-blocking accept poll sleep interval.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Sleep granularity inside the tick loop for responsive shutdown.
const TICK_SLEEP_SLICE: Duration = Duration::from_millis(10);

/// Atomic counter for unique temporary file names during atomic addr-file writes.
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

// ============================================================================
// CLI Configuration & Argument Parsing
// ============================================================================

/// Cloud driver backend selectable via `--driver`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum DriverKind {
    #[default]
    Static,
    Sim,
    Aws,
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
            Self::Aws => "aws",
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
            "sim" => Ok(Self::Sim),
            "aws" => Ok(Self::Aws),
            "aws-fleet" => Ok(Self::AwsFleet),
            "gcp" => Ok(Self::Gcp),
            "azure" => Ok(Self::Azure),
            "burst" => Ok(Self::Burst),
            other => Err(AutoscalerError::InvalidInput(format!(
                "unknown driver `{other}` (expected static|sim|aws|aws-fleet|gcp|azure|burst)"
            ))),
        }
    }
}

impl fmt::Display for DriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Action decoded from CLI arguments by [`parse_args_from`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliAction {
    Help,
    Version,
    Run(Box<AutoscalerCliConfig>),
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
    pub shadow: bool,
    pub tick_interval_ms: u64,
    pub reconcile_interval_ms: u64,
    pub membership_addrs: Vec<SocketAddr>,
    pub api_addr: Option<SocketAddr>,
    pub api_key_file: Option<PathBuf>,
    pub data_addr: Option<String>,
    pub function_interval_ms: u64,
    pub max_ticks: Option<u64>,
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
            shadow: false,
            tick_interval_ms: DEFAULT_TICK_INTERVAL_MS,
            reconcile_interval_ms: DEFAULT_RECONCILE_INTERVAL_MS,
            membership_addrs: Vec::new(),
            api_addr: None,
            api_key_file: None,
            data_addr: None,
            function_interval_ms: DEFAULT_FUNCTION_INTERVAL_MS,
            max_ticks: None,
        }
    }
}

impl AutoscalerCliConfig {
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
                    "--addr-file requires --status-listen".to_owned(),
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
        Ok(())
    }
}

/// CLI help text printed on `-h` / `--help` / `help`.
pub fn usage_text() -> &'static str {
    "Usage: rvisor-infra-autoscaler [OPTIONS]\n\n\
     Runs the rvisor fleet autoscaler daemon, cloud driver reconciliation loop,\n\
     live shadow evaluator, status server, and multi-cloud spot-notice webhook.\n\n\
     Options:\n\
       --driver <static|sim|aws|aws-fleet|gcp|azure|burst>\n\
                                     Cloud driver backend (default: static)\n\
       --region <name>               Region name (default: us-east-1)\n\
       --status-listen <host:port>   HTTP/1.1 status & control endpoint (supports :0)\n\
       --addr-file <path>            Atomic file for bound --status-listen address\n\
       --spot-notice-listen <addr>   HTTP/1.1 spot-notice webhook listener (supports :0)\n\
       --spot-notice-addr-file <p>   Atomic file for bound --spot-notice-listen address\n\
       --shadow                      Run in live shadow / dry-run mode (no cloud mutations)\n\
       --tick-interval-ms <ms>       Main loop tick interval in ms (default: 1000)\n\
       --reconcile-interval-ms <ms>  Cloud reconciliation interval in ms (default: 5000)\n\
       --membership-addr <addr>      C0 membership server addr (repeatable or comma-separated)\n\
       --api-addr <host:port>        Control-plane API address (enables Function pool loop).\n\
                                     Run only one autoscaler per API, or two will post conflicting decisions.\n\
       --api-key-file <path>         File holding the admin Bearer API key (requires --api-addr)\n\
       --data-addr <endpoint>        Data service endpoint for queue stats (requires --api-addr)\n\
       --function-interval-ms <ms>   Function pool loop interval in ms (default: 1000)\n\
       --max-ticks <n>               Exit cleanly after <n> ticks (default: run until signal)\n\
       --once                        Shorthand for --max-ticks 1\n\
       -V, --version                 Print version and exit\n\
       -h, --help, help              Print this help and exit"
}

/// Parse CLI arguments (excluding `argv[0]`) into a [`CliAction`].
pub fn parse_args_from<I, S>(args: I) -> Result<CliAction, AutoscalerError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut config = AutoscalerCliConfig::default();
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
            "--status-listen" => {
                let val = next_value(&mut i, inline_val, "--status-listen")?;
                let addr: SocketAddr = val.parse().map_err(|e| {
                    AutoscalerError::InvalidInput(format!("invalid --status-listen `{val}`: {e}"))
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
            other => {
                return Err(AutoscalerError::InvalidInput(format!(
                    "unknown argument `{other}` (run with --help)"
                )));
            }
        }
        i += 1;
    }

    config.validate()?;
    Ok(CliAction::Run(Box::new(config)))
}

// ============================================================================
// Live Metrics & Status Snapshot
// ============================================================================

/// Point-in-time snapshot of live autoscaler daemon counters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonStatusSnapshot {
    pub driver: String,
    pub region: String,
    pub shadow: bool,
    pub ticks: u64,
    pub reconcile_runs: u64,
    pub spot_notices_ingested: u64,
    pub last_tick_unix_ms: u64,
    pub shadow_divergences: u64,
    pub tracked_workers: usize,
    pub active_drains: usize,
    pub function_pools: Option<FunctionPoolsStatusSnapshot>,
}

impl DaemonStatusSnapshot {
    /// Encode `GET /healthz` JSON response body.
    pub fn to_healthz_json(&self) -> String {
        format!(
            "{{\"status\":\"ok\",\"driver\":{},\"region\":{},\"shadow\":{},\"ticks\":{}}}",
            json_quote(&self.driver),
            json_quote(&self.region),
            self.shadow,
            self.ticks
        )
    }

    /// Encode `GET /status` JSON response body.
    pub fn to_status_json(&self) -> String {
        let fn_field = match &self.function_pools {
            Some(fp) => format!(",\"function_pools\":{}", fp.to_json()),
            None => String::new(),
        };
        format!(
            "{{\"driver\":{},\"region\":{},\"shadow\":{},\"ticks\":{},\"reconcile_runs\":{},\"spot_notices_ingested\":{},\"last_tick_unix_ms\":{},\"shadow_divergences\":{},\"tracked_workers\":{},\"active_drains\":{}{}}}",
            json_quote(&self.driver),
            json_quote(&self.region),
            self.shadow,
            self.ticks,
            self.reconcile_runs,
            self.spot_notices_ingested,
            self.last_tick_unix_ms,
            self.shadow_divergences,
            self.tracked_workers,
            self.active_drains,
            fn_field
        )
    }
}

struct DaemonMetrics {
    driver: String,
    region: String,
    shadow: bool,
    ticks: AtomicU64,
    reconcile_runs: AtomicU64,
    spot_notices_ingested: AtomicU64,
    last_tick_unix_ms: AtomicU64,
    shadow_divergences: AtomicU64,
    tracked_workers: AtomicUsize,
    active_drains: AtomicUsize,
    function_pools: Mutex<Option<FunctionPoolsStatusSnapshot>>,
}

impl DaemonMetrics {
    fn new(config: &AutoscalerCliConfig) -> Self {
        let initial_fn_pools = config
            .api_addr
            .map(|_| FunctionPoolsStatusSnapshot::default());
        Self {
            driver: config.driver.as_str().to_owned(),
            region: config.region.clone(),
            shadow: config.shadow,
            ticks: AtomicU64::new(0),
            reconcile_runs: AtomicU64::new(0),
            spot_notices_ingested: AtomicU64::new(0),
            last_tick_unix_ms: AtomicU64::new(0),
            shadow_divergences: AtomicU64::new(0),
            tracked_workers: AtomicUsize::new(0),
            active_drains: AtomicUsize::new(0),
            function_pools: Mutex::new(initial_fn_pools),
        }
    }

    fn set_function_pools(&self, snap: FunctionPoolsStatusSnapshot) {
        let mut guard = self
            .function_pools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(snap);
    }

    fn snapshot(&self) -> DaemonStatusSnapshot {
        let function_pools = self
            .function_pools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        DaemonStatusSnapshot {
            driver: self.driver.clone(),
            region: self.region.clone(),
            shadow: self.shadow,
            ticks: self.ticks.load(Ordering::Acquire),
            reconcile_runs: self.reconcile_runs.load(Ordering::Acquire),
            spot_notices_ingested: self.spot_notices_ingested.load(Ordering::Acquire),
            last_tick_unix_ms: self.last_tick_unix_ms.load(Ordering::Acquire),
            shadow_divergences: self.shadow_divergences.load(Ordering::Acquire),
            tracked_workers: self.tracked_workers.load(Ordering::Acquire),
            active_drains: self.active_drains.load(Ordering::Acquire),
            function_pools,
        }
    }
}

// ============================================================================
// Multi-Cloud Driver Construction
// ============================================================================

struct BoxedFleetDriver(Box<dyn FleetCloudDriver>);

impl FleetCloudDriver for BoxedFleetDriver {
    fn provider(&self) -> &str {
        self.0.provider()
    }

    fn region(&self) -> &str {
        self.0.region()
    }

    fn list_instances(&self) -> Result<Vec<FleetCloudInstance>, CloudError> {
        self.0.list_instances()
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        self.0.catalog()
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        self.0.quotas()
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        self.0.launch_fleet(req)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        self.0.terminate_instances(ids)
    }
}

fn default_machine_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry {
            machine_type: "c7g.4xlarge".to_owned(),
            arch: HostArch::Arm64,
            cpu_millis: 16_000,
            ram_mib: 32_768,
            disk_mib: 100_000,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 100,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 580_000,
        },
        MachineCatalogEntry {
            machine_type: "c7i.4xlarge".to_owned(),
            arch: HostArch::X86_64,
            cpu_millis: 16_000,
            ram_mib: 32_768,
            disk_mib: 100_000,
            gpu_kind: None,
            gpu_count: 0,
            cpu_perf_score: 100,
            numa_nodes: 1,
            supports_spot: true,
            supports_on_demand: true,
            hourly_cost_micros: 680_000,
        },
    ]
}

fn default_cloud_quotas() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(512, 64),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

fn non_empty_env(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn build_aws_fleet_driver(
    region: &str,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let creds = AwsCredentials::from_env().map_err(|e| {
        AutoscalerError::InvalidInput(format!("aws-fleet driver credentials error: {e}"))
    })?;
    let launch_template_id =
        non_empty_env(&["RVISOR_AWS_LAUNCH_TEMPLATE_ID"]).ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "aws-fleet driver requires RVISOR_AWS_LAUNCH_TEMPLATE_ID environment variable"
                    .to_owned(),
            )
        })?;
    let cluster_tag = non_empty_env(&["RVISOR_CLUSTER_TAG"]).unwrap_or_else(|| "rvisor".to_owned());
    let mut cfg = Ec2FleetConfig::new(
        region.to_owned(),
        cluster_tag,
        launch_template_id,
        default_machine_catalog(),
        default_cloud_quotas(),
    );
    if let Some(version) = non_empty_env(&["RVISOR_AWS_LAUNCH_TEMPLATE_VERSION"]) {
        cfg.launch_template_version = version;
    }
    if let Some(subnets) = non_empty_env(&["RVISOR_AWS_SUBNET_IDS"]) {
        cfg.subnet_ids = subnets
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if let Some(endpoint) = non_empty_env(&["RVISOR_AWS_EC2_ENDPOINT"]) {
        cfg.endpoint_url = Some(endpoint);
    }
    Ok(Box::new(AwsEc2FleetDriver::new(cfg, creds, clock)))
}

fn build_gcp_driver(
    _region: &str,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let project_id =
        non_empty_env(&["RVISOR_GCP_PROJECT_ID", "GCP_PROJECT_ID"]).ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "gcp driver requires RVISOR_GCP_PROJECT_ID (or GCP_PROJECT_ID) environment variable"
                    .to_owned(),
            )
        })?;
    let zone = non_empty_env(&["RVISOR_GCP_ZONE", "GCP_ZONE"]).ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "gcp driver requires RVISOR_GCP_ZONE (or GCP_ZONE) environment variable".to_owned(),
        )
    })?;
    let access_token = non_empty_env(&["RVISOR_GCP_ACCESS_TOKEN", "GCP_ACCESS_TOKEN"])
        .ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "gcp driver requires RVISOR_GCP_ACCESS_TOKEN (or GCP_ACCESS_TOKEN) environment variable"
                    .to_owned(),
            )
        })?;
    let cluster_tag = non_empty_env(&["RVISOR_CLUSTER_TAG"]).unwrap_or_else(|| "rvisor".to_owned());
    let mut cfg = GcpSpotConfig::new(
        project_id.clone(),
        zone.clone(),
        cluster_tag,
        default_machine_catalog(),
        default_cloud_quotas(),
    );
    if let Some(endpoint) = non_empty_env(&["RVISOR_GCP_ENDPOINT"]) {
        cfg.endpoint_url = Some(endpoint);
    }
    if let Some(template) = non_empty_env(&["RVISOR_GCP_INSTANCE_TEMPLATE"]) {
        cfg.source_instance_template = Some(template);
    }
    let creds = GcpCredentials::new(project_id, zone, access_token);
    Ok(Box::new(GcpSpotDriver::new(cfg, creds, clock)))
}

fn build_azure_driver(
    region: &str,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let subscription_id = non_empty_env(&["RVISOR_AZURE_SUBSCRIPTION_ID", "AZURE_SUBSCRIPTION_ID"])
        .ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "azure driver requires RVISOR_AZURE_SUBSCRIPTION_ID (or AZURE_SUBSCRIPTION_ID)"
                    .to_owned(),
            )
        })?;
    let resource_group = non_empty_env(&["RVISOR_AZURE_RESOURCE_GROUP", "AZURE_RESOURCE_GROUP"])
        .ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "azure driver requires RVISOR_AZURE_RESOURCE_GROUP (or AZURE_RESOURCE_GROUP)"
                    .to_owned(),
            )
        })?;

    let auth = if let Some(tok) =
        non_empty_env(&["RVISOR_AZURE_ACCESS_TOKEN", "AZURE_ACCESS_TOKEN"])
    {
        AzureAuthConfig::static_bearer(tok)
    } else if non_empty_env(&["RVISOR_AZURE_USE_MANAGED_IDENTITY"])
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        if let Some(client_id) = non_empty_env(&["RVISOR_AZURE_CLIENT_ID"]) {
            AzureAuthConfig::user_assigned_managed_identity(client_id)
        } else {
            AzureAuthConfig::managed_identity()
        }
    } else {
        return Err(AutoscalerError::InvalidInput(
            "azure driver requires RVISOR_AZURE_ACCESS_TOKEN (or AZURE_ACCESS_TOKEN) or RVISOR_AZURE_USE_MANAGED_IDENTITY=true"
                .to_owned(),
        ));
    };

    let cluster_tag = non_empty_env(&["RVISOR_CLUSTER_TAG"]).unwrap_or_else(|| "rvisor".to_owned());
    let mut cfg = AzureSpotConfig::new(
        subscription_id,
        resource_group,
        region.to_owned(),
        cluster_tag,
        auth,
        default_machine_catalog(),
        default_cloud_quotas(),
    );
    if let Some(endpoint) = non_empty_env(&["RVISOR_AZURE_API_ENDPOINT"]) {
        cfg.api_endpoint = endpoint;
    }
    if let Some(subnet) = non_empty_env(&["RVISOR_AZURE_SUBNET_ID"]) {
        cfg.subnet_id = Some(subnet);
    }
    if let Some(image) = non_empty_env(&["RVISOR_AZURE_IMAGE_ID"]) {
        cfg.image_id = Some(image);
    }
    Ok(Box::new(AzureSpotDriver::new(cfg, clock)))
}

fn build_burst_driver(
    region: &str,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let raw_tiers = non_empty_env(&["RVISOR_BURST_TIERS"]).ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "burst driver requires RVISOR_BURST_TIERS (comma-separated list of sim|aws-fleet|gcp|azure)"
                .to_owned(),
        )
    })?;

    let mut tiers = Vec::new();
    for (idx, part) in raw_tiers.split(',').enumerate() {
        let name = part.trim();
        if name.is_empty() {
            continue;
        }
        let (kind, unit_cost_cents_per_hr, driver): (
            BurstTierKind,
            u32,
            Box<dyn FleetCloudDriver>,
        ) = match name {
            "sim" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                50 + (idx as u32) * 10,
                Box::new(SimulatedCloudDriver::new(
                    region.to_owned(),
                    default_machine_catalog(),
                    default_cloud_quotas(),
                    Arc::clone(&clock),
                )),
            ),
            "aws-fleet" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                58,
                build_aws_fleet_driver(region, Arc::clone(&clock))?,
            ),
            "gcp" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                62,
                build_gcp_driver(region, Arc::clone(&clock))?,
            ),
            "azure" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                65,
                build_azure_driver(region, Arc::clone(&clock))?,
            ),
            other => {
                return Err(AutoscalerError::InvalidInput(format!(
                    "unknown burst tier `{other}` in RVISOR_BURST_TIERS (expected sim|aws-fleet|gcp|azure)"
                )));
            }
        };
        tiers.push(BurstTierConfig {
            name: format!("{name}-{idx}"),
            kind,
            allow_sensitive: false,
            unit_cost_cents_per_hr,
            priority: idx as u32,
            driver,
        });
    }

    if tiers.is_empty() {
        return Err(AutoscalerError::InvalidInput(
            "RVISOR_BURST_TIERS must contain at least one tier".to_owned(),
        ));
    }

    Ok(Box::new(BurstingCloudRouter::new(
        region.to_owned(),
        tiers,
        BurstingPolicy::default(),
        clock,
    )))
}

struct BuiltDrivers {
    fleet_driver: BoxedFleetDriver,
    legacy_driver: Option<Box<dyn LegacyCloudDriver>>,
}

fn build_drivers(
    config: &AutoscalerCliConfig,
    clock: Arc<dyn Clock>,
) -> Result<BuiltDrivers, AutoscalerError> {
    match config.driver {
        DriverKind::Static => Ok(BuiltDrivers {
            fleet_driver: BoxedFleetDriver(Box::new(SimulatedCloudDriver::new(
                config.region.clone(),
                Vec::new(),
                CloudQuota::default(),
                clock,
            ))),
            legacy_driver: Some(Box::new(StaticDriver::new())),
        }),
        DriverKind::Sim => Ok(BuiltDrivers {
            fleet_driver: BoxedFleetDriver(Box::new(SimulatedCloudDriver::new(
                config.region.clone(),
                default_machine_catalog(),
                default_cloud_quotas(),
                clock,
            ))),
            legacy_driver: Some(Box::new(StaticDriver::new())),
        }),
        DriverKind::Aws => {
            let region = non_empty_env(&["AWS_REGION"]).unwrap_or_else(|| config.region.clone());
            let az = non_empty_env(&["RVISOR_AWS_AZ"]).unwrap_or_else(|| format!("{region}a"));
            let vpc =
                non_empty_env(&["RVISOR_AWS_VPC"]).unwrap_or_else(|| "vpc-default".to_owned());
            let endpoint = non_empty_env(&["RVISOR_AWS_EC2_ENDPOINT"])
                .unwrap_or_else(|| "http://127.0.0.1:8080".to_owned());
            let mut aws_cfg = AwsDriverConfig::new(region, az, vpc, endpoint);
            if let Some(imds) = non_empty_env(&["RVISOR_AWS_IMDS_ENDPOINT"]) {
                aws_cfg.imds_endpoint = Some(imds);
            }
            Ok(BuiltDrivers {
                fleet_driver: BoxedFleetDriver(Box::new(SimulatedCloudDriver::new(
                    config.region.clone(),
                    Vec::new(),
                    CloudQuota::default(),
                    clock,
                ))),
                legacy_driver: Some(Box::new(AwsDriver::with_http_transport(aws_cfg))),
            })
        }
        DriverKind::AwsFleet => Ok(BuiltDrivers {
            fleet_driver: BoxedFleetDriver(build_aws_fleet_driver(&config.region, clock)?),
            legacy_driver: None,
        }),
        DriverKind::Gcp => Ok(BuiltDrivers {
            fleet_driver: BoxedFleetDriver(build_gcp_driver(&config.region, clock)?),
            legacy_driver: None,
        }),
        DriverKind::Azure => Ok(BuiltDrivers {
            fleet_driver: BoxedFleetDriver(build_azure_driver(&config.region, clock)?),
            legacy_driver: None,
        }),
        DriverKind::Burst => Ok(BuiltDrivers {
            fleet_driver: BoxedFleetDriver(build_burst_driver(&config.region, clock)?),
            legacy_driver: None,
        }),
    }
}

// ============================================================================
// Spot Notice Ingestion Shared State
// ============================================================================

struct PendingSpotDrain {
    instance_id: String,
    deadline_unix_ms: u64,
}

struct SpotNoticeState {
    hub: SpotNoticeHub,
    pending_drains: VecDeque<PendingSpotDrain>,
}

impl SpotNoticeState {
    fn new() -> Self {
        Self {
            hub: SpotNoticeHub::default(),
            pending_drains: VecDeque::new(),
        }
    }

    fn ingest_event(&mut self, event: &CloudEvent) {
        let _ = self.hub.ingest_cloud_event(event);
        if let CloudEvent::ReclaimNotice(notice) = event {
            self.pending_drains.push_back(PendingSpotDrain {
                instance_id: notice.instance_id.as_str().to_owned(),
                deadline_unix_ms: notice.deadline_unix_ms,
            });
        }
    }
}

// ============================================================================
// Daemon Handle & Background Loops
// ============================================================================

/// Live handle to a running `rvisor-infra-autoscaler` daemon instance.
///
/// Dropping the handle triggers graceful shutdown and joins all background threads.
pub struct AutoscalerDaemonHandle {
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
    status_addr: Option<SocketAddr>,
    spot_notice_addr: Option<SocketAddr>,
    tick_thread: Option<JoinHandle<()>>,
    function_thread: Option<JoinHandle<()>>,
    status_thread: Option<JoinHandle<()>>,
    spot_notice_thread: Option<JoinHandle<()>>,
}

impl AutoscalerDaemonHandle {
    /// Start the daemon with a fresh internal stop flag.
    pub fn start(config: AutoscalerCliConfig) -> Result<Self, AutoscalerError> {
        Self::start_with_stop(config, Arc::new(AtomicBool::new(false)))
    }

    /// Start the daemon sharing an externally controlled `stop` flag (for example wired to
    /// `SIGTERM`/`SIGINT` via `signal-hook`).
    pub fn start_with_stop(
        config: AutoscalerCliConfig,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, AutoscalerError> {
        Self::start_inner(config, stop, None)
    }

    fn start_inner(
        config: AutoscalerCliConfig,
        stop: Arc<AtomicBool>,
        fn_timeout_override: Option<Duration>,
    ) -> Result<Self, AutoscalerError> {
        config.validate()?;

        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let built = build_drivers(&config, Arc::clone(&clock))?;

        let membership_client = if config.membership_addrs.is_empty() {
            None
        } else {
            let mcfg = MembershipAutoscalerConfig::new(config.membership_addrs.clone())
                .with_rpc_timeout(Duration::from_millis(500))
                .with_max_leader_attempts(1);
            Some(MembershipAutoscalerClient::with_config(mcfg)?)
        };

        let function_loop_setup = if let Some(api_addr) = config.api_addr {
            let admin_token = config
                .api_key_file
                .as_deref()
                .map(read_api_key_file)
                .transpose()?;
            let mut disc_cfg = FunctionDiscoveryConfig::new(api_addr);
            disc_cfg.admin_token = admin_token;
            if let Some(timeout) = fn_timeout_override {
                disc_cfg.connect_timeout = timeout;
                disc_cfg.io_timeout = timeout;
            }
            let mut api_client = HttpFunctionApiClient::new(disc_cfg)?;
            if let Some(timeout) = fn_timeout_override {
                api_client = api_client.with_api_timeout(timeout)?;
            }
            let data_addr = config.data_addr.clone().ok_or_else(|| {
                AutoscalerError::InvalidInput("--api-addr requires --data-addr".to_owned())
            })?;
            let mut queue_poller = QueueSignalPoller::new(data_addr);
            if let Some(timeout) = fn_timeout_override {
                queue_poller = queue_poller.with_timeout(Some(timeout));
            }
            Some((
                api_client,
                queue_poller,
                config.shadow,
                Duration::from_millis(config.function_interval_ms),
                config.max_ticks,
            ))
        } else {
            None
        };

        let metrics = Arc::new(DaemonMetrics::new(&config));
        let spot_state = Arc::new(Mutex::new(SpotNoticeState::new()));

        // Bind optional status HTTP listener before spawning threads so errors fail fast
        // and bound ephemeral ports are immediately known.
        let (status_listener, status_addr) = match config.status_listen {
            Some(addr) => {
                let listener = TcpListener::bind(addr)?;
                let bound = listener.local_addr()?;
                listener.set_nonblocking(true)?;
                if let Some(ref path) = config.addr_file {
                    write_addr_file_atomic(path, bound)?;
                }
                (Some(listener), Some(bound))
            }
            None => (None, None),
        };

        // Bind optional spot-notice webhook listener.
        let (spot_listener, spot_notice_addr) = match config.spot_notice_listen {
            Some(addr) => {
                let listener = TcpListener::bind(addr)?;
                let bound = listener.local_addr()?;
                listener.set_nonblocking(true)?;
                if let Some(ref path) = config.spot_notice_addr_file {
                    write_addr_file_atomic(path, bound)?;
                }
                (Some(listener), Some(bound))
            }
            None => (None, None),
        };

        let status_thread = status_listener.map(|listener| {
            let stop_flag = Arc::clone(&stop);
            let metrics_ref = Arc::clone(&metrics);
            thread::Builder::new()
                .name("autoscaler-status-http".to_owned())
                .spawn(move || run_status_server(listener, stop_flag, metrics_ref))
                .expect("spawn autoscaler-status-http thread")
        });

        let spot_notice_thread = spot_listener.map(|listener| {
            let stop_flag = Arc::clone(&stop);
            let metrics_ref = Arc::clone(&metrics);
            let spot_ref = Arc::clone(&spot_state);
            let clock_ref = Arc::clone(&clock);
            thread::Builder::new()
                .name("autoscaler-spot-http".to_owned())
                .spawn(move || {
                    run_spot_notice_server(listener, stop_flag, metrics_ref, spot_ref, clock_ref)
                })
                .expect("spawn autoscaler-spot-http thread")
        });

        let function_thread =
            function_loop_setup.map(|(api_client, queue_poller, shadow, interval, max_rounds)| {
                let stop_flag = Arc::clone(&stop);
                let metrics_ref = Arc::clone(&metrics);
                let clock_ref = Arc::clone(&clock);
                thread::Builder::new()
                    .name("autoscaler-function-loop".to_owned())
                    .spawn(move || {
                        run_function_loop(
                            api_client,
                            queue_poller,
                            shadow,
                            interval,
                            max_rounds,
                            clock_ref,
                            stop_flag,
                            metrics_ref,
                        )
                    })
                    .expect("spawn autoscaler-function-loop thread")
            });

        let tick_thread = {
            let stop_flag = Arc::clone(&stop);
            let metrics_ref = Arc::clone(&metrics);
            let spot_ref = Arc::clone(&spot_state);
            let clock_ref = Arc::clone(&clock);
            thread::Builder::new()
                .name("autoscaler-tick-loop".to_owned())
                .spawn(move || {
                    run_tick_loop(
                        config,
                        built,
                        membership_client,
                        clock_ref,
                        stop_flag,
                        metrics_ref,
                        spot_ref,
                    )
                })
                .expect("spawn autoscaler-tick-loop thread")
        };

        Ok(Self {
            stop,
            metrics,
            status_addr,
            spot_notice_addr,
            tick_thread: Some(tick_thread),
            function_thread,
            status_thread,
            spot_notice_thread,
        })
    }

    /// Bound address of the `--status-listen` HTTP server, if enabled.
    pub fn status_addr(&self) -> Option<SocketAddr> {
        self.status_addr
    }

    /// Bound address of the `--spot-notice-listen` HTTP server, if enabled.
    pub fn spot_notice_addr(&self) -> Option<SocketAddr> {
        self.spot_notice_addr
    }

    /// Current observability counter snapshot.
    pub fn snapshot(&self) -> DaemonStatusSnapshot {
        self.metrics.snapshot()
    }

    /// Signal the daemon to shut down gracefully.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Wait for the main tick loop and optional function loop to finish (either via
    /// `--max-ticks`, `/v1/shutdown`, `shutdown()`, or OS signal), then stop and join HTTP
    /// server threads and return the final [`DaemonStatusSnapshot`].
    pub fn join(mut self) -> Result<DaemonStatusSnapshot, AutoscalerError> {
        if let Some(handle) = self.tick_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.function_thread.take() {
            let _ = handle.join();
        }
        // Once the main loops exit (e.g. --max-ticks reached), stop HTTP listeners too.
        self.stop.store(true, Ordering::Release);
        self.join_http_threads();
        Ok(self.metrics.snapshot())
    }

    fn join_http_threads(&mut self) {
        if let Some(handle) = self.status_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.spot_notice_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AutoscalerDaemonHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.tick_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.function_thread.take() {
            let _ = handle.join();
        }
        self.join_http_threads();
    }
}

fn read_api_key_file(path: &Path) -> Result<String, AutoscalerError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        AutoscalerError::InvalidInput(format!(
            "cannot read --api-key-file `{}`: {err}",
            path.display()
        ))
    })?;
    let key = raw.trim();
    if key.is_empty()
        || key.contains(char::is_whitespace)
        || key.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(AutoscalerError::InvalidInput(
            "--api-key-file must hold one key without whitespace".to_owned(),
        ));
    }
    Ok(key.to_owned())
}

#[allow(clippy::too_many_arguments)]
fn run_function_loop(
    mut api_client: HttpFunctionApiClient,
    mut queue_poller: QueueSignalPoller,
    shadow: bool,
    interval: Duration,
    max_rounds: Option<u64>,
    clock: Arc<dyn Clock>,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
) {
    let mut actuator = FunctionPoolActuator::new(shadow);
    let mut round_count: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let now_unix_ms = clock.now_unix_ms();
        let mut fleet = FleetSignals::new(now_unix_ms);
        let _ = actuator.run_round(
            &mut api_client,
            &mut queue_poller,
            now,
            now_unix_ms,
            &mut fleet,
            || stop.load(Ordering::Acquire),
        );
        metrics.set_function_pools(actuator.status_snapshot());

        round_count = round_count.saturating_add(1);
        if let Some(limit) = max_rounds
            && round_count >= limit
        {
            break;
        }

        sleep_interruptible(interval, &stop);
    }
}

fn run_tick_loop(
    config: AutoscalerCliConfig,
    mut built: BuiltDrivers,
    membership_client: Option<MembershipAutoscalerClient>,
    clock: Arc<dyn Clock>,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
    spot_state: Arc<Mutex<SpotNoticeState>>,
) {
    let mut core = AutoscalerCore::new(
        built.fleet_driver,
        Arc::clone(&clock),
        AutoscalerCoreConfig::default(),
    );

    let reconciler = CloudReconciler::new(ReconcileConfig {
        terminate_orphans: !config.shadow,
        ..ReconcileConfig::default()
    });

    let mut shadow_runner = ShadowPolicyRunner::new(Box::new(TargetBandScalePolicy::default()))
        .with_candidate(
            "shadow-candidate",
            Box::new(TargetBandScalePolicy::default()),
        );

    let mut legacy_host = built
        .legacy_driver
        .take()
        .map(|drv| AutoscalerHost::new(TargetBandScalePolicy::default(), BoxedLegacyDriver(drv)));

    let tick_interval = Duration::from_millis(config.tick_interval_ms);
    let reconcile_interval = Duration::from_millis(config.reconcile_interval_ms);
    let mut last_reconcile: Option<Instant> = None;
    let mut tick_count: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let now_unix_ms = clock.now_unix_ms();

        // 1. Poll C0 membership if configured (never panic if temporarily unreachable).
        let mut membership_views: Vec<MembershipWorkerView> = Vec::new();
        let mut membership_tracked: Option<usize> = None;
        let mut membership_draining: Option<usize> = None;
        if let Some(ref client) = membership_client
            && let Ok(workers) = client.list_workers()
        {
            let draining = workers.iter().filter(|w| w.status.is_draining()).count();
            membership_tracked = Some(workers.len());
            membership_draining = Some(draining);
            for rec in &workers {
                membership_views.push(MembershipWorkerView::from_worker_record(
                    rec,
                    CloudInstanceId::new(format!("worker-{}", rec.worker_id)),
                    now_unix_ms,
                ));
            }
        }

        // 2. Drain any spot interruption notices ingested via the webhook into AutoscalerCore.
        {
            let mut guard = spot_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while let Some(drain) = guard.pending_drains.pop_front() {
                let _ =
                    core.on_spot_interruption_notice(&drain.instance_id, drain.deadline_unix_ms);
            }
        }

        let lease = LeaseToken {
            owner_id: format!("autoscaler-daemon-{}", std::process::id()),
            region: config.region.clone(),
            fencing_token: 1,
            expires_at_unix_ms: now_unix_ms.saturating_add(60_000),
        };

        // 3. Periodic cloud reconciliation.
        let due_for_reconcile = match last_reconcile {
            None => true,
            Some(prev) => prev.elapsed() >= reconcile_interval,
        };
        if due_for_reconcile {
            if config.shadow {
                // Dry-run reconciliation: read-only plan, zero cloud mutations.
                if let Some(ref host) = legacy_host
                    && let Ok(instances) = host.driver().list_instances()
                {
                    let _ = reconciler.plan(&instances, &membership_views, now_unix_ms);
                } else {
                    let _ = core.driver().list_instances();
                }
            } else {
                let _ = core.reconcile_startup(&lease);
                if let Some(ref host) = legacy_host {
                    let _ = reconciler.reconcile_and_apply(
                        host.driver(),
                        &membership_views,
                        now_unix_ms,
                    );
                }
            }
            metrics.reconcile_runs.fetch_add(1, Ordering::AcqRel);
            last_reconcile = Some(Instant::now());
        }

        // 4. Scaling evaluation (shadow dry-run vs live step).
        let signals = FleetSignals::new(now_unix_ms);
        if config.shadow {
            let _ = shadow_runner.evaluate_tick(&signals);
            let total_divergences: u64 = shadow_runner
                .summaries()
                .iter()
                .map(|s| s.divergence_ticks)
                .sum();
            metrics
                .shadow_divergences
                .store(total_divergences, Ordering::Release);
        } else {
            let demand = FleetDemandSnapshot::default();
            let _ = core.step(&lease, &demand);
            if let Some(ref mut host) = legacy_host {
                let _ = host.reconcile_fleet(signals, &BTreeMap::new(), &BTreeMap::new());
            }
        }

        // 5. Publish live observability counters.
        tick_count = tick_count.saturating_add(1);
        metrics.ticks.store(tick_count, Ordering::Release);
        metrics
            .last_tick_unix_ms
            .store(now_unix_ms, Ordering::Release);

        let core_workers = core.workers().len();
        let core_draining = core
            .workers()
            .values()
            .filter(|w| matches!(w.lifecycle, WorkerLifecycleState::Draining { .. }))
            .count();

        metrics.tracked_workers.store(
            membership_tracked.unwrap_or(core_workers),
            Ordering::Release,
        );
        metrics.active_drains.store(
            membership_draining.unwrap_or(core_draining),
            Ordering::Release,
        );

        if let Some(limit) = config.max_ticks
            && tick_count >= limit
        {
            break;
        }

        sleep_interruptible(tick_interval, &stop);
    }
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(TICK_SLEEP_SLICE));
    }
}

struct BoxedLegacyDriver(Box<dyn LegacyCloudDriver>);

impl LegacyCloudDriver for BoxedLegacyDriver {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn launch_instances(
        &self,
        spec: &crate::signals::ShapeClassSpec,
        count: u32,
        locality_hint: Option<&crate::signals::Locality>,
    ) -> Result<Vec<crate::cloud::CloudInstance>, AutoscalerError> {
        self.0.launch_instances(spec, count, locality_hint)
    }

    fn terminate_instances(
        &self,
        ids: &[CloudInstanceId],
    ) -> Result<Vec<CloudInstanceId>, AutoscalerError> {
        self.0.terminate_instances(ids)
    }

    fn list_instances(&self) -> Result<Vec<crate::cloud::CloudInstance>, AutoscalerError> {
        self.0.list_instances()
    }

    fn confirm_terminated(
        &self,
        id: &CloudInstanceId,
    ) -> Result<crate::cloud::TerminationConfirmation, AutoscalerError> {
        self.0.confirm_terminated(id)
    }

    fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
        self.0.poll_events()
    }
}

// ============================================================================
// Atomic Address File Publication
// ============================================================================

fn write_addr_file_atomic(path: &Path, addr: SocketAddr) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("addr");
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path)?;
        writeln!(f, "{addr}")?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path)
}

// ============================================================================
// Pure-std HTTP/1.1 Server Helpers
// ============================================================================

struct HttpRequestParsed {
    method: String,
    path: String,
    body: Vec<u8>,
}

enum HttpParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequestParsed, HttpParseError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Err(HttpParseError::BadRequest("unexpected EOF")),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
                    break pos;
                }
                if buf.len() > MAX_HTTP_HEADER_BYTES {
                    return Err(HttpParseError::BadRequest("headers too large"));
                }
            }
            Err(_) => return Err(HttpParseError::BadRequest("read failed")),
        }
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpParseError::BadRequest("non-utf8 headers"))?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or(HttpParseError::BadRequest("missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(HttpParseError::BadRequest("missing method"))?
        .to_owned();
    let raw_target = parts
        .next()
        .ok_or(HttpParseError::BadRequest("missing path"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = val
                .trim()
                .parse::<usize>()
                .map_err(|_| HttpParseError::BadRequest("invalid content-length"))?;
        }
    }

    if content_length > MAX_HTTP_BODY_BYTES {
        return Err(HttpParseError::PayloadTooLarge);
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
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => return Err(HttpParseError::BadRequest("truncated body")),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => return Err(HttpParseError::BadRequest("body read failed")),
        }
    }

    Ok(HttpRequestParsed { method, path, body })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn write_json_response(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

fn drain_before_close(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut scratch = [0u8; 4096];
    let mut drained = 0usize;
    while drained < 256 * 1024 {
        match stream.read(&mut scratch) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

// ============================================================================
// Status & Control HTTP Server (`--status-listen`)
// ============================================================================

fn run_status_server(listener: TcpListener, stop: Arc<AtomicBool>, metrics: Arc<DaemonMetrics>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));
                handle_status_connection(&mut stream, &stop, &metrics);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

fn handle_status_connection(stream: &mut TcpStream, stop: &AtomicBool, metrics: &DaemonMetrics) {
    let req = match read_http_request(stream) {
        Ok(r) => r,
        Err(HttpParseError::PayloadTooLarge) => {
            write_json_response(
                stream,
                413,
                "Payload Too Large",
                "{\"error\":\"payload_too_large\"}",
            );
            drain_before_close(stream);
            return;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            let body = format!("{{\"error\":{}}}", json_quote(msg));
            write_json_response(stream, 400, "Bad Request", &body);
            return;
        }
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => {
            let body = metrics.snapshot().to_healthz_json();
            write_json_response(stream, 200, "OK", &body);
        }
        ("GET", "/status") => {
            let body = metrics.snapshot().to_status_json();
            write_json_response(stream, 200, "OK", &body);
        }
        ("POST", "/v1/shutdown") => {
            stop.store(true, Ordering::Release);
            write_json_response(stream, 200, "OK", "{\"status\":\"shutting_down\"}");
        }
        (_, "/healthz" | "/status" | "/v1/shutdown") => {
            write_json_response(
                stream,
                405,
                "Method Not Allowed",
                "{\"error\":\"method_not_allowed\"}",
            );
        }
        _ => {
            write_json_response(stream, 404, "Not Found", "{\"error\":\"not_found\"}");
        }
    }
}

// ============================================================================
// Multi-Cloud Spot-Notice Webhook Server (`--spot-notice-listen`)
// ============================================================================

fn run_spot_notice_server(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
    spot_state: Arc<Mutex<SpotNoticeState>>,
    clock: Arc<dyn Clock>,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));
                handle_spot_notice_connection(&mut stream, &metrics, &spot_state, &*clock);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

fn handle_spot_notice_connection(
    stream: &mut TcpStream,
    metrics: &DaemonMetrics,
    spot_state: &Mutex<SpotNoticeState>,
    clock: &dyn Clock,
) {
    let req = match read_http_request(stream) {
        Ok(r) => r,
        Err(HttpParseError::PayloadTooLarge) => {
            write_json_response(
                stream,
                413,
                "Payload Too Large",
                "{\"error\":\"payload_too_large\"}",
            );
            drain_before_close(stream);
            return;
        }
        Err(HttpParseError::BadRequest(msg)) => {
            let body = format!("{{\"error\":{}}}", json_quote(msg));
            write_json_response(stream, 400, "Bad Request", &body);
            return;
        }
    };

    let is_notice_path = matches!(
        req.path.as_str(),
        "/v1/notices" | "/v1/notices/aws" | "/v1/notices/gcp" | "/v1/notices/azure"
    );
    if !is_notice_path {
        write_json_response(stream, 404, "Not Found", "{\"error\":\"not_found\"}");
        return;
    }
    if req.method != "POST" {
        write_json_response(
            stream,
            405,
            "Method Not Allowed",
            "{\"error\":\"method_not_allowed\"}",
        );
        return;
    }

    let Ok(body_str) = std::str::from_utf8(&req.body) else {
        write_json_response(
            stream,
            400,
            "Bad Request",
            "{\"error\":\"invalid_utf8_body\"}",
        );
        return;
    };

    let now_ms = clock.now_unix_ms();
    let parsed = match req.path.as_str() {
        "/v1/notices/aws" => parse_aws_notice_payload(body_str, now_ms),
        "/v1/notices/gcp" => parse_gcp_notice_payload(body_str, now_ms),
        "/v1/notices/azure" => parse_azure_notice_payload(body_str, now_ms),
        "/v1/notices" => parse_auto_notice_payload(body_str, now_ms),
        _ => Err("unknown path"),
    };

    match parsed {
        Ok(events) => {
            let count = events.len();
            if count > 0 {
                let mut guard = spot_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for event in &events {
                    guard.ingest_event(event);
                }
                metrics
                    .spot_notices_ingested
                    .fetch_add(count as u64, Ordering::AcqRel);
            }
            let body = format!("{{\"accepted\":{count}}}");
            write_json_response(stream, 202, "Accepted", &body);
        }
        Err(msg) => {
            let body = format!("{{\"error\":{}}}", json_quote(msg));
            write_json_response(stream, 400, "Bad Request", &body);
        }
    }
}

fn parse_aws_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    parse_eventbridge_event(body, now_ms)
        .map(|ev| vec![ev])
        .map_err(|_| "invalid AWS EventBridge payload")
}

fn parse_gcp_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    let trimmed = body.trim();
    if let Some(notice) = parse_gcp_preempted_metadata(trimmed, now_ms, 0) {
        return Ok(vec![CloudEvent::ReclaimNotice(notice)]);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Ok(Vec::new());
    }
    let doc = parse_json(trimmed).map_err(|_| "invalid GCP preempted metadata payload")?;
    parse_gcp_json_object(&doc, now_ms)
}

fn parse_gcp_json_object(doc: &JsonValue, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    let preempted_val = doc
        .get("preempted")
        .ok_or("missing `preempted` field in GCP metadata JSON")?;
    let is_preempted = match preempted_val {
        JsonValue::Bool(b) => *b,
        JsonValue::String(s) if s.trim().eq_ignore_ascii_case("true") => true,
        JsonValue::String(s) if s.trim().eq_ignore_ascii_case("false") => false,
        _ => return Err("invalid `preempted` value in GCP metadata JSON"),
    };
    if !is_preempted {
        return Ok(Vec::new());
    }
    let window_ms = doc
        .get("notice_window_ms")
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let mut notice: ReclaimNotice = parse_gcp_preempted_metadata("TRUE", now_ms, window_ms)
        .ok_or("failed to build GCP reclaim notice")?;
    if let Some(inst) = doc.get_str("instance_id").filter(|s| !s.trim().is_empty()) {
        notice.instance_id = CloudInstanceId::new(inst.trim());
    }
    Ok(vec![CloudEvent::ReclaimNotice(notice)])
}

fn parse_azure_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    let doc = parse_json(body.trim()).map_err(|_| "invalid Azure Scheduled Events JSON")?;
    if doc.get("Events").and_then(JsonValue::as_array).is_none() {
        return Err("missing `Events` array in Azure Scheduled Events JSON");
    }
    let notices = parse_azure_scheduled_events(body, now_ms);
    Ok(notices.into_iter().map(CloudEvent::ReclaimNotice).collect())
}

fn parse_auto_notice_payload(body: &str, now_ms: u64) -> Result<Vec<CloudEvent>, &'static str> {
    if let Ok(events) = parse_aws_notice_payload(body, now_ms) {
        return Ok(events);
    }
    if let Some(notice) = parse_gcp_preempted_metadata(body.trim(), now_ms, 0) {
        return Ok(vec![CloudEvent::ReclaimNotice(notice)]);
    }
    let doc = parse_json(body.trim()).map_err(|_| "invalid spot notice payload")?;
    if doc.get("Events").and_then(JsonValue::as_array).is_some() {
        let notices = parse_azure_scheduled_events(body, now_ms);
        return Ok(notices.into_iter().map(CloudEvent::ReclaimNotice).collect());
    }
    if doc.get("preempted").is_some() {
        return parse_gcp_json_object(&doc, now_ms);
    }
    Err("unrecognized spot notice payload")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct StallingStatusApi {
        addr: SocketAddr,
        status_calls: Arc<AtomicUsize>,
        release_first: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl StallingStatusApi {
        fn start(pool_count: usize) -> (Self, mpsc::Receiver<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling api");
            let addr = listener.local_addr().unwrap();
            let status_calls = Arc::new(AtomicUsize::new(0));
            let release_first = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let (first_status_tx, first_status_rx) = mpsc::channel();

            let mut entries = Vec::with_capacity(pool_count);
            for i in 0..pool_count {
                let qid = 5_000 + i as u64;
                entries.push(format!(
                    r#"{{"name":"fn-{i}","tenant_id":1,"revision":1,"current":true,"spec_digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","queue_object_id":{qid},"shape_class":1,"cpu_millis":1000,"memory_mib":512,"tier":"spot","runtime":"rvisor","target_concurrency":1,"max_concurrency":2,"min_replicas":0,"max_replicas":4,"buffer_replicas":0,"scaleup_window_ms":0,"scaledown_window_ms":0,"stale_after_ms":30000,"created_at_unix_ms":1700000000000,"updated_at_unix_ms":1700000000000}}"#
                ));
            }
            let list_body = format!("{{\"functions\":[{}]}}", entries.join(","));

            let calls_c = Arc::clone(&status_calls);
            let release_c = Arc::clone(&release_first);
            let stop_c = Arc::clone(&stop);

            let handle = thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    if stop_c.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let Ok(req) = read_http_request(&mut stream) else {
                        continue;
                    };
                    if req.method == "GET" && req.path == "/v1/internal/functions" {
                        write_json_response(&mut stream, 200, "OK", &list_body);
                    } else if req.method == "GET" && req.path.ends_with("/status") {
                        let prev = calls_c.fetch_add(1, Ordering::AcqRel);
                        if prev == 0 {
                            let _ = first_status_tx.send(());
                        }
                        // Hold the connection open without writing. The first call ends when the
                        // test releases it; any later call ends only at the client's timeout.
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
                        let mut scratch = [0u8; 64];
                        while !stop_c.load(Ordering::Acquire)
                            && !(prev == 0 && release_c.load(Ordering::Acquire))
                        {
                            match stream.read(&mut scratch) {
                                Ok(0) => break,
                                Ok(_) => {}
                                Err(err)
                                    if matches!(
                                        err.kind(),
                                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                    } else {
                        write_json_response(
                            &mut stream,
                            404,
                            "Not Found",
                            r#"{"error":"not_found"}"#,
                        );
                    }
                }
            });

            (
                Self {
                    addr,
                    status_calls,
                    release_first,
                    stop,
                    handle: Some(handle),
                },
                first_status_rx,
            )
        }

        fn status_calls(&self) -> usize {
            self.status_calls.load(Ordering::Acquire)
        }

        fn release_first_status(&self) {
            self.release_first.store(true, Ordering::Release);
        }
    }

    impl Drop for StallingStatusApi {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn daemon_shutdown_aborts_function_round_before_remaining_pools() {
        let pool_count = 10;
        let per_call_timeout = Duration::from_secs(2);
        // The first status call is held until the stop flag is set and then released, so no
        // timeout is involved when the round stops between pools. Without that check every
        // remaining pool's call would run to `per_call_timeout`.
        let shutdown_bound = per_call_timeout;

        let (api, first_status_rx) = StallingStatusApi::start(pool_count);
        let cfg = AutoscalerCliConfig {
            driver: DriverKind::Static,
            tick_interval_ms: 25,
            reconcile_interval_ms: 100,
            api_addr: Some(api.addr),
            data_addr: Some("127.0.0.1:1".to_owned()),
            function_interval_ms: 25,
            ..AutoscalerCliConfig::default()
        };

        let stop = Arc::new(AtomicBool::new(false));
        let handle = AutoscalerDaemonHandle::start_inner(cfg, stop, Some(per_call_timeout))
            .expect("start daemon with short function API timeout");

        first_status_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("function loop did not issue initial status request");

        let shutdown_started = Instant::now();
        handle.shutdown();
        api.release_first_status();
        let _ = handle.join().expect("daemon join");
        let elapsed = shutdown_started.elapsed();

        assert!(
            elapsed < shutdown_bound,
            "shutdown took {elapsed:?}, expected < {shutdown_bound:?}"
        );
        assert_eq!(
            api.status_calls(),
            1,
            "expected no further pool status calls after shutdown"
        );
    }
}
