#![forbid(unsafe_code)]

//! Per-machine worker bundle supervisor (`rvisor-worker`, Packages N4 and C6):
//! single-bundle personality dispatch, fast host probe, one-round-trip `join`,
//! batched `spawn` with independent per-item admission/readiness replies,
//! `LeaderTerm`/`LeaseTerm`/`PlacementEpoch` fencing, monotonic lease renewal
//! and self-fencing, batched telemetry with per-shard placement watermarks,
//! spot exposure accounting and snapshot/pass handling, IMDSv2 reclaim and
//! rebalance polling, pre-started idle warden pooling, cancellation tombstones,
//! termination routing, drain handling, cross-swath TLS/GPU hooks, and
//! restart-surviving atomic journal.

// Link `rvisor-blob` and `rvisor-ring` into the worker bundle; daemon personality
// crates (`rvisor-worker-pager`, `rvisor-worker-switch`, `rvisor-worker-data`,
// `rvisor-warden-gpuio`) are invoked directly from `cli::main_entry`.
use rvisor_ring as _;

pub mod attach_ticket;
pub mod bare;
pub mod bucket_mounts;
pub mod cgroup;
pub mod cli;
pub mod console;
pub mod drain_control;
pub mod exposure;
pub mod family_hook;
pub mod gpu_broker;
pub mod hooks;
pub mod image_build;
pub mod imds;
pub mod job_series;
pub mod journal;
pub mod live_upgrade;
pub mod mtls;
pub mod net;
pub mod pager_hook;
pub mod peer_auth;
pub mod pool;
pub mod probe;
pub mod stage_trace;
pub mod supervisor;
pub mod svid_renew;
pub mod telemetry;
pub mod vivid;
pub mod wire;
pub mod worker;

pub use bucket_mounts::{
    BucketCredentialResolver, BucketMountError, CloudBucketCredentials, CloudBucketMountSpec,
    MAX_MOUNT_PATH_BYTES, MAX_SECRET_NAME_LEN, StaticBucketCredentialResolver,
    resolve_bucket_grant, resolve_bucket_grants, validate_mount_path,
};
pub use cgroup::{
    CgroupPolicy, CgroupSeriesFds, CgroupSeriesSample, CgroupTelemetrySample, CgroupV2Hook,
    DEFAULT_WARDEN_MEMORY_RESERVE_MIB, EnabledControllers, PsiLine, PsiMetrics,
    SERIES_READ_BUF_LEN, detect_delegated_cgroup_root, job_cgroup_dir_name,
    parse_cpu_stat_usage_usec, parse_psi_pressure, read_cgroup_telemetry,
};
pub use cli::{
    CliAction, Personality, VividConfig, WorkerConfig, WorkerTlsConfig, WorkerTomlConfig,
    load_worker_toml, main_entry, parse_args, parse_worker_toml,
};
pub use drain_control::{DrainChangeHook, DrainControl, DrainSnapshot, dispatch_drain_command};
#[cfg(unix)]
pub use drain_control::{DrainControlServer, send_drain_command};
pub use exposure::{
    DEFAULT_INITIAL_DRAIN_RATE_BPS, ExposureConfig, ExposureTracker, JobExposureEntry,
    LocalSnapshotBackend, SnapshotBackend, SnapshotExecution, SnapshotTask,
    WARDEN_GPU_SNAPSHOT_MAX_TIMEOUT, WARDEN_GPU_SNAPSHOT_MS_PER_MIB, WARDEN_SNAPSHOT_TIMEOUT,
    WardenSnapshotBackend, is_not_checkpointable_error, warden_snapshot_timeout,
};
pub use family_hook::{DEFAULT_SNAPSHOT_LEASE_TTL_MS, FamilyHookStats, FamilyRegistrySnapshotHook};
pub use gpu_broker::{
    ACCESS_MKNOD, ACCESS_READ, ACCESS_WRITE, AdoptedGpuBroker, BrokerAdoptionReport,
    DEFAULT_BROKER_READY_TIMEOUT, DeviceCgroupFactory, DeviceCgroupHandle, DeviceRule,
    GpuBrokerConfig, GpuBrokerError, GpuBrokerHandle, GpuBrokerManager, LinuxDeviceCgroupFactory,
    OrphanCleanupOutcome, PersistedGpuBrokerRecord, WardenGpuFlags, format_nvidia_gpu_spec,
    is_broker_alive, resolve_nvidia_driver_profile,
};
pub use hooks::{
    BlobSpecValidator, DefaultGpuCleanupAdapter, EgressProxyBackend, EgressSecretBinding,
    EgressSecretHookError, EgressSecretMode, EgressSecretProxyHook, GpuBrokerCleaner,
    GpuCleanupHook, GpuCleanupReason, GpuCleanupReport, GpuScrubAdapter, GpuSlotState,
    IMAGE_BUILD_SPEC_MAGIC, JobLifecycleHook, JobSpawnContext, MAX_SPEC_ENVELOPE_REFS,
    PersistedGpuScrubAdapter, PreparedSandboxEgress, PreparedSandboxSecrets,
    ReadOnlyLocalDirSpecValidator, RedactedKeyMaterial, SealedSpawnSecretsError,
    SnapshotCommitEvent, SnapshotCommittedHook, SpecValidatorHook, TlsKeyId, TlsSignError,
    TlsSignRateLimit, TlsSignatureScheme, TlsSignerBackend, TlsSignerHook, WorkerHooks,
    is_image_build_spec_envelope, prepare_sealed_spawn_secrets, validate_sealed_spawn_secrets,
    validate_tls13_server_verify_payload,
};
pub use image_build::{
    CancellableStepRunner, ImageBuildConfig, ImageBuildError, ImageBuildJobRunner,
    ImageBuildOutcome, ImageBuildStats, MAX_IMAGE_BUILD_SPEC_BYTES, StepNetwork, StepSandbox,
    StepSandboxError, StepSandboxExit, StepSandboxRequest, WardenStepSandbox,
    exit_record_for_build,
};
pub use imds::{
    DEFAULT_IMDS_POLL_INTERVAL_MS, ImdsClient, ImdsConfig, ImdsEndpoint, ImdsError,
    ImdsPollOutcome, RebalanceNotice, ReclaimNotice,
};
pub use job_series::{
    AttemptSeries, JobSeriesStore, SERIES_EXITED_RETENTION, SERIES_MAX_EXITED, SERIES_MAX_POINTS,
    SERIES_POINT_INTERVAL, SeriesClock, SeriesColumns, SeriesRead,
};
#[cfg(unix)]
pub use live_upgrade::{
    AdoptedHandoverJob, CommittedWorkerHandover, HandoverReconciliation, ReceivedWorkerHandover,
    StandbyHandoverSession, reconcile_committed_handover, recv_handover, recv_handover_ack,
    recv_worker_handover, send_handover, send_handover_ack, send_handover_request,
};
pub use live_upgrade::{
    DeadHandoverJob, DeadHandoverJobReason, GpuHandoverAdoptionSummary, HANDOVER_ACK_MAGIC,
    HANDOVER_ENVELOPE_MAGIC, HANDOVER_FORMAT_VERSION, HandoverAck, HandoverEnvelope,
    HandoverJobRecord, JobRunLayout, MAX_FDS_PER_BATCH, MAX_HANDOVER_FDS, MAX_HANDOVER_JOBS,
    UpgradeError, WardenBinaryResolver, WorkerNetHandoverOutcome, WorkerUpgradeCoordinator,
    WorkerUpgradeState, adopt_handover_gpu_state, format_job_dir_name, handover_job_ids,
    parse_job_dir_name, scan_job_run_dirs,
};
pub use net::{
    BoundWorkerNet, EgressUplinkMode, NetConfig, StandbyNetPrepareFault, StandbyWorkerNet,
    SwitchReadyInfo, WorkerNet, parse_switch_ready_line,
};
pub use pager_hook::PagerLifecycleHook;
pub use pool::{PrestartedWarden, WardenPool, WardenPoolConfig};
pub use probe::{
    ProbeOptions, detect_gpu_classes, probe_gpu_classes_from_inventory,
    probe_gpu_classes_from_root, probe_host,
};
pub use supervisor::MAX_COLD_BOOT_SPEC_BYTES;
pub use telemetry::{
    JobActivityTracker, TelemetrySnapshotInput, WatermarkTracker, WorkerLocality,
    build_telemetry_batch,
};
pub use worker::{
    DEFAULT_DATA_NAMESPACE_PREFIX, JoinTrace, MAX_DATA_NAMESPACE_PREFIX_LEN, ReclaimDrainReport,
    WardenDataConfig, WardenDataEndpoint, WorkerShared, format_data_namespace,
    join_request_frame_version, validate_data_namespace_prefix, warden_data_args,
};
