#![forbid(unsafe_code)]

//! Autoscaler host, fleet signals, pure-function scaling policy & Wasm plugin seam,
//! cloud drivers (`StaticDriver`, `AwsDriver`), spot reclaim/rebalance/drain orchestration,
//! spot-aware rollout controller, and service/function replica-pool scaling (`rvisor-infra-autoscaler`).

pub mod azure_spot;
pub mod bursting;
pub mod cloud;
pub mod daemon;
pub mod des;
pub mod drain;
pub mod ec2_fleet;
pub mod error;
pub mod fleet_cloud;
pub mod fleet_core;
pub mod function_actuator;
pub mod function_discovery;
pub mod gcp_spot;
pub mod host;
pub(crate) mod http_util;
pub mod json;
pub mod membership_adapter;
pub mod policy;
pub mod pool_scaler;
pub mod reconcile;
pub mod region_blackout;
pub mod rollout;
pub mod shadow;
pub mod signals;
pub mod state_machine;

pub use azure_spot::{
    AzureAuthConfig, AzureEvictionPolicy, AzureHttpRequest, AzureHttpResponse, AzureHttpTransport,
    AzureSpotConfig, AzureSpotDriver, DEFAULT_AZURE_API_ENDPOINT, DEFAULT_AZURE_API_VERSION,
    DEFAULT_AZURE_IMDS_API_VERSION, DEFAULT_AZURE_IMDS_ENDPOINT, DEFAULT_AZURE_MAX_PRICE_USD,
    DEFAULT_AZURE_REQUEST_TIMEOUT, DEFAULT_AZURE_RESOURCE, DEFAULT_AZURE_TOKEN_SAFETY_MARGIN_MS,
    DEFAULT_AZURE_VMSS_PREFIX, StdHttpAzureTransport, build_compute_usages_url,
    build_delete_instance_url, build_imds_token_url, build_list_vms_url, build_vmss_create_body,
    build_vmss_create_url, classify_azure_error, derive_vmss_name, parse_compute_usages_response,
    parse_imds_token_response, parse_list_vms_page, parse_vmss_launch_response,
};
pub use bursting::{
    BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy, BurstingStats,
    DEFAULT_FAILURE_COOLDOWN_MS, DEFAULT_MAX_COST_MULTIPLIER_BPS, TierStats,
};
pub use cloud::{
    AWS_SPOT_DEFAULT_NOTICE_MS, AwsDriver, AwsDriverConfig, AwsTransport, ClockFn, CloudDriver,
    CloudEvent, CloudInstance, CloudInstanceId, HttpAwsTransport, HttpMethod, HttpRequest,
    HttpResponse, InstanceState, NoticeSource, RebalanceRecommendation, ReclaimNotice, SpotAction,
    StaticDriver, TerminationConfirmation, parse_eventbridge_event, parse_eventbridge_value,
    parse_imds_rebalance, parse_imds_spot_action,
};
pub use daemon::{
    AutoscalerCliConfig, AutoscalerDaemonHandle, CliAction, ControlAuthMode,
    DEFAULT_RECONCILE_INTERVAL_MS, DEFAULT_REGION, DEFAULT_TICK_INTERVAL_MS,
    DEFAULT_TLS_RELOAD_INTERVAL_SECS, DaemonStatusSnapshot, DriverCliOptions, DriverKind,
    MAX_HTTP_BODY_BYTES, RegionBlackoutStatusSnapshot, RolloutStatusSnapshot, TlsCliConfig,
    parse_args_from, usage_text,
};
pub use des::{
    DesScorecard, DesSimulator, InstanceClassProfile, LatencyRange, PolicyComparison,
    SimCloudProfile, SplitMix64, TraceEvent, TraceEventKind, WorkloadScenario, compare_policies,
};
pub use drain::{
    CommittedPass, CordonAck, DEFAULT_DRAIN_RESERVE_MS, DEFAULT_MIN_REBALANCE_PASS_INTERVAL_MS,
    DrainBackend, DrainConfig, DrainOrchestrator, DrainReport, DrainTrigger, DrainTriggerKind,
    ExposureBudget, HardLossTrigger, HostedJob, JobDrainDisposition, JobDrainOutcome,
    MaintenanceKind, MaintenanceNotice, PreemptionDemand, RebalanceOutcome, SnapshotUploadOutcome,
    SourceWorkerState, WorkerDrainLifecycle, WorkerDrainTarget,
};
pub use ec2_fleet::{
    AwsCredentials, AwsEc2FleetDriver, AwsSigV4Headers, DEFAULT_EC2_REQUEST_TIMEOUT,
    DEFAULT_LAUNCH_TEMPLATE_VERSION, DEFAULT_ON_DEMAND_ALLOCATION_STRATEGY,
    DEFAULT_SPOT_ALLOCATION_STRATEGY, EC2_API_VERSION, Ec2FleetConfig, Ec2HttpResponse,
    Ec2HttpTransport, StdHttpEc2Transport, build_create_fleet_params,
    build_describe_instances_params, build_terminate_instances_params, encode_form_params,
    parse_create_fleet_xml, parse_describe_instances_xml, parse_terminate_instances_xml,
    percent_encode_rfc3986, sign_ec2_post_request,
};
pub use error::AutoscalerError;
pub use fleet_cloud::{
    AmiCloudProvider, AmiMachineCatalogEntry, BareMetalHostSlot, BareMetalReservationDriver,
    CapacityType, Clock, CloudDriver as FleetCloudDriver, CloudError,
    CloudInstance as FleetCloudInstance, CloudQuota, FleetLaunchRequest, FleetLaunchResult,
    InstanceSpec, InsufficientCapacityError, MachineCatalogEntry, MachineProfile, ManualClock,
    NumaGeometry, ProviderInstanceState, QuotaLimit, SimulatedCloudDriver,
    SimulatedSpotInterruption, SystemClock, ami_arch_to_host_arch, host_arch_to_ami_str,
};
pub use fleet_core::{
    AutoscalerCore, AutoscalerCoreConfig, AutoscalerFleetError, AutoscalerTickReport, DemandBucket,
    DrainStarted, FleetDemandSnapshot, LeaseToken, QuotaShortfall, SingletonLeaseState,
    StartupReconciliationReport, TrackedWorker,
};
pub use function_actuator::{
    DEFAULT_FUNCTION_API_TIMEOUT, DEFAULT_FUNCTION_INTERVAL_MS, DEFAULT_FUNCTION_REFRESH_INTERVAL,
    FUNCTIONS_SCALE_PATH, FunctionApiClient, FunctionApiError, FunctionPoolActuator,
    FunctionPoolStatusEntry, FunctionPoolsStatusSnapshot, FunctionRoundReport,
    HttpFunctionApiClient, PoolApiStatus, RevisionReplicaStatus, ScaleFunctionRequest,
    ScaleQueueSample,
};
pub use function_discovery::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES, DiscoveredFunction,
    FUNCTIONS_DISCOVERY_PATH, FunctionDiscoveryClient, FunctionDiscoveryConfig,
    FunctionDiscoveryError, FunctionSyncReport, QueueBinding, function_pool_id,
    parse_functions_snapshot,
};
pub use gcp_spot::{
    DEFAULT_AZURE_PREEMPT_NOTICE_MS, DEFAULT_GCP_ENDPOINT, DEFAULT_GCP_NAME_PATTERN,
    DEFAULT_GCP_PREEMPT_NOTICE_MS, DEFAULT_GCP_REQUEST_TIMEOUT, GcpCredentials, GcpHttpResponse,
    GcpHttpTransport, GcpProvisioningModel, GcpSpotConfig, GcpSpotDriver, GcpTerminationAction,
    StdHttpGcpTransport, build_bulk_insert_body, build_bulk_insert_path,
    build_delete_instance_path, build_list_instances_path, derive_region_from_zone,
    parse_azure_scheduled_events, parse_bulk_insert_response, parse_gcp_preempted_metadata,
    parse_list_instances_response,
};
pub use host::{AutoscalerHost, CloudEventOutcome, ReconcileOutcome};
pub use json::{JsonValue, format_rfc3339_unix_ms, json_quote, parse_json, parse_rfc3339_unix_ms};
pub use membership_adapter::{
    MembershipAutoscalerClient, MembershipAutoscalerConfig, MembershipDrainBackend,
    gpu_classes_from_worker_record, membership_event_to_rollout_event,
    unix_deadline_to_relative_drain_ms, worker_record_to_drain_target,
    worker_record_to_rollout_state,
};
pub use policy::{
    ClassTraceEntry, MAX_PLUGIN_ACTIONS, MAX_PLUGIN_CLASSES, MAX_PLUGIN_FRAME_BYTES,
    MAX_PLUGIN_STRING_LEN, MAX_PLUGIN_TRACE_ENTRIES, SCALE_PLUGIN_ABI_VERSION, ScaleAction,
    ScaleDecision, ScalePluginAdapter, ScalePluginRuntime, ScalePolicy, ScaleReason, ScaleTrace,
    ShadowComparison, ShadowPolicyRunner, TargetBandConfig, TargetBandScalePolicy,
    decode_fleet_signals, decode_scale_decision, encode_fleet_signals, encode_scale_decision,
};
pub use pool_scaler::{
    DEFAULT_QUEUE_POLL_TIMEOUT, FunctionPoolTarget, FunctionQueueSource, MAX_POOL_WINDOW,
    PoolAutoscaler, PoolDecision, PoolLoad, PoolReason, PoolScaler, PoolScalerConfig, PoolSignals,
    PoolSpec, QueuePollBatch, QueueSignalPoller,
};
pub use region_blackout::{
    BPS_SCALE, DEFAULT_BLACKOUT_SPILLOVER_FACTOR_BPS, DEFAULT_DEGRADED_SCALE_CAP_BPS,
    DEFAULT_MAX_SPILLOVER_PER_TICK, DEFAULT_RECOVERING_SCALE_CAP_BPS, RegionBlackoutCloudGuard,
    RegionBlackoutScaler, RegionBlackoutStats, RegionHealthEntry, RegionScalerTransition,
    RegionScalingPolicy, RegionalLaunchPlan, SpilloverAllocation, SpilloverReason,
    plan_fleet_requests,
};
pub use rollout::{
    EventClassification, RolloutAction, RolloutConfig, RolloutController, RolloutPhase,
    RolloutStatus, RolloutSummary, WorkerEvent, WorkerRolloutState,
};
pub use signals::{
    CapacityPool, ClassSignals, FleetSignals, GpuClassSpec, HardwareProfile, Locality,
    LocalityTier, ShapeClassSpec,
};
pub use state_machine::{
    AttachLifecycleState, DrainReason, JobLifecycleState, NodeBinaryVersion, RegionLifecycleState,
    TransitionError, WorkerLifecycleState,
};
