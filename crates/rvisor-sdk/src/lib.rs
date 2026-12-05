#![forbid(unsafe_code)]

//! Rust client SDK for the rvisor control-plane API.
//!
//! # Environment Configuration
//!
//! - `RVISOR_API_URL` (public HTTP API base URL serving `/v1/*`)
//! - `RVISOR_INTERNAL_URL` (internal admin HTTP API base URL serving `/internal/v1/*`)
//! - `RVISOR_API_KEY` (optional; sent as `Authorization: Bearer <key>`), or `RVISOR_API_KEY_FILE`
//!   naming a file that holds it
//! - `RVISOR_RPC_URL` (optional `rvrp://host:port` or `rvrps://host:port`), with
//!   `RVISOR_RPC_CA_CERT` (PEM file) and `RVISOR_RPC_SERVER_NAME` for `rvrps://`

pub mod admin;
pub mod billing;
pub mod buckets;
pub mod client;
pub mod console;
pub mod cron;
pub mod error;
pub mod exec_handle;
pub mod fs;
pub mod functions;
pub use rvisor_rpc::http_wire as generated;
pub mod groups;
mod http;
pub mod ingress_certs;
pub(crate) mod json;
pub mod registry;
mod rpc;
pub mod secrets;
pub mod tunnels;
pub mod types;
pub mod workflows;

pub use admin::AdminClient;
pub use billing::{
    BillingDebitEntry, BillingLedgerQuery, BillingLedgerResponse, BillingUsageQuery,
    BillingUsageSummary,
};
pub use buckets::{BucketMountMode, BucketProvider, CloudBucketMount};
pub use client::{
    Client, ClientConfig, Sandbox, read_api_key_file, resolve_api_key_from_env,
    resolve_api_key_with, resolve_api_url_from_env, resolve_api_url_with,
    resolve_internal_url_from_env, resolve_internal_url_with,
};
pub use console::{
    AttachOptions, ConsoleEvent, ConsoleExit, ConsoleSession, ConsoleWriter, SandboxOutput,
};
pub use cron::{
    CreateCronTriggerRequest, CronTrigger, CronTriggerList, DeleteCronTriggerResponse,
    MAX_CRON_EXPR_LEN, MAX_CRON_TARGET_LEN, MAX_TRIGGER_NAME_LEN, UpdateCronTriggerRequest,
    validate_cron_trigger_id, validate_cron_trigger_name,
};
pub use error::{Error, Result};
pub use exec_handle::{
    ExecEventStream, ExecHandle, ExecKillResponse, ExecOutputRequest, ExecOutputResponse,
    ExecStartRequest, ExecStartedResponse, ExecStateKind, ExecStatusResponse, ExecStreamEvent,
    ExecStreamKind, MAX_EXEC_BUFFER_BYTES, validate_exec_signal,
};
pub use fs::{
    FsDirEntry, FsFileKind, FsLsOptions, FsLsResponse, FsMkdirRequest, FsMvRequest, FsOpResponse,
    FsReadOptions, FsRmOptions, FsStat, FsStatOptions, FsWatchEvent, FsWatchEventKind,
    FsWatchOptions, FsWatchStream, FsWriteOptions, MAX_FS_PATH_BYTES, SandboxFs, validate_fs_path,
};
pub use functions::{
    CreateFunctionPoolRequest, DeleteFunctionPoolResponse, FunctionAdmissionResponse, FunctionPool,
    FunctionPoolList, FunctionQueueSample, FunctionRevision, FunctionRevisionStatus,
    FunctionStatus, InternalFunctionPool, InternalFunctionPoolList, MAX_FUNCTION_NAME_LEN,
    MAX_SCALE_WINDOW_MS, RetireFunctionRevisionResponse, ScaleFunctionRequest,
    ScaleFunctionResponse, UpdateFunctionPoolRequest, validate_function_name,
};
pub use groups::{
    CreateJobGroupRequest, DEFAULT_GROUP_MASTER_PORT, DeleteJobGroupResponse, GpuAffinitySpec,
    GpuInterconnectTier, GroupFateSharing, GroupLocality, GroupPlacementMode, JobGroupInfo,
    JobGroupListResponse, JobGroupMember, MAX_GROUP_WORLD_SIZE, group_master_addr,
    group_member_alias, group_rendezvous_env, is_valid_group_name, validate_group_id,
};
pub use ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
};
pub use registry::RegistryClient;
pub use rpc::is_rpc_url;
pub use rvisor_protocol::constraints::{
    AttachKind, AttachTargetKind, AttachTicketRequest, AttachTicketResponse, ConstraintError,
    GpuRequirement, GuestArch, GuestOs, JobSchedulingConstraints, LogicalRegion, ResourceRange,
    VERSION_ENDPOINT_PATH, X_RVISOR_BINARY_VERSION_HEADER,
};
pub use rvisor_protocol::{
    Attempt, BINARY_VERSION, BINARY_VERSION_TAG, DEFAULT_EXEC_TIMEOUT_MS, Digest, ExitReason,
    JobId, JobRuntime, JobTier, MAX_EXEC_TIMEOUT_MS, PlacementEpoch, PreemptionOutcome, RequestId,
    ShapeClassId, WorkerId, WorkerIdText, format_worker_id, parse_worker_id,
};
pub use rvisor_rpc::edge::{ExecStreamChunk, ExecStreamRequest};
pub use secrets::{
    ListSecretsQuery, MAX_SECRET_NAME_LEN, PutSecretRequest, SecretListResponse, SecretMetadata,
    SecretMount, SecretMountMode, SecretSubstitutionScope, validate_secret_host,
    validate_secret_name,
};
pub use tunnels::{
    DeleteTunnelResponse, MAX_TUNNELS_PER_SANDBOX, Tunnel, TunnelAuth, TunnelCurrent,
    TunnelGenerationCurrent, TunnelInfo, TunnelList, TunnelToken, validate_tunnel_id,
    validate_tunnel_port,
};
pub use types::{
    AliasBinding, AliasListResponse, ApiKeyMetadata, ApiVersionInfo, CreateSandboxRequest,
    CreateTenantRequest, CustomDomainRecord, DeleteAliasResponse, DeleteIngressRouteResponse,
    DeleteResponse, ENV_API_KEY, ENV_API_KEY_FILE, ENV_API_URL, ENV_INTERNAL_URL, ENV_RPC_CA_CERT,
    ENV_RPC_SERVER_NAME, ENV_RPC_URL, ExecRequest, ExecResponse, ExecResult, ForkRequest,
    HealthResponse, HealthStatus, IngressLookupResponse, IngressRouteRecord, IssuedApiKey,
    IssuedServiceToken, ListSandboxesQuery, MAX_FALLBACK_REGIONS, PublicQuotasResponse,
    PublicTierQuotaUsage, ResumeSandboxRequest, RevokedServiceToken, SandboxExit, SandboxInfo,
    SandboxListResponse, SandboxesSummary, SchedulingConstraints, ServiceAuthMode,
    ServiceTokenList, ServiceTokenMetadata, ServiceTokenScope, ShardQuotaUsage, Snapshot,
    SnapshotMode, SnapshotRequest, SnapshotResponse, TenantQuotaSnapshot, TenantRecord,
    TerminateOutcome, TerminateResponse, TierQuotaConfig, TierQuotaUsage,
    UpsertIngressRouteRequest, VersionInfo, WaitOptions, WorkerInfo, decode_hex, encode_hex,
    exit_reason_str, generate_request_id, job_runtime_str, job_tier_str, parse_digest,
    parse_exit_reason, parse_job_id, parse_job_runtime, parse_job_tier, parse_preemption_outcome,
    parse_request_id, preemption_outcome_str, validate_path_segment, validate_regions,
    validate_snapshot_id,
};
pub use workflows::{
    ClaimWorkflowRunnerRequest, CreateWorkflowRequest, DEFAULT_WORKFLOW_MAX_RETRIES,
    DEFAULT_WORKFLOW_TIMEOUT_MS, DeleteWorkflowResponse, MAX_DESCRIPTION_LEN,
    MAX_ENTRY_FUNCTION_LEN, MAX_IDEMPOTENCY_KEY_LEN, MAX_RUN_ID_LEN, MAX_STEP_ERROR_LEN,
    MAX_STEP_KEY_LEN, MAX_STEPS_PER_RUN, MAX_WORKFLOW_NAME_LEN, MAX_WORKFLOW_RETRIES,
    MAX_WORKFLOW_TIMEOUT_MS, OUTPUT_DIGEST_HEX_LEN, PatchWorkflowRequest,
    RecordWorkflowStepRequest, StartWorkflowRunRequest, WorkflowDefinition, WorkflowListResponse,
    WorkflowRun, WorkflowRunListResponse, WorkflowRunStatus, WorkflowStepCheckpointResponse,
    WorkflowStepRecord, WorkflowStepStatus, validate_description, validate_entry_function,
    validate_idempotency_key, validate_output_digest, validate_run_id, validate_step_error,
    validate_step_key, validate_steps_spec, validate_workflow_name, validate_workflow_retries,
    validate_workflow_timeout_ms,
};
