#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::print_stderr, clippy::print_stdout, clippy::dbg_macro)
)]

//! Scheduler host, Repo Rule 6 generated built-in filter stages, 64-byte/worker columnar SoA
//! table, per-shard watermark-reconciled reservations, sticky restore affinity,
//! Netfilter-style placement hook chains, cross-region blackout coordination,
//! and Wasmtime WebAssembly plugin host.
//!
//! Supports both:
//! - **Embedded colocated log mode** (default when `--log` is omitted): opens a
//!   durable [`rvisor_infra_log::ShardLog`] wrapped in [`rvisor_infra_log::SharedShardLog`]
//!   and multiplexes worker (`"RVSP"`) and log client (`"RVSC"`) connections on `--listen`.
//! - **Standalone log mode** (`--log <host:port>`): connects to an external
//!   `rvisor-infra-log` server over `"RVSC"` while serving workers (`"RVSP"`) on `--listen`.

pub mod admission_policy;
pub mod batch;
pub mod billing;
pub mod blackout;
pub mod bursting;
pub mod constraint_hooks;
mod diagnostics;
pub mod filter;
pub mod gang;
pub mod gpu_class;
pub mod hook_chain;
mod log_handle;
pub mod membership_bridge;
pub mod mtls;
pub mod plugin;
pub mod region_fallback;
pub mod reservations;
mod scheduler;
pub mod stages;
pub mod table;
pub mod wire;

pub use admission_policy::{
    AmiCatalogFilterHook, CatalogScoredWorker, HookPriority, JobPlacementRequirements,
    JoinAdmissionError, RequirementsResolveError, ResolvedPlacementRequirements,
    VerifiedWorkerProfile, WorkerCatalogSnapshot, WorkerJoinAdmissionPolicy, ami_str_to_host_arch,
    compute_catalog_worker_score, host_arch_to_ami_str,
};

pub use batch::{
    BATCH_FLEET_HEADROOM_PERCENT, BatchBacklog, DEFAULT_MEMBERSHIP_SHARD_PROBE_LIMIT,
    DEFAULT_MEMBERSHIP_SHARD_REFRESH_INTERVAL, DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT, FleetRoom,
    MAX_BATCH_DEFER_MS, batch_promote_at, discover_membership_shard_count,
    discover_membership_shard_count_with_mtls, effective_batch_room_shards,
};
pub use billing::{
    ActiveBilledJob, BillingRateCard, DEFAULT_BILLING_DICT, DEFAULT_BILLING_NAMESPACE,
    DEFAULT_QUOTA_GRACE_MS, DataClientQuotaBackend, HeartbeatBillingReport, InMemoryQuotaBackend,
    PreemptionAction, QUOTA_EXHAUSTED_REASON, QuotaAdmissionDenied, QuotaBillingConfig,
    QuotaBillingEnforcer, QuotaDebitBackend, QuotaDebitError, compute_heartbeat_debit,
    heartbeat_debit_id, tenant_account_key,
};
pub use blackout::{
    BlackoutAction, BlackoutConfigError, BlackoutHoldReason, BlackoutJobSpec, BlackoutPlan,
    BlackoutStats, RegionBlackoutCoordinator, RegionPeerConfig, ReplicationGroup,
};
pub use bursting::{
    BPS_SCALE, ConstraintError, DEFAULT_DISK_MIB, DEFAULT_MAX_OBSERVATIONS, EqPeakHoldEstimator,
    FeasibilityReject, JobPlacementConstraints, MIN_RAM_MIB, MIN_VCPUS_MILLIS, ObservationRing,
    OomCandidate, OomContext, OomEvictionDecision, OomPolicyConfig, TrackedJobUsage, UsageEstimate,
    UsageEstimator, UsageObservation, WorkerCapacityLedger, WorkerHardwareProfile,
    WorkerLedgerSnapshot, WorkerOomCore, is_oom_eviction_allowed,
};
pub use constraint_hooks::{
    AmiRolloutVersionHook, GpuAffinityScarcityHook, MachinePerfTierHook, ProductionPlacementConfig,
    RegionLocalityHook, SensitiveNumaPoolHook, WorkerHardwareIndex, WorkerPlacementMeta,
    build_production_placement_chain, perf_score_to_milli,
};
pub use filter::{
    AffinityTier, BUILTIN_STAGES, BuiltinPolicy, FilterReject, MIN_ARM64_USER_VA_BITS,
    MIN_X86_64_USER_VA_BITS, PlacementCandidate, REQUIRED_PAGE_SIZE_BYTES, StageContext, StageSpec,
    candidate_matches_gpu_requirement, check_host_guardrails, classify_affinity,
    compute_placement_score, deterministic_tie_breaker, filter_candidate,
    filter_candidate_with_vivid_view, resolve_sticky_target, run_builtin_stages, select_worker,
    select_worker_with_gpu_requirement,
};
pub use gang::{
    GangFateAction, GangMemberAssignment, GangMemberReq, GangPlanOutcome, GangPlanRequest,
    GangRejectReason, GangSolver, evaluate_member_exit, topology_matches_job, topology_score,
};
pub use gpu_class::{
    GpuClassId, GpuClassInterner, GpuClassRequirement, WorkerGpuSlot, gpu_model_matches,
    is_gpu_slot_checkpointable,
};
pub use hook_chain::{
    BuiltinOomFallback, BuiltinPlacementFallback, BurstPlacementContext, ChainEvalOutcome,
    ChainSwapError, ChainSwapReceipt, DEFAULT_POKC_K, DEFAULT_WASM_HOOK_FUEL, Guardrail, Hook,
    HookChain, HookChainHandle, HookVerdict, MAX_WASM_HOOK_MEMORY_BYTES, NoopGuardrail,
    OomProtectionGuardrail, PlacementHardGuardrail, TerminalFallback, WasmHook, WasmHookError,
    build_wasm_hook_infinite_loop, build_wasm_hook_never_match, build_wasm_hook_select_constant,
};
pub use membership_bridge::{
    MembershipBridgeConfig, MembershipBridgeHandle, MembershipBridgeStats, MembershipSource,
    MembershipWorkerBridge, MembershipWorkerSink, SnapshotReconcileSummary,
    membership_locality_to_worker_locality,
};
pub use mtls::{
    DEFAULT_SCHEDULER_MTLS_TIMEOUT, SchedulerMtlsConfig, SchedulerMtlsError, SchedulerMtlsListener,
    VerifiedSchedulerPeer, VerifiedWorkerPeer, WorkerMtlsConnector,
};
pub use plugin::{
    BatchDecisionTrace, BatchMemoryLayout, BatchPlacementRequest, BatchPlacementResult,
    CompiledPlugin, DECISION_TRACE_SCHEMA_VERSION, DEFAULT_FUEL_BUDGET, FallbackReason,
    MAX_PLUGIN_MEMORY_BYTES, PLUGIN_ABI_VERSION, PlacementDecision, PluginError, PluginHost,
    PluginHostConfig, PluginInstance, RecordedBatch, RecordedWorker, ReplayDecodeError,
    RequestDecisionTrace, ShadowDiffReport, ShadowMetrics, ShadowRequestDiff, StageRejectionCounts,
    TraceDecodeError, build_hostile_bypass_wasm, build_infinite_loop_wasm, build_oom_plugin_wasm,
    build_pack_plugin_wasm, build_spread_plugin_wasm, builtin_pack_plugin, builtin_spread_plugin,
    compare_replay, place_batch_native, replay_batch_with_plugin, shared_wasmtime_engine,
};
pub use region_fallback::{
    FallbackAttempt, FallbackDecision, MAX_ORDERED_REGIONS, MultiRegionFallbackPlanner,
    RegionFallbackStats, RegionPlacementDemand, RegionPreference, RegionPreferenceError,
    RegionSkipReason, pack_region_shard_id,
};
pub use reservations::{
    ReservationTracker, ShardReservation, ShardWatermark, TelemetryReconcileOutcome,
    WorkerReservedTotals, WorkerTelemetryBatch,
};
pub use scheduler::{
    CancelPlacementOutcome, DEFAULT_FENCE_MARGIN_MS, DEFAULT_LEASE_DURATION_MS,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_TELEMETRY_INTERVAL_MS, JobActivitySink, LogMode,
    MAX_LEASE_DURATION_MS, MAX_REFUSED_JOBS_HISTORY, MAX_SPAWN_BATCH_ITEMS, RefusalKind,
    SchedulerConfig, SchedulerServer, SpawnBuildError, UnsupportedJobKind, build_spawn_item,
    validate_schedulable_kind,
};
pub use table::{
    DEFAULT_JOIN_SHAPE_CLASS, MAX_REMEMBERED_LOCALITIES, REGION_FLAG_DRAINING,
    REGION_FLAG_HOST_ELIGIBLE, REGION_FLAG_RECLAIMABLE, SoaColumnOffsets,
    WORKER_SOA_MUTABLE_STRIDE_BYTES, WORKER_SOA_STRIDE_BYTES, WorkerHostMeta, WorkerLocality,
    WorkerRow, WorkerTable,
};
