//! Worker daemon configuration types and builders.

use std::env;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use crate::bucket_mounts::BucketCredentialResolver;
use crate::drain_control::DrainControl;
use crate::gpu_broker::GpuBrokerManager;
use crate::hooks::{GpuScrubAdapter, JobLifecycleHook, SnapshotCommittedHook, SpecValidatorHook};
use crate::net::NetConfig;

struct CustomHookDebug;

impl fmt::Debug for CustomHookDebug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<custom>")
    }
}

fn opt_arc_ptr_eq<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            std::ptr::addr_eq(Arc::as_ptr(x) as *const (), Arc::as_ptr(y) as *const ())
        }
        _ => false,
    }
}

fn vec_arc_ptr_eq<T: ?Sized>(a: &[Arc<T>], b: &[Arc<T>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            std::ptr::addr_eq(Arc::as_ptr(x) as *const (), Arc::as_ptr(y) as *const ())
        })
}

/// How this worker runs `JobRuntime::Vivid` jobs (`--vivid-monitor-bin`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VividConfig {
    /// The per-job monitor binary (`rvisor-vivid-monitor`).
    pub monitor_bin: PathBuf,
    /// Arguments handed to every monitor after the worker's own (`--vivid-monitor-arg`).
    pub monitor_args: Vec<String>,
    pub cache_dir: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
    pub upper_mib: u64,
}

/// mTLS 1.3 X.509-SVID configuration parsed from `--tls-*` CLI flags or `worker.toml` `[svid]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerTlsConfig {
    /// Path to PEM-encoded leaf (+ intermediate) X.509-SVID certificate chain.
    pub cert_path: PathBuf,
    /// Path to PEM-encoded PKCS#8 Ed25519 private key matching `cert_path`.
    pub key_path: PathBuf,
    /// Path to PEM-encoded SPIFFE trust-anchor bundle.
    pub trust_bundle_path: PathBuf,
    /// Expected SPIFFE trust domain (e.g. `"rvisor.internal"`).
    pub trust_domain: String,
    /// Expected SPIFFE region for this worker and mesh peers (e.g. `"us-west"`).
    pub region: String,
    /// Optional mTLS HTTPS renewal endpoint (`POST /v1/renew`) from `[svid].renew_url`
    /// or `--svid-renew-url`.
    pub renew_url: Option<String>,
}

impl WorkerTlsConfig {
    /// Sets the background mTLS SVID renewal endpoint URL (`--svid-renew-url` / `[svid].renew_url`).
    pub fn with_renew_url(mut self, url: impl Into<String>) -> Self {
        self.renew_url = Some(url.into());
        self
    }
}

/// Validated runtime configuration for the `worker` personality.
#[derive(Clone)]
pub struct WorkerConfig {
    pub control_plane: String,
    pub listen: String,
    pub blob_dir: PathBuf,
    pub journal_dir: PathBuf,
    pub warden_bin: Option<PathBuf>,
    pub identity: Option<String>,
    pub reclaimable: bool,
    pub reclaim_notice_ms: u32,
    pub addr_file: Option<PathBuf>,
    pub region_id: u16,
    pub az_id: u16,
    pub vpc_id: u32,
    pub imds_endpoint: Option<String>,
    pub imds_poll_interval_ms: u64,
    pub warden_pool_size: usize,
    pub exposure_reserve_ms: Option<u64>,
    pub initial_drain_rate_bps: Option<u64>,
    pub pass_interval_ms: u64,
    /// Forward warden (guest console) stdout to the worker's stdout instead of discarding it.
    pub inherit_warden_stdout: bool,
    /// File holding the key shared with the API that signs console requests to `--listen`
    /// (`rvisor_protocol::peer_auth`). Without one, console requests are served to loopback
    /// peers only.
    pub peer_key_file: Option<PathBuf>,
    /// Optional writable cgroup v2 root directory (`--cgroup-root`). When `Some`,
    /// `worker::run` validates it at startup and installs a [`crate::CgroupV2Hook`].
    /// When `None`, `worker::run` auto-detects a delegated cgroup v2 subtree if
    /// available, or logs a startup notice and runs without cgroup limits.
    pub cgroup_root: Option<PathBuf>,
    /// Optional worker-only pager admin Unix socket (`--pager-admin-sock`). When `Some`,
    /// `worker::run` installs a [`crate::PagerLifecycleHook`] registering each
    /// `JobRuntime::Warden` sandbox (with `SO_PEERCRED` UID/PID) before guest start and
    /// unregistering it on `on_exit_committed`.
    pub pager_admin_sock: Option<PathBuf>,
    /// Optional pager sandbox Unix socket (`--pager-socket`). When `Some`,
    /// `rvisor-worker` passes `--pager-socket <path>` to every spawned
    /// `JobRuntime::Warden` warden (including pre-started pool wardens).
    pub pager_sock: Option<PathBuf>,
    /// Optional host Unix socket (`--data-socket <path>`) forwarded into each
    /// `JobRuntime::Warden` sandbox's `/run/rvisor/data` with per-tenant
    /// `--data-namespace`. Mutually exclusive with `data_worker_socket`.
    pub data_socket: Option<PathBuf>,
    /// Optional local `WorkerDataDaemon` / `rvisor-worker --personality data` relay
    /// socket (`--data-worker-socket <path>`) wired into each `JobRuntime::Warden`
    /// sandbox's `/run/rvisor/data` over `rvisor-ring` shared memory with per-tenant
    /// `--data-namespace`. Mutually exclusive with `data_socket`.
    pub data_worker_socket: Option<PathBuf>,
    /// Optional prefix for per-tenant `--data-namespace` (`--data-namespace-prefix`).
    /// Defaults to `"tenant"`, producing `"{prefix}-{tenant_id}"` (e.g. `"tenant-42"`).
    pub data_namespace_prefix: Option<String>,
    pub gpu_scrub_command: Option<PathBuf>,
    pub gpu_scrub_timeout_ms: u64,
    /// Optional parent cgroup v2 directory for confined `gpuio` brokers
    /// (`--gpu-broker-cgroup-parent`). When set together with non-root
    /// `gpu_broker_uid` / `gpu_broker_gid`, `worker::run` constructs a
    /// [`GpuBrokerManager`] and reconciles orphaned brokers at startup.
    pub gpu_broker_cgroup_parent: Option<PathBuf>,
    /// Optional non-root UID for confined `gpuio` broker processes (`--gpu-broker-uid`).
    pub gpu_broker_uid: Option<u32>,
    /// Optional non-root GID for confined `gpuio` broker processes (`--gpu-broker-gid`).
    pub gpu_broker_gid: Option<u32>,
    /// Optional host-matching NVIDIA userspace driver layer directory
    /// (`--nvidia-driver-layer`) propagated to `rvisor-warden`.
    pub nvidia_driver_layer: Option<PathBuf>,
    /// `--net`: sandboxes get an `eth0` on the worker's switch.
    pub net: Option<NetConfig>,
    /// `--vivid-monitor-bin`: this worker starts a monitor for each `JobRuntime::Vivid` job.
    /// Without it such a job is refused.
    pub vivid: Option<VividConfig>,
    /// Optional mTLS 1.3 X.509-SVID configuration (`--tls-*`).
    pub tls: Option<WorkerTlsConfig>,
    /// Optional Unix domain socket path for side-by-side live worker handover
    /// (`--upgrade-handover-sock`).
    pub upgrade_handover_sock: Option<PathBuf>,
    /// Optional local admin Unix domain socket (`--drain-sock`, mode `0600`) for
    /// runtime graceful drain / uncordon commands.
    pub drain_sock: Option<PathBuf>,
    /// Optional switch-hosted egress proxy Unix-socket admin endpoint
    /// (`--egress-proxy-admin-socket <path>`) for Option B proxy-injected secrets.
    pub egress_proxy_admin_socket: Option<PathBuf>,
    /// Optional sandbox-visible gateway `ip:port` advertised in `HTTP_PROXY`/`HTTPS_PROXY`
    /// (`--egress-proxy-gateway-addr <ip:port>`). Requires `egress_proxy_admin_socket`.
    pub egress_proxy_gateway_addr: Option<SocketAddr>,
    /// Optional 32-byte hex sealing key file (`--secrets-seal-key-file <path>`) used to
    /// unseal `SpawnItem::sealed_secrets`.
    pub secrets_seal_key_file: Option<PathBuf>,
    /// Optional shared [`DrainControl`] state handle (overrides creating a fresh
    /// controller in `worker::run`, useful for programmatic embedding and tests).
    pub drain_control: Option<Arc<DrainControl>>,
    /// Optional admission-time spec validator invoked before reserving capacity
    /// or spawning a warden. When `None`, `worker::run` installs a read-only
    /// `ReadOnlyLocalDirSpecValidator` backed by `blob_dir` to refuse
    /// `ImageBuildSpec` (`RVBS`) via O(1) bounded header inspection.
    pub spec_validator: Option<Arc<dyn SpecValidatorHook>>,
    /// Optional off-loop callback invoked strictly when a snapshot commits with
    /// `SnapshotStatus::Committed`.
    pub snapshot_committed_hook: Option<Arc<dyn SnapshotCommittedHook>>,
    /// Composable per-job lifecycle hooks invoked after process spawn (before
    /// `StartColdBoot` / `StartFromManifest`) and on every job-ending path.
    pub job_lifecycle_hooks: Vec<Arc<dyn JobLifecycleHook>>,
    /// Optional injected [`GpuBrokerManager`] (overrides `--gpu-broker-*` flags,
    /// enabling deterministic testing without root/BPF).
    pub gpu_broker_manager: Option<Arc<GpuBrokerManager>>,
    /// Optional injected [`GpuScrubAdapter`] (overrides default/persisted scrub
    /// initialization in `worker::run`). Which of its slots are clean at start is the
    /// embedder's to decide: the worker neither clears its marks nor scrubs for it, so the
    /// rule that a slot is clean only once this run has scrubbed it holds for the adapter the
    /// worker opens itself and not for this one.
    pub gpu_scrub_adapter: Option<Arc<dyn GpuScrubAdapter>>,
    /// Optional out-of-guest credential resolver for `ColdBootOptions::bucket_mounts` (`#2898`).
    pub bucket_credential_resolver: Option<Arc<dyn BucketCredentialResolver>>,
}

impl fmt::Debug for WorkerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerConfig")
            .field("control_plane", &self.control_plane)
            .field("listen", &self.listen)
            .field("blob_dir", &self.blob_dir)
            .field("journal_dir", &self.journal_dir)
            .field("warden_bin", &self.warden_bin)
            .field("identity", &self.identity)
            .field("reclaimable", &self.reclaimable)
            .field("reclaim_notice_ms", &self.reclaim_notice_ms)
            .field("addr_file", &self.addr_file)
            .field("region_id", &self.region_id)
            .field("az_id", &self.az_id)
            .field("vpc_id", &self.vpc_id)
            .field("imds_endpoint", &self.imds_endpoint)
            .field("imds_poll_interval_ms", &self.imds_poll_interval_ms)
            .field("warden_pool_size", &self.warden_pool_size)
            .field("exposure_reserve_ms", &self.exposure_reserve_ms)
            .field("initial_drain_rate_bps", &self.initial_drain_rate_bps)
            .field("pass_interval_ms", &self.pass_interval_ms)
            .field("inherit_warden_stdout", &self.inherit_warden_stdout)
            .field("peer_key_file", &self.peer_key_file)
            .field("cgroup_root", &self.cgroup_root)
            .field("pager_admin_sock", &self.pager_admin_sock)
            .field("pager_sock", &self.pager_sock)
            .field("data_socket", &self.data_socket)
            .field("data_worker_socket", &self.data_worker_socket)
            .field("data_namespace_prefix", &self.data_namespace_prefix)
            .field("gpu_broker_cgroup_parent", &self.gpu_broker_cgroup_parent)
            .field("gpu_scrub_command", &self.gpu_scrub_command)
            .field("gpu_scrub_timeout_ms", &self.gpu_scrub_timeout_ms)
            .field("gpu_broker_uid", &self.gpu_broker_uid)
            .field("gpu_broker_gid", &self.gpu_broker_gid)
            .field("nvidia_driver_layer", &self.nvidia_driver_layer)
            .field("net", &self.net)
            .field("vivid", &self.vivid)
            .field("tls", &self.tls)
            .field("upgrade_handover_sock", &self.upgrade_handover_sock)
            .field("drain_sock", &self.drain_sock)
            .field("egress_proxy_admin_socket", &self.egress_proxy_admin_socket)
            .field("egress_proxy_gateway_addr", &self.egress_proxy_gateway_addr)
            .field("secrets_seal_key_file", &self.secrets_seal_key_file)
            .field("drain_control", &self.drain_control)
            .field(
                "spec_validator",
                &self.spec_validator.as_ref().map(|_| CustomHookDebug),
            )
            .field(
                "snapshot_committed_hook",
                &self
                    .snapshot_committed_hook
                    .as_ref()
                    .map(|_| CustomHookDebug),
            )
            .field("job_lifecycle_hooks", &self.job_lifecycle_hooks.len())
            .field(
                "gpu_broker_manager",
                &self.gpu_broker_manager.as_ref().map(|_| CustomHookDebug),
            )
            .field(
                "gpu_scrub_adapter",
                &self.gpu_scrub_adapter.as_ref().map(|_| CustomHookDebug),
            )
            .field(
                "bucket_credential_resolver",
                &self
                    .bucket_credential_resolver
                    .as_ref()
                    .map(|_| CustomHookDebug),
            )
            .finish()
    }
}

impl PartialEq for WorkerConfig {
    fn eq(&self, other: &Self) -> bool {
        self.control_plane == other.control_plane
            && self.listen == other.listen
            && self.blob_dir == other.blob_dir
            && self.journal_dir == other.journal_dir
            && self.warden_bin == other.warden_bin
            && self.identity == other.identity
            && self.reclaimable == other.reclaimable
            && self.reclaim_notice_ms == other.reclaim_notice_ms
            && self.addr_file == other.addr_file
            && self.region_id == other.region_id
            && self.az_id == other.az_id
            && self.vpc_id == other.vpc_id
            && self.imds_endpoint == other.imds_endpoint
            && self.imds_poll_interval_ms == other.imds_poll_interval_ms
            && self.warden_pool_size == other.warden_pool_size
            && self.exposure_reserve_ms == other.exposure_reserve_ms
            && self.initial_drain_rate_bps == other.initial_drain_rate_bps
            && self.pass_interval_ms == other.pass_interval_ms
            && self.inherit_warden_stdout == other.inherit_warden_stdout
            && self.peer_key_file == other.peer_key_file
            && self.cgroup_root == other.cgroup_root
            && self.pager_admin_sock == other.pager_admin_sock
            && self.pager_sock == other.pager_sock
            && self.data_socket == other.data_socket
            && self.data_worker_socket == other.data_worker_socket
            && self.data_namespace_prefix == other.data_namespace_prefix
            && self.gpu_broker_cgroup_parent == other.gpu_broker_cgroup_parent
            && self.gpu_scrub_command == other.gpu_scrub_command
            && self.gpu_scrub_timeout_ms == other.gpu_scrub_timeout_ms
            && self.gpu_broker_uid == other.gpu_broker_uid
            && self.gpu_broker_gid == other.gpu_broker_gid
            && self.nvidia_driver_layer == other.nvidia_driver_layer
            && self.net == other.net
            && self.vivid == other.vivid
            && self.tls == other.tls
            && self.upgrade_handover_sock == other.upgrade_handover_sock
            && self.drain_sock == other.drain_sock
            && self.egress_proxy_admin_socket == other.egress_proxy_admin_socket
            && self.egress_proxy_gateway_addr == other.egress_proxy_gateway_addr
            && self.secrets_seal_key_file == other.secrets_seal_key_file
            && opt_arc_ptr_eq(&self.drain_control, &other.drain_control)
            && opt_arc_ptr_eq(&self.spec_validator, &other.spec_validator)
            && opt_arc_ptr_eq(
                &self.snapshot_committed_hook,
                &other.snapshot_committed_hook,
            )
            && vec_arc_ptr_eq(&self.job_lifecycle_hooks, &other.job_lifecycle_hooks)
            && opt_arc_ptr_eq(&self.gpu_broker_manager, &other.gpu_broker_manager)
            && opt_arc_ptr_eq(&self.gpu_scrub_adapter, &other.gpu_scrub_adapter)
            && opt_arc_ptr_eq(
                &self.bucket_credential_resolver,
                &other.bucket_credential_resolver,
            )
    }
}

impl Eq for WorkerConfig {}

impl WorkerConfig {
    pub(crate) fn validate_gpu_broker(&self) -> Result<(), String> {
        if self.gpu_scrub_command.is_some()
            && self.gpu_broker_manager.is_none()
            && (self.gpu_broker_cgroup_parent.is_none()
                || !matches!(self.gpu_broker_uid, Some(1..))
                || self.gpu_broker_gid.is_none())
        {
            return Err("--gpu-scrub-command requires --gpu-broker-cgroup-parent, a non-root --gpu-broker-uid and --gpu-broker-gid, or an injected broker manager".into());
        }
        Ok(())
    }
    /// Attach an admission-time [`SpecValidatorHook`].
    pub fn with_spec_validator(mut self, validator: Arc<dyn SpecValidatorHook>) -> Self {
        self.spec_validator = Some(validator);
        self
    }

    /// Attach a [`SnapshotCommittedHook`] notified off the control-plane read loop
    /// whenever a snapshot commits cleanly.
    pub fn with_snapshot_committed_hook(mut self, hook: Arc<dyn SnapshotCommittedHook>) -> Self {
        self.snapshot_committed_hook = Some(hook);
        self
    }

    /// Configure the per-job cgroup v2 root directory (`--cgroup-root`).
    pub fn with_cgroup_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.cgroup_root = Some(root.into());
        self
    }

    /// Configure the worker-only pager admin Unix socket (`--pager-admin-sock`).
    pub fn with_pager_admin_sock(mut self, path: impl Into<PathBuf>) -> Self {
        self.pager_admin_sock = Some(path.into());
        self
    }

    /// Configure the pager sandbox Unix socket (`--pager-socket`).
    pub fn with_pager_sock(mut self, path: impl Into<PathBuf>) -> Self {
        self.pager_sock = Some(path.into());
        self
    }

    /// Configure the host `rvisor-infra-data` Unix socket (`--data-socket`).
    pub fn with_data_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.data_socket = Some(path.into());
        self
    }

    /// Configure the local `rvisor-worker --personality data` relay socket (`--data-worker-socket`).
    pub fn with_data_worker_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.data_worker_socket = Some(path.into());
        self
    }

    /// Configure the per-tenant `--data-namespace` prefix (`--data-namespace-prefix`).
    pub fn with_data_namespace_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.data_namespace_prefix = Some(prefix.into());
        self
    }

    /// Append a composable per-job [`JobLifecycleHook`] invoked after process spawn
    /// (before `StartColdBoot` / `StartFromManifest`) and on every job-ending path.
    pub fn with_job_lifecycle_hook(mut self, hook: Arc<dyn JobLifecycleHook>) -> Self {
        self.job_lifecycle_hooks.push(hook);
        self
    }

    /// Inject a custom [`GpuBrokerManager`] (used in tests without root/BPF).
    pub fn with_gpu_broker_manager(mut self, manager: Arc<GpuBrokerManager>) -> Self {
        self.gpu_broker_manager = Some(manager);
        self
    }

    /// Inject a custom [`GpuScrubAdapter`] (e.g. a pre-opened [`crate::PersistedGpuScrubAdapter`]).
    pub fn with_gpu_scrub_adapter(mut self, adapter: Arc<dyn GpuScrubAdapter>) -> Self {
        self.gpu_scrub_adapter = Some(adapter);
        self
    }

    /// Inject an out-of-guest [`BucketCredentialResolver`] for resolving `secret_name`
    /// references in `ColdBootOptions::bucket_mounts` before pager registration (`#2898`).
    pub fn with_bucket_credential_resolver(
        mut self,
        resolver: Arc<dyn BucketCredentialResolver>,
    ) -> Self {
        self.bucket_credential_resolver = Some(resolver);
        self
    }

    /// Configure mTLS 1.3 X.509-SVID mesh credentials (`--tls-*`).
    pub fn with_tls(mut self, tls: WorkerTlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Returns the configured background SVID renewal URL, if TLS and renewal are configured.
    pub fn svid_renew_url(&self) -> Option<&str> {
        self.tls.as_ref().and_then(|t| t.renew_url.as_deref())
    }

    /// Configure the live-upgrade handover Unix domain socket (`--upgrade-handover-sock`).
    pub fn with_upgrade_handover_sock(mut self, path: impl Into<PathBuf>) -> Self {
        self.upgrade_handover_sock = Some(path.into());
        self
    }

    /// Configure the local admin drain/uncordon Unix domain socket (`--drain-sock`).
    pub fn with_drain_sock(mut self, path: impl Into<PathBuf>) -> Self {
        self.drain_sock = Some(path.into());
        self
    }

    /// Configure the switch-hosted egress proxy admin Unix socket (`--egress-proxy-admin-socket`).
    pub fn with_egress_proxy_admin_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.egress_proxy_admin_socket = Some(path.into());
        self
    }

    /// Configure the sandbox-visible egress proxy gateway address (`--egress-proxy-gateway-addr`).
    pub fn with_egress_proxy_gateway_addr(mut self, addr: SocketAddr) -> Self {
        self.egress_proxy_gateway_addr = Some(addr);
        self
    }

    /// Configure the AEAD sealing key file for `SpawnItem::sealed_secrets`
    /// (`--secrets-seal-key-file`).
    pub fn with_secrets_seal_key_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.secrets_seal_key_file = Some(path.into());
        self
    }

    /// Inject a shared [`DrainControl`] handle for programmatic drain/uncordon control.
    pub fn with_drain_control(mut self, control: Arc<DrainControl>) -> Self {
        self.drain_control = Some(control);
        self
    }

    /// Resolve the `rvisor-warden` executable path, defaulting to a sibling binary
    /// next to the current executable.
    pub fn resolved_warden_bin(&self) -> PathBuf {
        if let Some(ref path) = self.warden_bin {
            return path.clone();
        }
        if let Ok(exe) = env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join("rvisor-warden");
            if sibling.is_file() {
                return sibling;
            }
            // During `cargo test`, test binaries live under `target/<profile>/deps`.
            if let Some(parent) = dir.parent() {
                let parent_sibling = parent.join("rvisor-warden");
                if parent_sibling.is_file() {
                    return parent_sibling;
                }
            }
            return sibling;
        }
        PathBuf::from("rvisor-warden")
    }
}
