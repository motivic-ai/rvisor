#![forbid(unsafe_code)]

//! Single-bundle CLI parsing and personality dispatch for `rvisor-worker`.

use std::env;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::gpu_broker::GpuBrokerManager;
use crate::hooks::{GpuScrubAdapter, JobLifecycleHook, SnapshotCommittedHook, SpecValidatorHook};
use crate::net::{EgressUplinkMode, NetConfig};

/// Execution personalities bundled inside the single static `rvisor-worker` binary.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Personality {
    Worker,
    Pager,
    Switch,
    Gpuio,
    Data,
    Bare,
    ImageBuild,
}

impl Personality {
    /// Parse a `--personality` flag value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "worker" => Some(Self::Worker),
            "pager" => Some(Self::Pager),
            "switch" => Some(Self::Switch),
            "gpuio" => Some(Self::Gpuio),
            "data" => Some(Self::Data),
            "bare" => Some(Self::Bare),
            "image-build" => Some(Self::ImageBuild),
            _ => None,
        }
    }

    /// Infer the default personality from `argv[0]`'s file basename.
    pub fn from_argv0(arg0: &str) -> Self {
        let basename = Path::new(arg0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(arg0);
        match basename {
            "rvisor-worker-pager" | "pager" => Self::Pager,
            "rvisor-worker-switch" | "switch" => Self::Switch,
            "rvisor-warden-gpuio" | "gpuio" => Self::Gpuio,
            "rvisor-worker-data" | "data" => Self::Data,
            _ => Self::Worker,
        }
    }

    /// Canonical personality name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Pager => "pager",
            Self::Switch => "switch",
            Self::Gpuio => "gpuio",
            Self::Data => "data",
            Self::Bare => "bare",
            Self::ImageBuild => "image-build",
        }
    }

    /// Usage string printed on `--help`.
    pub const fn usage(self) -> &'static str {
        match self {
            Self::Worker => {
                "Usage: rvisor-worker [--personality <worker|pager|switch|gpuio|data|bare|image-build>] [OPTIONS]\n\n\
                 Per-machine worker bundle supervisor.\n\n\
                 Required options (worker personality):\n\
                   --control-plane <host:port>   Control-plane endpoint to join\n\
                   --listen <host:port>          Local TCP address to bind (supports 127.0.0.1:0)\n\
                   --blob-dir <dir>              Local content-addressed blob directory\n\
                   --journal-dir <dir>           Restart-surviving worker journal directory\n\n\
                 Optional options:\n\
                   --warden-bin <path>           Path to rvisor-warden binary (default: sibling rvisor-warden)\n\
                   --identity <name>             Worker identity reported on join (default: local hostname)\n\
                   --reclaimable                 Mark host as reclaimable (spot) capacity\n\
                   --reclaim-notice-ms <ms>      Reclaim warning budget in milliseconds (default: 0)\n\
                   --addr-file <path>            Write bound --listen address atomically to file\n\
                   --region-id <u16>             Region identifier reported in telemetry (default: 0)\n\
                   --az-id <u16>                 Availability-zone identifier reported in telemetry (default: 0)\n\
                   --vpc-id <u32>                VPC identifier reported in telemetry (default: 0)\n\
                   --imds-endpoint <url>         Optional IMDSv2 HTTP endpoint (e.g. http://169.254.169.254:80)\n\
                   --imds-poll-interval-ms <ms>  IMDSv2 poll interval in milliseconds (default: 5000)\n\
                   --warden-pool-size <n>        Pre-started idle warden pool size (default: 0)\n\
                   --exposure-reserve-ms <ms>    Safety reserve subtracted from reclaim notice budget\n\
                   --initial-drain-rate-bps <n>  Initial EWMA drain-rate seed in bytes/sec\n\
                   --pass-interval-ms <ms>       Optional background pass snapshot interval (0 = disabled)\n\
                   --inherit-warden-stdout       Forward guest console output to the worker's stdout\n\
                   --peer-key-file <path>        Key shared with the API that authenticates console requests\n\
                   --cgroup-root <path>          Writable cgroup v2 directory for per-job limits and kill\n\
                   --pager-admin-sock <path>     Worker-only pager admin Unix socket for job registration\n\
                   --data-socket <path>          Forward sandbox /run/rvisor/data to rvisor-infra-data Unix socket\n\
                   --data-worker-socket <path>   Connect sandbox /run/rvisor/data to local worker-data relay socket\n\
                   --data-namespace-prefix <str> Per-tenant --data-namespace prefix (default: tenant)\n\
                   --gpu-scrub-command <path>   Run <path> <card UUID> to scrub and health-check a whole card\n\
                   --gpu-scrub-timeout-ms <n>   Scrub command timeout in milliseconds (default: 60000)\n\
                   --gpu-every-job              This worker serves GPU jobs only, one card each, until SpawnItem carries the request\n\
                   --gpu-broker-cgroup-parent <dir> Parent cgroup v2 dir for confined gpuio brokers\n\
                   --gpu-broker-uid <uid>        Non-root UID for confined gpuio broker processes\n\
                   --gpu-broker-gid <gid>        Non-root GID for confined gpuio broker processes\n\
                   --nvidia-driver-layer <dir>   Host-matching NVIDIA userspace driver layer directory\n\
                   --vivid-monitor-bin <path>    Monitor binary for jobs of the vivid runtime (without it they are refused)\n\
                   --vivid-cache-dir <dir>       Directory of shared Vivid image lowers (requires --vivid-monitor-bin)\n\
                   --vivid-initrd <path>         Runtime cpio for Vivid image jobs (requires --vivid-monitor-bin)\n\
                   --vivid-upper-mib <n>         Private upper size in MiB (default 1024; requires --vivid-monitor-bin)\n\
                   --vivid-monitor-arg <arg>     Argument passed to every monitor (repeatable; requires --vivid-monitor-bin)\n\
                   --net                         Give every sandbox an eth0 on this worker's virtual switch\n\
                   --net-tenant <u64>            Tenant of sandboxes whose spawn names none (default: 0)\n\
                   --net-egress-block <ip:port:n> Egress port block for one sandbox (repeat for a pool)\n\
                   --net-tunnel-bind <ip:port>   UDP address for cross-host switch tunnel traffic (default: 127.0.0.1:0)\n\
                   --net-edge <ip:port>          Trusted regional edge tunnel address (repeatable, requires --net).\n\
                                                 On a reply cache miss, the worker attempts the first entry as given. Match the sender as the socket reports it\n\
                                                 ([::ffff:a.b.c.d]:port for IPv4 on dual-stack IPv6). With the wrong form, ingress is dropped or never arrives,\n\
                                                 and the reply may fail or arrive. Authenticated, decoded edge-ingress data from an unlisted sender is dropped\n\
                                                 and counted as unlisted. A bad MAC counts as an authentication failure from any sender. Unreceived datagrams count nowhere.\n\
                                                 Startup rejects missing or malformed entries, port 0, duplicates, and unspecified, multicast or limited broadcast\n\
                                                 (255.255.255.255) addresses, including IPv4-mapped forms. Subnet-directed broadcasts cannot be identified and are accepted.\n\
                                                 Link-local IPv6 requires a nonzero numeric zone. All other addresses require a zero or absent zone.\n\
                                                 The worker rejects its own tunnel address, including the equivalent IPv4-mapped or plain IPv4 form.\n\
                                                 When regional edges change, update the flags and restart every worker.\n\
                   --net-api <ip:port>           Control-plane API address for sandbox location and alias lookups (requires --net)\n\
                   --net-api-key-file <path>     Bearer token file for --net-api (requires --net-api)\n\
                   --egress-uplink <none|host>   Internet egress uplink mode (default: none; requires --net)\n\
                   --egress-uplink-allow <cidr>  CIDR permitted by host uplink (repeatable; requires --egress-uplink host)\n\
                   --egress-uplink-deny <cidr>   CIDR denied by host uplink (repeatable; requires --egress-uplink host)\n\
                   --tls-cert <pem>              PEM leaf (+ intermediate) X.509-SVID certificate chain\n\
                   --tls-key <pem>               PEM PKCS#8 Ed25519 private key matching --tls-cert\n\
                   --tls-trust-bundle <pem>      PEM SPIFFE trust-anchor bundle\n\
                   --tls-trust-domain <domain>   SPIFFE trust domain (e.g. rvisor.internal)\n\
                   --tls-region <region>         Expected SPIFFE region for this worker and mesh peers\n\
                   --upgrade-handover-sock <path> Unix domain socket path for side-by-side live worker handover\n\
                   -h, --help                    Print this help message and exit\n"
            }
            Self::Pager => {
                "Usage: rvisor-worker-pager [OPTIONS]\n\
                   or: rvisor-worker --personality pager [OPTIONS]\n\n\
                 Per-machine blob cache daemon and shared-volume call relay.\n\
                 Run with --help for full pager daemon options.\n"
            }
            Self::Switch => {
                "Usage: rvisor-worker-switch [OPTIONS]\n\
                   or: rvisor-worker --personality switch [OPTIONS]\n\n\
                 Per-machine virtual switch, tunneling, egress rules, and name resolution.\n\
                 Run with --help for full switch daemon options.\n"
            }
            Self::Gpuio => {
                "Usage: rvisor-warden-gpuio [OPTIONS]\n\
                   or: rvisor-worker --personality gpuio [OPTIONS]\n\n\
                 Per-sandbox GPU device broker holding device descriptors across warden upgrades.\n\
                 Run with --help for full gpuio broker options.\n"
            }
            Self::Data => {
                "Usage: rvisor-worker-data [OPTIONS]\n\
                   or: rvisor-worker --personality data [OPTIONS]\n\n\
                 Per-machine data relay and shared-memory fast path for rings and queues.\n\
                 Run with --help for full data relay options.\n"
            }
            Self::Bare => {
                "Usage: rvisor-worker --personality bare --control-socket <path> --blob-dir <dir> \
                 --exit-journal <path> --job-dir <dir>\n\n\
                 Started by the worker for one bare job: runs the job's executable with no \
                 warden, kills it when the lease runs out, and speaks the warden control protocol.\n"
            }
            Self::ImageBuild => {
                "Usage: rvisor-worker --personality image-build --control-socket <path> --blob-dir <dir> \
                 --exit-journal <path> --job-dir <dir>\n\n\
                 Started by the worker for one image build job: executes the build spec against \
                 the shared blob store, persists the receipt id, and speaks the warden control protocol.\n"
            }
        }
    }
}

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

/// mTLS 1.3 X.509-SVID configuration parsed from `--tls-*` CLI flags.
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
    /// `JobRuntime::Rvisor` sandbox (with `SO_PEERCRED` UID/PID) before guest start and
    /// unregistering it on `on_exit_committed`.
    pub pager_admin_sock: Option<PathBuf>,
    /// Optional host Unix socket (`--data-socket <path>`) forwarded into each
    /// `JobRuntime::Rvisor` sandbox's `/run/rvisor/data` with per-tenant
    /// `--data-namespace`. Mutually exclusive with `data_worker_socket`.
    pub data_socket: Option<PathBuf>,
    /// Optional local `WorkerDataDaemon` / `rvisor-worker --personality data` relay
    /// socket (`--data-worker-socket <path>`) wired into each `JobRuntime::Rvisor`
    /// sandbox's `/run/rvisor/data` over `rvisor-ring` shared memory with per-tenant
    /// `--data-namespace`. Mutually exclusive with `data_socket`.
    pub data_worker_socket: Option<PathBuf>,
    /// Optional prefix for per-tenant `--data-namespace` (`--data-namespace-prefix`).
    /// Defaults to `"tenant"`, producing `"{prefix}-{tenant_id}"` (e.g. `"tenant-42"`).
    pub data_namespace_prefix: Option<String>,
    pub gpu_scrub_command: Option<PathBuf>,
    pub gpu_scrub_timeout_ms: u64,
    pub gpu_every_job: bool,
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
            .field("data_socket", &self.data_socket)
            .field("data_worker_socket", &self.data_worker_socket)
            .field("data_namespace_prefix", &self.data_namespace_prefix)
            .field("gpu_broker_cgroup_parent", &self.gpu_broker_cgroup_parent)
            .field("gpu_scrub_command", &self.gpu_scrub_command)
            .field("gpu_scrub_timeout_ms", &self.gpu_scrub_timeout_ms)
            .field("gpu_every_job", &self.gpu_every_job)
            .field("gpu_broker_uid", &self.gpu_broker_uid)
            .field("gpu_broker_gid", &self.gpu_broker_gid)
            .field("nvidia_driver_layer", &self.nvidia_driver_layer)
            .field("net", &self.net)
            .field("vivid", &self.vivid)
            .field("tls", &self.tls)
            .field("upgrade_handover_sock", &self.upgrade_handover_sock)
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
            && self.data_socket == other.data_socket
            && self.data_worker_socket == other.data_worker_socket
            && self.data_namespace_prefix == other.data_namespace_prefix
            && self.gpu_broker_cgroup_parent == other.gpu_broker_cgroup_parent
            && self.gpu_scrub_command == other.gpu_scrub_command
            && self.gpu_scrub_timeout_ms == other.gpu_scrub_timeout_ms
            && self.gpu_every_job == other.gpu_every_job
            && self.gpu_broker_uid == other.gpu_broker_uid
            && self.gpu_broker_gid == other.gpu_broker_gid
            && self.nvidia_driver_layer == other.nvidia_driver_layer
            && self.net == other.net
            && self.vivid == other.vivid
            && self.tls == other.tls
            && self.upgrade_handover_sock == other.upgrade_handover_sock
            && opt_arc_ptr_eq(&self.spec_validator, &other.spec_validator)
            && opt_arc_ptr_eq(
                &self.snapshot_committed_hook,
                &other.snapshot_committed_hook,
            )
            && vec_arc_ptr_eq(&self.job_lifecycle_hooks, &other.job_lifecycle_hooks)
            && opt_arc_ptr_eq(&self.gpu_broker_manager, &other.gpu_broker_manager)
            && opt_arc_ptr_eq(&self.gpu_scrub_adapter, &other.gpu_scrub_adapter)
    }
}

impl Eq for WorkerConfig {}

impl WorkerConfig {
    pub(crate) fn validate_gpu_broker(&self) -> Result<(), String> {
        if (self.gpu_every_job || self.gpu_scrub_command.is_some())
            && self.gpu_broker_manager.is_none()
            && (self.gpu_broker_cgroup_parent.is_none()
                || !matches!(self.gpu_broker_uid, Some(1..))
                || self.gpu_broker_gid.is_none())
        {
            let flag = if self.gpu_every_job {
                "--gpu-every-job"
            } else {
                "--gpu-scrub-command"
            };
            return Err(format!(
                "{flag} requires --gpu-broker-cgroup-parent, a non-root --gpu-broker-uid and --gpu-broker-gid, or an injected broker manager"
            ));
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

    /// Configure mTLS 1.3 X.509-SVID mesh credentials (`--tls-*`).
    pub fn with_tls(mut self, tls: WorkerTlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Configure the live-upgrade handover Unix domain socket (`--upgrade-handover-sock`).
    pub fn with_upgrade_handover_sock(mut self, path: impl Into<PathBuf>) -> Self {
        self.upgrade_handover_sock = Some(path.into());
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

/// Top-level action decided from command-line arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum CliAction {
    Help(Personality),
    RunPersonality {
        personality: Personality,
        args: Vec<String>,
    },
    RunWorker(WorkerConfig),
}

/// Parse `argv[0]` and argument vector into a [`CliAction`].
pub fn parse_args<I, S>(argv0: &str, args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut personality = Personality::from_argv0(argv0);
    let mut rest = Vec::with_capacity(raw.len());

    let mut i = 0;
    let mut after_double_dash = false;
    while i < raw.len() {
        let arg = &raw[i];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            rest.push(arg.clone());
        } else if !after_double_dash && arg == "--personality" {
            i += 1;
            let Some(val) = raw.get(i) else {
                return Err(
                    "--personality requires a value (worker|pager|switch|gpuio|data|bare|image-build)"
                        .into(),
                );
            };
            personality = Personality::parse(val).ok_or_else(|| {
                format!(
                    "unknown --personality `{val}` (expected worker, pager, switch, gpuio, data, bare, or image-build)"
                )
            })?;
        } else if !after_double_dash && let Some(val) = arg.strip_prefix("--personality=") {
            personality = Personality::parse(val).ok_or_else(|| {
                format!(
                    "unknown --personality `{val}` (expected worker, pager, switch, gpuio, data, bare, or image-build)"
                )
            })?;
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }

    if personality != Personality::Worker {
        return Ok(CliAction::RunPersonality {
            personality,
            args: rest,
        });
    }

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(CliAction::Help(personality));
    }

    parse_worker_args(&rest).map(CliAction::RunWorker)
}

fn parse_worker_args(args: &[String]) -> Result<WorkerConfig, String> {
    let mut control_plane: Option<String> = None;
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut journal_dir: Option<PathBuf> = None;
    let mut warden_bin: Option<PathBuf> = None;
    let mut identity: Option<String> = None;
    let mut reclaimable = false;
    let mut reclaim_notice_ms: u32 = 0;
    let mut addr_file: Option<PathBuf> = None;
    let mut region_id: u16 = 0;
    let mut az_id: u16 = 0;
    let mut vpc_id: u32 = 0;
    let mut imds_endpoint: Option<String> = None;
    let mut imds_poll_interval_ms: u64 = crate::imds::DEFAULT_IMDS_POLL_INTERVAL_MS;
    let mut warden_pool_size: usize = 0;
    let mut exposure_reserve_ms: Option<u64> = None;
    let mut initial_drain_rate_bps: Option<u64> = None;
    let mut pass_interval_ms: u64 = 0;
    let mut inherit_warden_stdout = false;
    let mut peer_key_file: Option<PathBuf> = None;
    let mut cgroup_root: Option<PathBuf> = None;
    let mut pager_admin_sock: Option<PathBuf> = None;
    let mut data_socket: Option<PathBuf> = None;
    let mut data_worker_socket: Option<PathBuf> = None;
    let mut data_namespace_prefix: Option<String> = None;
    let mut gpu_broker_cgroup_parent: Option<PathBuf> = None;
    let mut gpu_scrub_command = None;
    let mut gpu_scrub_timeout_ms = None;
    let mut gpu_every_job = false;
    let mut gpu_broker_uid: Option<u32> = None;
    let mut gpu_broker_gid: Option<u32> = None;
    let mut nvidia_driver_layer: Option<PathBuf> = None;
    let mut vivid_cache_dir = None;
    let mut vivid_initrd = None;
    let mut vivid_upper_mib = None;
    let mut vivid_monitor_bin: Option<PathBuf> = None;
    let mut vivid_monitor_args: Vec<String> = Vec::new();
    let mut net = false;
    let mut net_tunnel_bind_set = false;
    let mut net_config = NetConfig::default();
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut upgrade_handover_sock: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };

        let mut next_val = |name: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };

        match flag {
            "--control-plane" => control_plane = Some(next_val("--control-plane")?),
            "--listen" => listen = Some(next_val("--listen")?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_val("--blob-dir")?)),
            "--journal-dir" => journal_dir = Some(PathBuf::from(next_val("--journal-dir")?)),
            "--warden-bin" => warden_bin = Some(PathBuf::from(next_val("--warden-bin")?)),
            "--identity" => identity = Some(next_val("--identity")?),
            "--reclaimable" => {
                if inline_val.is_some() {
                    return Err("--reclaimable does not take a value".into());
                }
                reclaimable = true;
            }
            "--inherit-warden-stdout" => {
                if inline_val.is_some() {
                    return Err("--inherit-warden-stdout does not take a value".into());
                }
                inherit_warden_stdout = true;
            }
            "--vivid-monitor-bin" => {
                vivid_monitor_bin = Some(PathBuf::from(next_val("--vivid-monitor-bin")?));
            }
            "--vivid-cache-dir" => vivid_cache_dir = Some(PathBuf::from(next_val(flag)?)),
            "--vivid-initrd" => vivid_initrd = Some(PathBuf::from(next_val(flag)?)),
            "--vivid-upper-mib" => {
                let raw = next_val(flag)?;
                // ext4_writer uses 4 KiB blocks with 32-bit block numbers.
                let size = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (2..(16 << 20)).contains(n))
                    .ok_or_else(|| format!("invalid {flag}: {raw} (expected 2..=16777215 MiB)"))?;
                vivid_upper_mib = Some(size);
            }
            "--vivid-monitor-arg" => {
                let arg = next_val("--vivid-monitor-arg")?;
                let flag = arg.split('=').next().unwrap();
                match flag {
                    "--root-disk" => {
                        return Err("every Vivid job would write the same --root-disk".into());
                    }
                    "--job-dir" | "--control-socket" | "--exit-journal" => {
                        return Err(format!(
                            "the worker already supplies {flag} for each Vivid job"
                        ));
                    }
                    _ => vivid_monitor_args.push(arg),
                }
            }
            "--net" => {
                if inline_val.is_some() {
                    return Err("--net does not take a value".into());
                }
                net = true;
            }
            "--net-tenant" => {
                let raw = next_val("--net-tenant")?;
                net_config.tenant_id = raw
                    .parse()
                    .map_err(|e| format!("invalid --net-tenant value `{raw}`: {e}"))?;
            }
            "--net-egress-block" => {
                let raw = next_val("--net-egress-block")?;
                net_config
                    .egress_blocks
                    .push(parse_egress_block(&raw).ok_or_else(|| {
                        format!(
                            "invalid --net-egress-block value `{raw}` (want <ipv4>:<port>:<count>)"
                        )
                    })?);
            }
            "--net-tunnel-bind" => {
                let raw = next_val("--net-tunnel-bind")?;
                net_config.tunnel_bind = raw.parse().map_err(|e| {
                    format!("invalid --net-tunnel-bind value `{raw}` (want <ip:port>): {e}")
                })?;
                net_tunnel_bind_set = true;
            }
            "--net-edge" => {
                let raw = next_val("--net-edge")?;
                let addr = parse_validated_net_addr(
                    "--net-edge",
                    &raw,
                    "need the unicast address of one edge",
                )?;
                if net_config.edge_addrs.contains(&addr) {
                    return Err(format!("duplicate --net-edge value `{raw}`"));
                }
                net_config.edge_addrs.push(addr);
            }
            "--net-api" => {
                let raw = next_val("--net-api")?;
                let addr = parse_validated_net_addr(
                    "--net-api",
                    &raw,
                    "need the unicast address of the API server",
                )?;
                net_config.api_addr = Some(addr);
            }
            "--net-api-key-file" => {
                let raw = next_val("--net-api-key-file")?;
                if raw.is_empty() {
                    return Err("`--net-api-key-file` path must not be empty".into());
                }
                net_config.api_key_file = Some(PathBuf::from(raw));
            }
            "--egress-uplink" => {
                let raw = next_val("--egress-uplink")?;
                net_config.egress_uplink = EgressUplinkMode::parse(&raw).ok_or_else(|| {
                    format!("invalid --egress-uplink value `{raw}` (expected none or host)")
                })?;
            }
            "--egress-uplink-allow" => {
                let raw = next_val("--egress-uplink-allow")?;
                let cidr = raw
                    .parse()
                    .map_err(|e| format!("invalid --egress-uplink-allow CIDR {e}"))?;
                net_config.egress_uplink_allow.push(cidr);
            }
            "--egress-uplink-deny" => {
                let raw = next_val("--egress-uplink-deny")?;
                let cidr = raw
                    .parse()
                    .map_err(|e| format!("invalid --egress-uplink-deny CIDR {e}"))?;
                net_config.egress_uplink_deny.push(cidr);
            }
            "--reclaim-notice-ms" => {
                let raw = next_val("--reclaim-notice-ms")?;
                reclaim_notice_ms = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --reclaim-notice-ms value `{raw}`: {e}"))?;
            }
            "--addr-file" => addr_file = Some(PathBuf::from(next_val("--addr-file")?)),
            "--peer-key-file" => {
                peer_key_file = Some(PathBuf::from(next_val("--peer-key-file")?));
            }
            "--cgroup-root" => {
                cgroup_root = Some(PathBuf::from(next_val("--cgroup-root")?));
            }
            "--pager-admin-sock" => {
                pager_admin_sock = Some(PathBuf::from(next_val("--pager-admin-sock")?));
            }
            "--data-socket" => {
                let raw = next_val("--data-socket")?;
                if raw.is_empty() {
                    return Err("`--data-socket` path must not be empty".into());
                }
                data_socket = Some(PathBuf::from(raw));
            }
            "--data-worker-socket" => {
                let raw = next_val("--data-worker-socket")?;
                if raw.is_empty() {
                    return Err("`--data-worker-socket` path must not be empty".into());
                }
                data_worker_socket = Some(PathBuf::from(raw));
            }
            "--data-namespace-prefix" => {
                let raw = next_val("--data-namespace-prefix")?;
                crate::worker::validate_data_namespace_prefix(&raw)?;
                data_namespace_prefix = Some(raw);
            }
            "--gpu-broker-cgroup-parent" => {
                gpu_broker_cgroup_parent =
                    Some(PathBuf::from(next_val("--gpu-broker-cgroup-parent")?));
            }
            "--gpu-scrub-command" => gpu_scrub_command = Some(next_val(flag)?.into()),
            "--gpu-scrub-timeout-ms" => {
                let n = next_val(flag)?
                    .parse::<std::num::NonZeroU64>()
                    .map_err(|e| format!("invalid {flag}: {e}"))?;
                gpu_scrub_timeout_ms = Some(n.get());
            }
            "--gpu-every-job" if inline_val.is_none() => gpu_every_job = true,
            "--gpu-broker-uid" => {
                let raw = next_val("--gpu-broker-uid")?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --gpu-broker-uid value `{raw}`: {e}"))?;
                gpu_broker_uid = Some(parsed);
            }
            "--gpu-broker-gid" => {
                let raw = next_val("--gpu-broker-gid")?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --gpu-broker-gid value `{raw}`: {e}"))?;
                gpu_broker_gid = Some(parsed);
            }
            "--nvidia-driver-layer" => {
                nvidia_driver_layer = Some(PathBuf::from(next_val("--nvidia-driver-layer")?));
            }
            "--region-id" => {
                let raw = next_val("--region-id")?;
                region_id = raw
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --region-id value `{raw}`: {e}"))?;
            }
            "--az-id" => {
                let raw = next_val("--az-id")?;
                az_id = raw
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --az-id value `{raw}`: {e}"))?;
            }
            "--vpc-id" => {
                let raw = next_val("--vpc-id")?;
                vpc_id = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --vpc-id value `{raw}`: {e}"))?;
            }
            "--imds-endpoint" => {
                let raw = next_val("--imds-endpoint")?;
                // Validate eagerly at CLI parse time so invalid URLs fail fast.
                crate::imds::ImdsEndpoint::parse(&raw)?;
                imds_endpoint = Some(raw);
            }
            "--imds-poll-interval-ms" => {
                let raw = next_val("--imds-poll-interval-ms")?;
                imds_poll_interval_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --imds-poll-interval-ms value `{raw}`: {e}"))?;
            }
            "--warden-pool-size" => {
                let raw = next_val("--warden-pool-size")?;
                warden_pool_size = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --warden-pool-size value `{raw}`: {e}"))?;
            }
            "--exposure-reserve-ms" => {
                let raw = next_val("--exposure-reserve-ms")?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --exposure-reserve-ms value `{raw}`: {e}"))?;
                exposure_reserve_ms = Some(parsed);
            }
            "--initial-drain-rate-bps" => {
                let raw = next_val("--initial-drain-rate-bps")?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --initial-drain-rate-bps value `{raw}`: {e}"))?;
                initial_drain_rate_bps = Some(parsed);
            }
            "--pass-interval-ms" => {
                let raw = next_val("--pass-interval-ms")?;
                pass_interval_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --pass-interval-ms value `{raw}`: {e}"))?;
            }
            "--tls-cert" => {
                let raw = next_val("--tls-cert")?;
                if raw.is_empty() {
                    return Err("--tls-cert must not be empty".into());
                }
                tls_cert = Some(PathBuf::from(raw));
            }
            "--tls-key" => {
                let raw = next_val("--tls-key")?;
                if raw.is_empty() {
                    return Err("--tls-key must not be empty".into());
                }
                tls_key = Some(PathBuf::from(raw));
            }
            "--tls-trust-bundle" => {
                let raw = next_val("--tls-trust-bundle")?;
                if raw.is_empty() {
                    return Err("--tls-trust-bundle must not be empty".into());
                }
                tls_trust_bundle = Some(PathBuf::from(raw));
            }
            "--tls-trust-domain" => {
                let raw = next_val("--tls-trust-domain")?;
                if raw.is_empty() {
                    return Err("--tls-trust-domain must not be empty".into());
                }
                tls_trust_domain = Some(raw);
            }
            "--tls-region" => {
                let raw = next_val("--tls-region")?;
                if raw.is_empty() {
                    return Err("--tls-region must not be empty".into());
                }
                tls_region = Some(raw);
            }
            "--upgrade-handover-sock" => {
                let raw = next_val("--upgrade-handover-sock")?;
                if raw.is_empty() {
                    return Err("--upgrade-handover-sock path must not be empty".into());
                }
                upgrade_handover_sock = Some(PathBuf::from(raw));
            }
            other => return Err(format!("unknown option `{other}` (run with --help)")),
        }
        i += 1;
    }

    let control_plane = control_plane
        .ok_or_else(|| "missing required option --control-plane <host:port>".to_owned())?;
    let listen = listen.ok_or_else(|| "missing required option --listen <host:port>".to_owned())?;
    let blob_dir = blob_dir.ok_or_else(|| "missing required option --blob-dir <dir>".to_owned())?;
    let journal_dir =
        journal_dir.ok_or_else(|| "missing required option --journal-dir <dir>".to_owned())?;
    if !net && (net_tunnel_bind_set || net_config != NetConfig::default()) {
        return Err(
            "--net-tenant, --net-egress-block, --net-tunnel-bind, --net-edge, --net-api, --net-api-key-file, and --egress-uplink* need --net"
                .into(),
        );
    }
    if net_config.api_key_file.is_some() && net_config.api_addr.is_none() {
        return Err("--net-api-key-file needs --net-api".into());
    }
    if net_config.egress_uplink != EgressUplinkMode::Host
        && (!net_config.egress_uplink_allow.is_empty() || !net_config.egress_uplink_deny.is_empty())
    {
        return Err(
            "--egress-uplink-allow and --egress-uplink-deny need --egress-uplink host".into(),
        );
    }

    if data_socket.is_some() && data_worker_socket.is_some() {
        return Err("`--data-socket` and `--data-worker-socket` are mutually exclusive".into());
    }
    if vivid_monitor_bin.is_none() {
        for (present, flag) in [
            (vivid_cache_dir.is_some(), "--vivid-cache-dir"),
            (vivid_initrd.is_some(), "--vivid-initrd"),
            (vivid_upper_mib.is_some(), "--vivid-upper-mib"),
            (!vivid_monitor_args.is_empty(), "--vivid-monitor-arg"),
        ] {
            if present {
                return Err(format!("{flag} needs --vivid-monitor-bin"));
            }
        }
    }
    let vivid = vivid_monitor_bin.map(|monitor_bin| VividConfig {
        monitor_bin,
        monitor_args: vivid_monitor_args,
        cache_dir: vivid_cache_dir,
        initrd: vivid_initrd,
        upper_mib: vivid_upper_mib.unwrap_or(1024),
    });
    if data_namespace_prefix.is_some() && data_socket.is_none() && data_worker_socket.is_none() {
        return Err(
            "`--data-namespace-prefix` requires `--data-socket <path>` or `--data-worker-socket <path>`"
                .into(),
        );
    }

    if gpu_scrub_timeout_ms.is_some() && gpu_scrub_command.is_none() {
        return Err("--gpu-scrub-timeout-ms requires --gpu-scrub-command".into());
    }

    let any_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();
    let tls = if any_tls {
        let cert_path = tls_cert.ok_or_else(|| {
            "partial TLS configuration: missing --tls-cert (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let key_path = tls_key.ok_or_else(|| {
            "partial TLS configuration: missing --tls-key (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let trust_bundle_path = tls_trust_bundle.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-bundle (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-domain (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let region = tls_region.ok_or_else(|| {
            "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        Some(WorkerTlsConfig {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
        })
    } else {
        None
    };

    let config = WorkerConfig {
        gpu_scrub_command,
        gpu_scrub_timeout_ms: gpu_scrub_timeout_ms.unwrap_or(60_000),
        gpu_every_job,
        control_plane,
        listen,
        blob_dir,
        journal_dir,
        warden_bin,
        identity,
        reclaimable,
        reclaim_notice_ms,
        addr_file,
        region_id,
        az_id,
        vpc_id,
        imds_endpoint,
        imds_poll_interval_ms,
        warden_pool_size,
        exposure_reserve_ms,
        initial_drain_rate_bps,
        pass_interval_ms,
        inherit_warden_stdout,
        peer_key_file,
        cgroup_root,
        pager_admin_sock,
        data_socket,
        data_worker_socket,
        data_namespace_prefix,
        gpu_broker_cgroup_parent,
        gpu_broker_uid,
        gpu_broker_gid,
        nvidia_driver_layer,
        net: net.then_some(net_config),
        vivid,
        tls,
        upgrade_handover_sock,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
    };
    config.validate_gpu_broker()?;
    Ok(config)
}

fn parse_validated_net_addr(
    flag: &str,
    raw: &str,
    unicast_hint: &str,
) -> Result<SocketAddr, String> {
    let addr: SocketAddr = raw
        .parse()
        .map_err(|e| format!("invalid {flag} value `{raw}` (want <ip:port>): {e}"))?;
    let ip = addr.ip().to_canonical();
    if ip.is_unspecified() || addr.port() == 0 {
        return Err(format!(
            "invalid {flag} value `{raw}` (need a specified IP and nonzero port)"
        ));
    }
    if ip.is_multicast() || ip == IpAddr::V4(Ipv4Addr::BROADCAST) {
        return Err(format!("invalid {flag} value `{raw}` ({unicast_hint})"));
    }
    if let SocketAddr::V6(v6) = addr {
        match (v6.ip().is_unicast_link_local(), v6.scope_id()) {
            (true, 0) => {
                return Err(format!(
                    "invalid {flag} value `{raw}` (a link-local address needs its numeric zone, [fe80::x%N]:port)"
                ));
            }
            (false, 1..) => {
                return Err(format!(
                    "invalid {flag} value `{raw}` (a zone is only valid on a link-local address)"
                ));
            }
            _ => {}
        }
    }
    Ok(addr)
}

fn parse_egress_block(raw: &str) -> Option<(std::net::Ipv4Addr, u16, u16)> {
    let mut parts = raw.split(':');
    let block = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    (parts.next().is_none() && block.2 > 0).then_some(block)
}

/// Process entrypoint invoked by `src/main.rs`. Returns the exit status code.
pub fn main_entry() -> i32 {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_else(|| "rvisor-worker".to_owned());
    match parse_args(&argv0, args) {
        Ok(CliAction::Help(personality)) => {
            print!("{}", personality.usage());
            0
        }
        Ok(CliAction::RunPersonality { personality, args }) => match personality {
            Personality::Pager => match rvisor_worker_pager::run_pager_main(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-pager: {err}");
                    1
                }
            },
            Personality::Switch => match rvisor_worker_switch::run_cli(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-switch: {err}");
                    1
                }
            },
            Personality::Gpuio => rvisor_warden_gpuio::run_broker_cli(&args),
            Personality::Data => match rvisor_worker_data::run_data_relay_main(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-data: {err}");
                    1
                }
            },
            Personality::Bare => crate::bare::run_bare_main(&args),
            Personality::ImageBuild => crate::bare::run_image_build_main(&args),
            Personality::Worker => unreachable!("RunPersonality is only produced for non-worker"),
        },
        Ok(CliAction::RunWorker(config)) => match crate::worker::run(config) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("rvisor-worker: error: {err}");
                1
            }
        },
        Err(err) => {
            eprintln!("rvisor-worker: {err}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv0_dispatch_matches_bundle_personalities() {
        assert_eq!(
            Personality::from_argv0("rvisor-worker"),
            Personality::Worker
        );
        assert_eq!(
            Personality::from_argv0("/usr/local/bin/rvisor-worker-pager"),
            Personality::Pager
        );
        assert_eq!(
            Personality::from_argv0("/opt/bin/rvisor-worker-switch"),
            Personality::Switch
        );
        assert_eq!(
            Personality::from_argv0("rvisor-warden-gpuio"),
            Personality::Gpuio
        );
        assert_eq!(
            Personality::from_argv0("/usr/local/bin/rvisor-worker-data"),
            Personality::Data
        );
        assert_eq!(Personality::from_argv0("data"), Personality::Data);
    }

    #[test]
    fn explicit_personality_overrides_argv0() {
        let act = parse_args(
            "/usr/bin/rvisor-worker-pager",
            ["--personality", "switch", "--help"],
        )
        .unwrap();
        assert_eq!(
            act,
            CliAction::RunPersonality {
                personality: Personality::Switch,
                args: vec!["--help".into()],
            }
        );

        let gpu = parse_args(
            "rvisor-worker",
            ["--personality=gpuio", "--socket", "/tmp/g.sock"],
        )
        .unwrap();
        assert_eq!(
            gpu,
            CliAction::RunPersonality {
                personality: Personality::Gpuio,
                args: vec!["--socket".into(), "/tmp/g.sock".into()],
            }
        );

        let data = parse_args(
            "rvisor-worker",
            ["--personality", "data", "--socket", "/tmp/d.sock"],
        )
        .unwrap();
        assert_eq!(
            data,
            CliAction::RunPersonality {
                personality: Personality::Data,
                args: vec!["--socket".into(), "/tmp/d.sock".into()],
            }
        );

        let worker_help = parse_args("rvisor-worker", ["--help"]).unwrap();
        assert_eq!(worker_help, CliAction::Help(Personality::Worker));
    }

    #[test]
    fn parse_worker_full_cli_flags() {
        let act = parse_args(
            "rvisor-worker",
            [
                "--control-plane",
                "127.0.0.1:7000",
                "--listen=127.0.0.1:0",
                "--blob-dir",
                "/tmp/b",
                "--journal-dir",
                "/tmp/j",
                "--warden-bin",
                "/tmp/warden",
                "--identity",
                "spot-1",
                "--reclaimable",
                "--reclaim-notice-ms",
                "120000",
                "--addr-file",
                "/tmp/w.addr",
            ],
        )
        .unwrap();
        assert_eq!(
            act,
            CliAction::RunWorker(WorkerConfig {
                control_plane: "127.0.0.1:7000".into(),
                listen: "127.0.0.1:0".into(),
                blob_dir: PathBuf::from("/tmp/b"),
                journal_dir: PathBuf::from("/tmp/j"),
                warden_bin: Some(PathBuf::from("/tmp/warden")),
                identity: Some("spot-1".into()),
                reclaimable: true,
                reclaim_notice_ms: 120_000,
                addr_file: Some(PathBuf::from("/tmp/w.addr")),
                region_id: 0,
                az_id: 0,
                vpc_id: 0,
                imds_endpoint: None,
                imds_poll_interval_ms: crate::imds::DEFAULT_IMDS_POLL_INTERVAL_MS,
                warden_pool_size: 0,
                exposure_reserve_ms: None,
                initial_drain_rate_bps: None,
                pass_interval_ms: 0,
                inherit_warden_stdout: false,
                peer_key_file: None,
                cgroup_root: None,
                pager_admin_sock: None,
                data_socket: None,
                data_worker_socket: None,
                data_namespace_prefix: None,
                gpu_scrub_command: None,
                gpu_scrub_timeout_ms: 60_000,
                gpu_every_job: false,
                gpu_broker_cgroup_parent: None,
                gpu_broker_uid: None,
                gpu_broker_gid: None,
                nvidia_driver_layer: None,
                net: None,
                vivid: None,
                tls: None,
                upgrade_handover_sock: None,
                spec_validator: None,
                snapshot_committed_hook: None,
                job_lifecycle_hooks: Vec::new(),
                gpu_broker_manager: None,
                gpu_scrub_adapter: None,
            })
        );
    }

    #[test]
    fn gpu_scrub_flags_validate_timeout_and_broker() {
        let parse = |extra: &[&str]| {
            let mut args = vec![
                "--control-plane",
                "127.0.0.1:0",
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                ".",
                "--journal-dir",
                ".",
            ];
            args.extend_from_slice(extra);
            parse_worker_args(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())
        };
        assert!(
            parse(&["--gpu-scrub-command", "scrub"])
                .unwrap_err()
                .contains("--gpu-scrub-command requires")
        );
        assert_eq!(parse(&[]).unwrap().gpu_scrub_timeout_ms, 60_000);
        let mut invalid = parse(&[]).unwrap();
        invalid.gpu_scrub_command = Some("scrub".into());
        assert_eq!(
            crate::worker::run(invalid).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(
            parse(&[
                "--gpu-scrub-command",
                "scrub",
                "--gpu-scrub-timeout-ms",
                "0"
            ])
            .unwrap_err()
            .contains("--gpu-scrub-timeout-ms")
        );
        assert!(
            parse(&["--gpu-scrub-timeout-ms", "5"])
                .unwrap_err()
                .contains("requires --gpu-scrub-command")
        );
        let broker = [
            "--gpu-broker-cgroup-parent",
            ".",
            "--gpu-broker-uid",
            "1",
            "--gpu-broker-gid",
            "1",
        ];
        for omitted in 0..3 {
            let mut args = vec!["--gpu-every-job"];
            for (i, pair) in broker.chunks(2).enumerate() {
                if i != omitted {
                    args.extend_from_slice(pair);
                }
            }
            assert!(
                parse(&args)
                    .unwrap_err()
                    .contains("--gpu-every-job requires")
            );
        }
        let mut args = broker.to_vec();
        args.extend([
            "--gpu-every-job",
            "--gpu-scrub-command",
            "scrub",
            "--gpu-scrub-timeout-ms",
            "42",
        ]);
        let config = parse(&args).unwrap();
        assert!(config.gpu_every_job);
        assert_eq!(config.gpu_scrub_command, Some("scrub".into()));
        assert_eq!(config.gpu_scrub_timeout_ms, 42);
        assert!(!parse(&broker).unwrap().gpu_every_job);
    }

    fn parse(extra: &[&str]) -> Result<Option<NetConfig>, String> {
        let base = [
            "--control-plane=127.0.0.1:7000",
            "--listen=127.0.0.1:0",
            "--blob-dir=/tmp/b",
            "--journal-dir=/tmp/j",
        ];
        parse_args("rvisor-worker", base.iter().chain(extra)).map(|a| match a {
            CliAction::RunWorker(cfg) => cfg.net,
            other => panic!("{other:?}"),
        })
    }

    #[test]
    fn net_edge_parses_one_or_more_addresses_in_order() {
        let first = "[::1]:45002";
        let second = "127.0.0.1:45001";
        assert_eq!(
            parse(&["--net", "--net-edge", first])
                .unwrap()
                .unwrap()
                .edge_addrs,
            [first.parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(
            parse(&["--net-edge=[::1]:45002", "--net", "--net-edge", second])
                .unwrap()
                .unwrap()
                .edge_addrs,
            [
                first.parse::<SocketAddr>().unwrap(),
                second.parse().unwrap()
            ]
        );
    }

    #[test]
    fn net_edge_rejects_invalid_missing_and_duplicate_addresses() {
        for bad in [
            "",
            "invalid",
            "127.0.0.1",
            "::1:45000",
            "localhost:45000",
            "127.0.0.1:65536",
            "0.0.0.0:45000",
            "[::]:45000",
            "[::ffff:0.0.0.0]:45000",
            "127.0.0.1:0",
            "[::1]:0",
        ] {
            let err = parse(&["--net", "--net-edge", bad]).unwrap_err();
            assert!(
                err.contains("--net-edge") && err.contains(&format!("`{bad}`")),
                "{err}"
            );
        }
        let err = parse(&["--net", "--net-edge"]).unwrap_err();
        assert!(err.contains("--net-edge"), "{err}");
        let duplicate = "[0:0:0:0:0:0:0:1]:45000";
        let err = parse(&["--net", "--net-edge=[::1]:45000", "--net-edge", duplicate]).unwrap_err();
        assert!(
            err.contains("--net-edge") && err.contains(duplicate),
            "{err}"
        );
    }

    #[test]
    fn net_edge_rejects_multicast_and_broadcast() {
        for raw in [
            "239.255.73.19:45000",
            "[ff02::1]:45000",
            "[::ffff:239.255.73.19]:45000",
            "255.255.255.255:45000",
            "[::ffff:255.255.255.255]:45000",
        ] {
            let err = parse(&["--net", "--net-edge", raw]).unwrap_err();
            assert_eq!(
                err,
                format!("invalid --net-edge value `{raw}` (need the unicast address of one edge)")
            );
        }
    }

    #[test]
    fn net_edge_rejects_zones_outside_link_local() {
        for raw in ["[::1%7]:45000", "[::ffff:127.0.0.1%7]:45000"] {
            let err = parse(&["--net", "--net-edge", raw]).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "invalid --net-edge value `{raw}` (a zone is only valid on a link-local address)"
                )
            );
        }
    }

    #[test]
    fn net_edge_requires_and_preserves_link_local_zone() {
        let raw = "[fe80::2]:45000";
        let err = parse(&["--net", "--net-edge", raw]).unwrap_err();
        assert_eq!(
            err,
            format!(
                "invalid --net-edge value `{raw}` (a link-local address needs its numeric zone, [fe80::x%N]:port)"
            )
        );
        let scoped = "[fe80::2%7]:45000";
        let cfg = parse(&["--net", "--net-edge", scoped]).unwrap().unwrap();
        assert_eq!(cfg.edge_addrs, [scoped.parse::<SocketAddr>().unwrap()]);
    }

    #[test]
    fn net_edge_preserves_a_mapped_address() {
        let mapped = "[::ffff:10.0.0.1]:45000";
        assert_eq!(
            parse(&["--net", "--net-edge", mapped])
                .unwrap()
                .unwrap()
                .edge_addrs,
            [mapped.parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn net_edge_accepts_the_tunnel_port_on_another_host() {
        assert!(
            parse(&[
                "--net",
                "--net-edge=10.0.0.1:45000",
                "--net-tunnel-bind=10.0.0.2:45000",
            ])
            .is_ok()
        );
    }

    #[test]
    fn net_edge_requires_net() {
        let err = parse(&["--net-edge=127.0.0.1:45000"]).unwrap_err();
        assert!(
            err.contains("--net-edge") && err.contains("need --net"),
            "{err}"
        );
    }

    #[test]
    fn net_api_flags_parse_and_validate() {
        // Valid `--net --net-api` without key file (space and `=` forms, IPv4 and IPv6).
        assert_eq!(
            parse(&["--net", "--net-api", "127.0.0.1:8080"]),
            Ok(Some(NetConfig {
                api_addr: Some("127.0.0.1:8080".parse().unwrap()),
                ..NetConfig::default()
            }))
        );
        assert_eq!(
            parse(&["--net", "--net-api=[::1]:8081"]),
            Ok(Some(NetConfig {
                api_addr: Some("[::1]:8081".parse().unwrap()),
                ..NetConfig::default()
            }))
        );
        assert_eq!(
            parse(&["--net", "--net-api", "[fe80::2%7]:8080"]),
            Ok(Some(NetConfig {
                api_addr: Some("[fe80::2%7]:8080".parse().unwrap()),
                ..NetConfig::default()
            }))
        );

        // Valid `--net --net-api` with `--net-api-key-file` (both space and `=` forms).
        assert_eq!(
            parse(&[
                "--net",
                "--net-api=127.0.0.1:8080",
                "--net-api-key-file",
                "/run/rvisor/api.key",
            ]),
            Ok(Some(NetConfig {
                api_addr: Some("127.0.0.1:8080".parse().unwrap()),
                api_key_file: Some(PathBuf::from("/run/rvisor/api.key")),
                ..NetConfig::default()
            }))
        );
        assert_eq!(
            parse(&[
                "--net-api-key-file=/run/rvisor/api.key",
                "--net",
                "--net-api",
                "10.0.0.5:8080",
            ]),
            Ok(Some(NetConfig {
                api_addr: Some("10.0.0.5:8080".parse().unwrap()),
                api_key_file: Some(PathBuf::from("/run/rvisor/api.key")),
                ..NetConfig::default()
            }))
        );

        // Missing `--net`.
        let err = parse(&["--net-api=127.0.0.1:8080"]).unwrap_err();
        assert!(
            err.contains("--net-api") && err.contains("need --net"),
            "{err}"
        );
        let err = parse(&["--net-api-key-file=/run/rvisor/api.key"]).unwrap_err();
        assert!(
            err.contains("--net-api-key-file") && err.contains("need --net"),
            "{err}"
        );

        // `--net-api-key-file` without `--net-api`.
        let err = parse(&["--net", "--net-api-key-file", "/run/rvisor/api.key"]).unwrap_err();
        assert_eq!(err, "--net-api-key-file needs --net-api");

        // Empty or missing `--net-api-key-file`.
        for args in [
            vec!["--net", "--net-api=127.0.0.1:8080", "--net-api-key-file"],
            vec!["--net", "--net-api=127.0.0.1:8080", "--net-api-key-file="],
            vec![
                "--net",
                "--net-api=127.0.0.1:8080",
                "--net-api-key-file",
                "",
            ],
        ] {
            let err = parse(&args).unwrap_err();
            assert!(err.contains("--net-api-key-file"), "{args:?}: {err}");
        }

        // Malformed, port-0, unspecified, multicast, broadcast, and invalid-zone `--net-api`.
        let err = parse(&["--net", "--net-api"]).unwrap_err();
        assert!(err.contains("--net-api"), "{err}");
        for bad in [
            "",
            "invalid",
            "127.0.0.1",
            "::1:8080",
            "localhost:8080",
            "127.0.0.1:65536",
            "127.0.0.1:0",
            "[::1]:0",
            "0.0.0.0:8080",
            "[::]:8080",
            "[::ffff:0.0.0.0]:8080",
            "239.255.73.19:8080",
            "[ff02::1]:8080",
            "[::ffff:239.255.73.19]:8080",
            "255.255.255.255:8080",
            "[::ffff:255.255.255.255]:8080",
            "[fe80::2]:8080",
            "[::1%7]:8080",
            "[::ffff:127.0.0.1%7]:8080",
        ] {
            let err = parse(&["--net", "--net-api", bad]).unwrap_err();
            assert!(
                err.contains("--net-api") && err.contains(&format!("`{bad}`")),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn parse_worker_net_flags() {
        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(parse(&["--net"]), Ok(Some(NetConfig::default())));
        assert_eq!(
            parse(&[
                "--net",
                "--net-tenant=7",
                "--net-egress-block=203.0.113.7:1024:64",
                "--net-egress-block",
                "203.0.113.7:1088:64",
            ]),
            Ok(Some(NetConfig {
                tenant_id: 7,
                egress_blocks: vec![
                    ("203.0.113.7".parse().unwrap(), 1024, 64),
                    ("203.0.113.7".parse().unwrap(), 1088, 64),
                ],
                ..NetConfig::default()
            }))
        );
        assert!(parse(&["--net-tenant=7"]).is_err());
        for bad in [
            "203.0.113.7:1024",
            "203.0.113.7:1024:0",
            "x:1:1",
            "1.2.3.4:1:1:1",
        ] {
            assert!(
                parse(&["--net", "--net-egress-block", bad]).is_err(),
                "{bad}"
            );
        }

        // `--net-tunnel-bind` parses IPv4 and bracketed IPv6 in both space and `=` forms.
        assert_eq!(
            parse(&["--net", "--net-tunnel-bind", "0.0.0.0:45000"]),
            Ok(Some(NetConfig {
                tunnel_bind: "0.0.0.0:45000".parse().unwrap(),
                ..NetConfig::default()
            }))
        );
        assert_eq!(
            parse(&["--net", "--net-tunnel-bind=[::1]:45001"]),
            Ok(Some(NetConfig {
                tunnel_bind: "[::1]:45001".parse().unwrap(),
                ..NetConfig::default()
            }))
        );

        // `--net-tunnel-bind` requires `--net`, even when given the default address.
        for addr in ["0.0.0.0:45000", "127.0.0.1:0"] {
            let err = parse(&["--net-tunnel-bind", addr]).unwrap_err();
            assert!(err.contains("--net"), "{err}");
        }

        // Malformed or missing `--net-tunnel-bind` values fail with a clear error.
        let err = parse(&["--net", "--net-tunnel-bind"]).unwrap_err();
        assert!(err.contains("--net-tunnel-bind"), "{err}");
        for bad in [
            "",
            "not-an-addr",
            "127.0.0.1",
            "::1:45001",
            "127.0.0.1:99999",
            "localhost:45000",
        ] {
            let err = parse(&["--net", "--net-tunnel-bind", bad]).unwrap_err();
            assert!(err.contains("--net-tunnel-bind"), "{bad}: {err}");
        }
    }

    #[test]
    fn parse_worker_egress_uplink_flags() {
        // `--egress-uplink host` with repeatable IPv4 + IPv6 allow/deny CIDRs.
        assert_eq!(
            parse(&[
                "--net",
                "--egress-uplink",
                "host",
                "--egress-uplink-allow=127.0.0.1/32",
                "--egress-uplink-allow",
                "fd00::/8",
                "--egress-uplink-deny",
                "10.0.0.0/8",
                "--egress-uplink-deny=2001:db8::/32",
            ]),
            Ok(Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                egress_uplink_allow: vec![
                    "127.0.0.1/32".parse().unwrap(),
                    "fd00::/8".parse().unwrap(),
                ],
                egress_uplink_deny: vec![
                    "10.0.0.0/8".parse().unwrap(),
                    "2001:db8::/32".parse().unwrap(),
                ],
                ..NetConfig::default()
            }))
        );

        // Explicit `none` matches default.
        assert_eq!(
            parse(&["--net", "--egress-uplink=none"]),
            Ok(Some(NetConfig::default()))
        );

        // `--egress-uplink host` without `--net` must fail cleanly.
        let err = parse(&["--egress-uplink", "host"]).unwrap_err();
        assert!(err.contains("--net"), "{err}");

        // `--egress-uplink-allow` / `--egress-uplink-deny` require both `--net` and `--egress-uplink host`.
        assert!(parse(&["--egress-uplink-allow=127.0.0.1/32"]).is_err());
        assert!(parse(&["--egress-uplink-deny=10.0.0.0/8"]).is_err());
        let err = parse(&["--net", "--egress-uplink-allow=127.0.0.1/32"]).unwrap_err();
        assert!(err.contains("--egress-uplink host"), "{err}");
        let err = parse(&["--net", "--egress-uplink-deny=10.0.0.0/8"]).unwrap_err();
        assert!(err.contains("--egress-uplink host"), "{err}");

        // Invalid uplink mode and invalid CIDRs fail at CLI parse time.
        let err = parse(&["--net", "--egress-uplink", "bogus"]).unwrap_err();
        assert!(err.contains("--egress-uplink"), "{err}");
        for bad_cidr in ["not-an-ip", "127.0.0.1/33", "::1/129", "10.0.0.1/abc"] {
            assert!(
                parse(&[
                    "--net",
                    "--egress-uplink=host",
                    "--egress-uplink-allow",
                    bad_cidr
                ])
                .is_err(),
                "allow {bad_cidr}"
            );
            assert!(
                parse(&[
                    "--net",
                    "--egress-uplink=host",
                    "--egress-uplink-deny",
                    bad_cidr
                ])
                .is_err(),
                "deny {bad_cidr}"
            );
        }
    }

    #[test]
    fn parse_worker_m5_scale_cli_flags() {
        let act = parse_args(
            "rvisor-worker",
            [
                "--control-plane",
                "127.0.0.1:7000",
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                "/tmp/b",
                "--journal-dir",
                "/tmp/j",
                "--region-id",
                "3",
                "--az-id",
                "11",
                "--vpc-id",
                "4242",
                "--imds-endpoint",
                "http://127.0.0.1:18169",
                "--imds-poll-interval-ms",
                "250",
                "--warden-pool-size",
                "4",
                "--exposure-reserve-ms",
                "5000",
                "--initial-drain-rate-bps",
                "52428800",
                "--pass-interval-ms",
                "10000",
                "--cgroup-root",
                "/sys/fs/cgroup/rvisor.slice",
            ],
        )
        .unwrap();
        assert_eq!(
            act,
            CliAction::RunWorker(WorkerConfig {
                control_plane: "127.0.0.1:7000".into(),
                listen: "127.0.0.1:0".into(),
                blob_dir: PathBuf::from("/tmp/b"),
                journal_dir: PathBuf::from("/tmp/j"),
                warden_bin: None,
                identity: None,
                reclaimable: false,
                reclaim_notice_ms: 0,
                addr_file: None,
                region_id: 3,
                az_id: 11,
                vpc_id: 4242,
                imds_endpoint: Some("http://127.0.0.1:18169".into()),
                imds_poll_interval_ms: 250,
                warden_pool_size: 4,
                exposure_reserve_ms: Some(5_000),
                initial_drain_rate_bps: Some(52_428_800),
                pass_interval_ms: 10_000,
                inherit_warden_stdout: false,
                peer_key_file: None,
                cgroup_root: Some(PathBuf::from("/sys/fs/cgroup/rvisor.slice")),
                pager_admin_sock: None,
                data_socket: None,
                data_worker_socket: None,
                data_namespace_prefix: None,
                gpu_scrub_command: None,
                gpu_scrub_timeout_ms: 60_000,
                gpu_every_job: false,
                gpu_broker_cgroup_parent: None,
                gpu_broker_uid: None,
                gpu_broker_gid: None,
                nvidia_driver_layer: None,
                net: None,
                vivid: None,
                tls: None,
                upgrade_handover_sock: None,
                spec_validator: None,
                snapshot_committed_hook: None,
                job_lifecycle_hooks: Vec::new(),
                gpu_broker_manager: None,
                gpu_scrub_adapter: None,
            })
        );
    }

    #[test]
    fn worker_config_debug_formats_custom_hooks() {
        use crate::hooks::{BlobSpecValidator, SnapshotCommitEvent};
        use rvisor_blob::MemoryStore;

        struct NoopSnapshotHook;
        impl SnapshotCommittedHook for NoopSnapshotHook {
            fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {}
        }

        let CliAction::RunWorker(base) = parse_args(
            "rvisor-worker",
            [
                "--control-plane",
                "127.0.0.1:7000",
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                "/tmp/b",
                "--journal-dir",
                "/tmp/j",
            ],
        )
        .unwrap() else {
            panic!("expected RunWorker");
        };

        let dbg_none = format!("{base:?}");
        assert!(dbg_none.contains("spec_validator: None"));
        assert!(dbg_none.contains("snapshot_committed_hook: None"));

        let cfg = base
            .with_spec_validator(Arc::new(BlobSpecValidator::from_store(MemoryStore::new())))
            .with_snapshot_committed_hook(Arc::new(NoopSnapshotHook));
        let dbg_custom = format!("{cfg:?}");
        assert!(dbg_custom.contains("spec_validator: Some(<custom>)"));
        assert!(dbg_custom.contains("snapshot_committed_hook: Some(<custom>)"));
    }

    #[test]
    fn parse_worker_pager_admin_sock_flag() {
        let base = [
            "--control-plane=127.0.0.1:7000",
            "--listen=127.0.0.1:0",
            "--blob-dir=/tmp/b",
            "--journal-dir=/tmp/j",
        ];

        let CliAction::RunWorker(cfg_space) = parse_args(
            "rvisor-worker",
            base.iter()
                .chain(&["--pager-admin-sock", "/run/rvisor/pager-admin.sock"]),
        )
        .expect("parse --pager-admin-sock <path>") else {
            panic!("expected RunWorker");
        };
        assert_eq!(
            cfg_space.pager_admin_sock,
            Some(PathBuf::from("/run/rvisor/pager-admin.sock"))
        );

        let CliAction::RunWorker(cfg_eq) = parse_args(
            "rvisor-worker",
            base.iter()
                .chain(&["--pager-admin-sock=/run/rvisor/pager-admin2.sock"]),
        )
        .expect("parse --pager-admin-sock=<path>") else {
            panic!("expected RunWorker");
        };
        assert_eq!(
            cfg_eq.pager_admin_sock,
            Some(PathBuf::from("/run/rvisor/pager-admin2.sock"))
        );

        let built = cfg_eq.with_pager_admin_sock("/run/rvisor/override.sock");
        assert_eq!(
            built.pager_admin_sock,
            Some(PathBuf::from("/run/rvisor/override.sock"))
        );

        let err = parse_args("rvisor-worker", base.iter().chain(&["--pager-admin-sock"]))
            .expect_err("missing value for --pager-admin-sock must fail");
        assert!(err.contains("--pager-admin-sock"), "{err}");
    }

    #[test]
    fn parse_worker_vivid_monitor_flags() {
        let base = [
            "--control-plane=127.0.0.1:7000",
            "--listen=127.0.0.1:0",
            "--blob-dir=/tmp/b",
            "--journal-dir=/tmp/j",
        ];
        let vivid = |extra: &[&str]| match parse_args("rvisor-worker", base.iter().chain(extra)) {
            Ok(CliAction::RunWorker(cfg)) => Ok(cfg.vivid),
            Ok(_) => panic!("expected RunWorker"),
            Err(err) => Err(err),
        };

        assert_eq!(vivid(&[]), Ok(None));
        assert_eq!(
            vivid(&["--vivid-monitor-bin", "/opt/monitor"]),
            Ok(Some(VividConfig {
                monitor_bin: PathBuf::from("/opt/monitor"),
                monitor_args: Vec::new(),
                cache_dir: None,
                initrd: None,
                upper_mib: 1024,
            }))
        );
        // An argument is passed on as written, with its own `=` and in the order given.
        assert_eq!(
            vivid(&[
                "--vivid-initrd",
                "/boot/cpio",
                "--vivid-upper-mib=2",
                "--vivid-cache-dir",
                "/cache",
                "--vivid-monitor-arg=--kernel=/boot/k",
                "--vivid-monitor-bin=/opt/monitor",
                "--vivid-monitor-arg",
                "--vcpus",
                "--vivid-monitor-arg",
                "2",
            ]),
            Ok(Some(VividConfig {
                monitor_bin: PathBuf::from("/opt/monitor"),
                cache_dir: Some("/cache".into()),
                initrd: Some("/boot/cpio".into()),
                upper_mib: 2,
                monitor_args: vec!["--kernel=/boot/k".into(), "--vcpus".into(), "2".into()],
            }))
        );

        let monitor = "--vivid-monitor-bin=/opt/monitor";
        assert_eq!(
            vivid(&[monitor, "--vivid-upper-mib=16777215"])
                .unwrap()
                .unwrap()
                .upper_mib,
            16_777_215
        );

        for flag in [
            "--root-disk",
            "--job-dir",
            "--control-socket",
            "--exit-journal",
        ] {
            for arg in [flag.to_string(), format!("{flag}=/shared")] {
                let err = vivid(&[
                    "--vivid-monitor-bin=/opt/monitor",
                    "--vivid-monitor-arg",
                    &arg,
                ])
                .unwrap_err();
                assert!(err.contains(flag), "{err}");
                if flag != "--root-disk" {
                    assert!(err.contains("worker already supplies"), "{err}");
                }
            }
        }

        for flag in [
            "--vivid-cache-dir=x",
            "--vivid-initrd=x",
            "--vivid-upper-mib=2",
        ] {
            assert!(vivid(&[flag]).unwrap_err().contains("--vivid-monitor-bin"));
        }
        for n in ["1", "0", "16777216", "no", "18446744073709551615"] {
            assert!(
                vivid(&["--vivid-monitor-bin=m", "--vivid-upper-mib", n])
                    .unwrap_err()
                    .contains("--vivid-upper-mib")
            );
        }
        let err = vivid(&["--vivid-monitor-arg=--vcpus=2"]).unwrap_err();
        assert!(err.contains("--vivid-monitor-bin"), "{err}");
        let err = vivid(&["--vivid-monitor-bin"]).unwrap_err();
        assert!(err.contains("--vivid-monitor-bin"), "{err}");
    }

    #[test]
    fn parse_worker_data_flags_and_validation() {
        let base = [
            "--control-plane=127.0.0.1:7000",
            "--listen=127.0.0.1:0",
            "--blob-dir=/tmp/b",
            "--journal-dir=/tmp/j",
        ];

        // --data-socket (space and '=' forms) with optional --data-namespace-prefix.
        let CliAction::RunWorker(cfg_ds) = parse_args(
            "rvisor-worker",
            base.iter().chain(&[
                "--data-socket",
                "/run/rvisor/infra-data.sock",
                "--data-namespace-prefix",
                "prod-tenant",
            ]),
        )
        .expect("parse --data-socket with prefix") else {
            panic!("expected RunWorker");
        };
        assert_eq!(
            cfg_ds.data_socket,
            Some(PathBuf::from("/run/rvisor/infra-data.sock"))
        );
        assert_eq!(cfg_ds.data_worker_socket, None);
        assert_eq!(cfg_ds.data_namespace_prefix.as_deref(), Some("prod-tenant"));

        // --data-worker-socket ('=' form) with '=' prefix.
        let CliAction::RunWorker(cfg_dws) = parse_args(
            "rvisor-worker",
            base.iter().chain(&[
                "--data-worker-socket=/run/rvisor/worker-data.sock",
                "--data-namespace-prefix=org_a.ns:1/t",
            ]),
        )
        .expect("parse --data-worker-socket with prefix") else {
            panic!("expected RunWorker");
        };
        assert_eq!(cfg_dws.data_socket, None);
        assert_eq!(
            cfg_dws.data_worker_socket,
            Some(PathBuf::from("/run/rvisor/worker-data.sock"))
        );
        assert_eq!(
            cfg_dws.data_namespace_prefix.as_deref(),
            Some("org_a.ns:1/t")
        );

        // Builder helpers.
        let built = cfg_dws
            .with_data_socket("/run/rvisor/override-data.sock")
            .with_data_worker_socket("/run/rvisor/override-worker-data.sock")
            .with_data_namespace_prefix("custom");
        assert_eq!(
            built.data_socket,
            Some(PathBuf::from("/run/rvisor/override-data.sock"))
        );
        assert_eq!(
            built.data_worker_socket,
            Some(PathBuf::from("/run/rvisor/override-worker-data.sock"))
        );
        assert_eq!(built.data_namespace_prefix.as_deref(), Some("custom"));

        // Mutually exclusive --data-socket + --data-worker-socket must fail at parse time.
        let err = parse_args(
            "rvisor-worker",
            base.iter().chain(&[
                "--data-socket",
                "/tmp/a.sock",
                "--data-worker-socket",
                "/tmp/b.sock",
            ]),
        )
        .expect_err("mutually exclusive data sockets must fail");
        assert!(err.contains("mutually exclusive"), "{err}");

        // --data-namespace-prefix without a data socket must fail at parse time.
        let err = parse_args(
            "rvisor-worker",
            base.iter().chain(&["--data-namespace-prefix", "tenant"]),
        )
        .expect_err("--data-namespace-prefix without data socket must fail");
        assert!(err.contains("--data-namespace-prefix"), "{err}");

        // Empty paths and missing values must fail.
        for bad in [
            vec!["--data-socket"],
            vec!["--data-socket="],
            vec!["--data-worker-socket"],
            vec!["--data-worker-socket="],
            vec!["--data-namespace-prefix"],
            vec!["--data-socket=/tmp/a.sock", "--data-namespace-prefix="],
        ] {
            assert!(
                parse_args("rvisor-worker", base.iter().copied().chain(bad.clone())).is_err(),
                "expected error for {bad:?}"
            );
        }

        // Invalid prefix characters (whitespace, NUL, non-ASCII, punctuation) and overlong prefix.
        let too_long = "a".repeat(crate::worker::MAX_DATA_NAMESPACE_PREFIX_LEN + 1);
        for bad_prefix in [
            "bad space",
            "bad\0nul",
            "bad\tline",
            "bad$shell",
            "café",
            too_long.as_str(),
        ] {
            assert!(
                parse_args(
                    "rvisor-worker",
                    base.iter().chain(&[
                        "--data-worker-socket=/tmp/d.sock",
                        "--data-namespace-prefix",
                        bad_prefix,
                    ]),
                )
                .is_err(),
                "expected invalid prefix error for `{bad_prefix}`"
            );
        }

        // Exact max-length prefix succeeds.
        let max_ok = "a".repeat(crate::worker::MAX_DATA_NAMESPACE_PREFIX_LEN);
        assert!(
            parse_args(
                "rvisor-worker",
                base.iter().chain(&[
                    "--data-worker-socket=/tmp/d.sock",
                    "--data-namespace-prefix",
                    max_ok.as_str(),
                ]),
            )
            .is_ok()
        );
    }

    #[test]
    fn personality_image_build_extracts_and_forwards_rest() {
        let act = parse_args(
            "rvisor-worker",
            ["--personality", "image-build", "--socket", "/a"],
        )
        .expect("image-build personality");
        assert_eq!(
            act,
            CliAction::RunPersonality {
                personality: Personality::ImageBuild,
                args: vec!["--socket".into(), "/a".into()],
            }
        );
        assert_eq!(Personality::ImageBuild.name(), "image-build");
    }

    #[test]
    fn parse_tls_and_upgrade_handover_sock_flags() {
        let base = [
            "--control-plane",
            "127.0.0.1:7000",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            "/tmp/b",
            "--journal-dir",
            "/tmp/j",
        ];

        // Full TLS + handover socket parses cleanly.
        let act = parse_args(
            "rvisor-worker",
            base.iter().chain(&[
                "--tls-cert",
                "/etc/rvisor/worker.crt",
                "--tls-key=/etc/rvisor/worker.key",
                "--tls-trust-bundle",
                "/etc/rvisor/bundle.pem",
                "--tls-trust-domain",
                "rvisor.internal",
                "--tls-region=us-west",
                "--upgrade-handover-sock",
                "/run/rvisor/handover.sock",
            ]),
        )
        .expect("full tls and handover sock");
        match act {
            CliAction::RunWorker(cfg) => {
                assert_eq!(
                    cfg.tls,
                    Some(WorkerTlsConfig {
                        cert_path: PathBuf::from("/etc/rvisor/worker.crt"),
                        key_path: PathBuf::from("/etc/rvisor/worker.key"),
                        trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                        trust_domain: "rvisor.internal".into(),
                        region: "us-west".into(),
                    })
                );
                assert_eq!(
                    cfg.upgrade_handover_sock,
                    Some(PathBuf::from("/run/rvisor/handover.sock"))
                );
            }
            other => panic!("expected RunWorker, got {other:?}"),
        }

        // Partial TLS flags must fail closed.
        let tls_pairs = [
            ("--tls-cert", "/tmp/c.pem"),
            ("--tls-key", "/tmp/k.pem"),
            ("--tls-trust-bundle", "/tmp/b.pem"),
            ("--tls-trust-domain", "rvisor.internal"),
            ("--tls-region", "us-west"),
        ];
        for omit in 0..tls_pairs.len() {
            let mut args: Vec<&str> = base.to_vec();
            for (idx, (flag, val)) in tls_pairs.iter().enumerate() {
                if idx != omit {
                    args.push(flag);
                    args.push(val);
                }
            }
            let err = parse_args("rvisor-worker", args).expect_err("partial tls must fail");
            assert!(
                err.contains("partial TLS configuration"),
                "omit={omit} err={err}"
            );
        }

        // Empty values must fail closed.
        for (flag, _) in tls_pairs {
            let mut args: Vec<&str> = base.to_vec();
            args.push(flag);
            args.push("");
            let err = parse_args("rvisor-worker", args).expect_err("empty tls flag must fail");
            assert!(err.contains("must not be empty"), "flag={flag} err={err}");
        }

        let err = parse_args(
            "rvisor-worker",
            base.iter().chain(&["--upgrade-handover-sock="]),
        )
        .expect_err("empty --upgrade-handover-sock must fail");
        assert!(err.contains("must not be empty"), "err={err}");
    }
}
