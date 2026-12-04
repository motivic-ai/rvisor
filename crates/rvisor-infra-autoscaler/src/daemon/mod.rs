//! Production daemon runtime and CLI for `rvisor-infra-autoscaler`.
//!
//! Wires together:
//! - CLI configuration parsing and fail-closed validation ([`AutoscalerCliConfig`],
//!   [`parse_args_from`])
//! - Multi-cloud fleet driver selection (`static`, `sim`, `aws-fleet`, `gcp`, `azure`, `burst`)
//! - Periodic fleet reconciliation and scaling loop ([`AutoscalerCore`], [`ShadowPolicyRunner`])
//! - Regional blackout guard ([`RegionBlackoutScaler`], [`RegionBlackoutCloudGuard`])
//! - Spot-aware phased rollout controller ([`RolloutController`])
//! - Optional membership polling ([`MembershipAutoscalerClient`])
//! - Authenticated HTTP/1.1 or mTLS observability & control server (`GET /healthz`,
//!   `GET /status`, `POST /v1/shutdown`) with atomic `--addr-file` publication
//! - Authenticated HTTP/1.1 or mTLS spot-notice webhook server (`POST /v1/notices`,
//!   `/v1/notices/aws`, `/v1/notices/gcp`, `/v1/notices/azure`) feeding [`SpotNoticeHub`] and
//!   [`AutoscalerCore`] with atomic `--spot-notice-addr-file` publication
//! - RAII [`AutoscalerDaemonHandle`] for clean in-process and binary lifecycle management

mod cli;
mod drivers;
mod http_notices;
mod http_status;
mod loops;
mod metrics;
mod mtls;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_infra_membership::RegionStatusRecord;
use rvisor_protocol::Digest;

use self::drivers::build_fleet_driver;
use self::http_notices::{SpotNoticeState, run_spot_notice_server};
use self::http_status::run_status_server;
use self::loops::{rollout_summary_to_snapshot, run_function_loop, run_tick_loop};
use self::metrics::DaemonMetrics;
use self::mtls::{DaemonMtlsRuntime, EndpointAuthPolicy, build_mtls_runtime, read_token_file};
use crate::error::AutoscalerError;
use crate::fleet_cloud::{Clock, SystemClock};
use crate::function_actuator::HttpFunctionApiClient;
use crate::function_discovery::FunctionDiscoveryConfig;
use crate::membership_adapter::{MembershipAutoscalerClient, MembershipAutoscalerConfig};
use crate::pool_scaler::QueueSignalPoller;
use crate::region_blackout::{RegionBlackoutScaler, RegionScalerTransition, RegionScalingPolicy};
use crate::rollout::{EventClassification, RolloutConfig, RolloutController, WorkerEvent};

pub use self::cli::{
    AutoscalerCliConfig, CliAction, ControlAuthMode, DEFAULT_RECONCILE_INTERVAL_MS, DEFAULT_REGION,
    DEFAULT_TICK_INTERVAL_MS, DEFAULT_TLS_RELOAD_INTERVAL_SECS, DriverCliOptions, DriverKind,
    TlsCliConfig, parse_args_from, usage_text,
};
pub use self::http_status::MAX_HTTP_BODY_BYTES;
pub use self::metrics::{
    DaemonStatusSnapshot, RegionBlackoutStatusSnapshot, RolloutStatusSnapshot,
};

/// Atomic counter for unique temporary file names during atomic addr-file writes.
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Live handle to a running `rvisor-infra-autoscaler` daemon instance.
///
/// Dropping the handle triggers graceful shutdown and joins all background threads.
pub struct AutoscalerDaemonHandle {
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
    blackout_scaler: Arc<RwLock<RegionBlackoutScaler>>,
    rollout_controller: Arc<Mutex<Option<RolloutController>>>,
    default_rollout_max_unavailable: Option<u32>,
    status_addr: Option<SocketAddr>,
    spot_notice_addr: Option<SocketAddr>,
    _mtls_runtime: Option<DaemonMtlsRuntime>,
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

    pub(crate) fn start_inner(
        config: AutoscalerCliConfig,
        stop: Arc<AtomicBool>,
        fn_timeout_override: Option<Duration>,
    ) -> Result<Self, AutoscalerError> {
        config.validate()?;

        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let fleet_driver = build_fleet_driver(&config, Arc::clone(&clock))?;

        let mtls_runtime = config.tls.as_ref().map(build_mtls_runtime).transpose()?;
        let mtls_enabled = mtls_runtime.is_some();

        let control_token = config
            .control_token_file
            .as_deref()
            .map(|p| read_token_file(p, "--control-token-file"))
            .transpose()?
            .map(Arc::new);
        let notice_token = config
            .notice_token_file
            .as_deref()
            .map(|p| read_token_file(p, "--notice-token-file"))
            .transpose()?
            .map(Arc::new);

        let status_auth = EndpointAuthPolicy {
            mtls_enabled,
            bearer_token: control_token,
            allow_insecure_local_http: config.allow_insecure_local_http,
        };
        let notice_auth = EndpointAuthPolicy {
            mtls_enabled,
            bearer_token: notice_token,
            allow_insecure_local_http: config.allow_insecure_local_http,
        };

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
                .map(|p| read_token_file(p, "--api-key-file"))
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

        let mut blackout_policy = RegionScalingPolicy::default();
        if !config.spillover_regions.is_empty() {
            blackout_policy = blackout_policy
                .with_spillover_targets(config.region.clone(), config.spillover_regions.clone());
        }
        let blackout_scaler = Arc::new(RwLock::new(RegionBlackoutScaler::new(
            blackout_policy,
            Arc::clone(&clock),
        )));
        let rollout_controller: Arc<Mutex<Option<RolloutController>>> = Arc::new(Mutex::new(None));
        let default_rollout_max_unavailable = config.rollout_max_unavailable;

        let metrics = Arc::new(DaemonMetrics::new(&config));
        let spot_state = Arc::new(Mutex::new(SpotNoticeState::new()));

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

        let status_acceptor = mtls_runtime
            .as_ref()
            .map(|rt| Arc::clone(&rt.status_acceptor));
        let notice_acceptor = mtls_runtime
            .as_ref()
            .map(|rt| Arc::clone(&rt.notice_acceptor));

        let status_thread = status_listener.map(|listener| {
            let stop_flag = Arc::clone(&stop);
            let metrics_ref = Arc::clone(&metrics);
            thread::Builder::new()
                .name("autoscaler-status-http".to_owned())
                .spawn(move || {
                    run_status_server(
                        listener,
                        status_acceptor,
                        status_auth,
                        stop_flag,
                        metrics_ref,
                    )
                })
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
                    run_spot_notice_server(
                        listener,
                        notice_acceptor,
                        notice_auth,
                        stop_flag,
                        metrics_ref,
                        spot_ref,
                        clock_ref,
                    )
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
            let blackout_ref = Arc::clone(&blackout_scaler);
            let rollout_ref = Arc::clone(&rollout_controller);
            thread::Builder::new()
                .name("autoscaler-tick-loop".to_owned())
                .spawn(move || {
                    run_tick_loop(
                        config,
                        fleet_driver,
                        membership_client,
                        blackout_ref,
                        rollout_ref,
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
            blackout_scaler,
            rollout_controller,
            default_rollout_max_unavailable,
            status_addr,
            spot_notice_addr,
            _mtls_runtime: mtls_runtime,
            tick_thread: Some(tick_thread),
            function_thread,
            status_thread,
            spot_notice_thread,
        })
    }

    /// Bound address of the `--listen` / `--status-listen` HTTP server, if enabled.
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

    /// Apply a regional health status update directly to the daemon's [`RegionBlackoutScaler`].
    pub fn apply_region_status(&self, record: &RegionStatusRecord) -> RegionScalerTransition {
        let mut scaler = self
            .blackout_scaler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        scaler.apply_record(record)
    }

    /// Start or replace the active [`RolloutController`] managed by the daemon.
    pub fn start_rollout(
        &self,
        previous_build: Digest,
        target_build: Digest,
        mut config: RolloutConfig,
    ) -> Result<(), AutoscalerError> {
        if let Some(max_unavail) = self.default_rollout_max_unavailable {
            config.max_unavailable = max_unavail;
        }
        let controller = RolloutController::new(config, target_build, previous_build)?;
        let snap = rollout_summary_to_snapshot(&controller);
        let mut guard = self
            .rollout_controller
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(controller);
        self.metrics.set_rollout(snap);
        Ok(())
    }

    /// Feed a [`WorkerEvent`] into the daemon's active [`RolloutController`], if one is running.
    pub fn observe_rollout_event(&self, event: WorkerEvent) -> Option<EventClassification> {
        let mut guard = self
            .rollout_controller
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let controller = guard.as_mut()?;
        let classification = controller.observe_event(event);
        self.metrics
            .set_rollout(rollout_summary_to_snapshot(controller));
        Some(classification)
    }

    /// Signal the daemon to shut down gracefully.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Wait for the main tick loop and optional function loop to finish, then stop and join HTTP
    /// server threads and return the final [`DaemonStatusSnapshot`].
    pub fn join(mut self) -> Result<DaemonStatusSnapshot, AutoscalerError> {
        if let Some(handle) = self.tick_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.function_thread.take() {
            let _ = handle.join();
        }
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
