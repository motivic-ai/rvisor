#![forbid(unsafe_code)]

//! Zero-dependency Rust client SDK for the rvisor HTTP API v1 (Issue #4 contract).
//!
//! # Environment Configuration
//!
//! - `RVISOR_API_URL` (fallbacks: `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`)
//! - `RVISOR_API_KEY` (optional; sent as `Authorization: Bearer <key>`), or `RVISOR_API_KEY_FILE`
//!   naming a file that holds it
//! - `RVISOR_RPC_URL` (optional `rvrp://host:port` or `rvrps://host:port`), with
//!   `RVISOR_RPC_CA_CERT` (PEM file) and `RVISOR_RPC_SERVER_NAME` for `rvrps://`
//!
//! # Transport
//!
//! Sandbox create/get/list/terminate, `PING`, and `StreamExec` go over `rvisor-rpc` (`RVRP` v2)
//! when an RPC URL is configured (either `RVISOR_RPC_URL` or an `rvrp://` base URL). Everything
//! else (`/healthz`, workers, frontend, aliases, tenants, ingress, exec/snapshot/fork) and servers
//! without RVRP use HTTP/1.1 with pooled keep-alive connections. See `BENCHMARKS.md`.

pub mod client;
pub mod console;
pub mod cron;
pub mod error;
pub mod functions;
mod http;
pub mod ingress_certs;
pub mod json;
pub mod registry;
mod rpc;
pub mod tunnels;
pub mod types;
pub mod workflows;

pub use client::{
    Client, ClientConfig, read_api_key_file, resolve_api_key_from_env, resolve_api_key_with,
    resolve_api_url_from_env, resolve_api_url_with,
};
pub use console::{
    AttachOptions, ConsoleEvent, ConsoleExit, ConsoleSession, ConsoleWriter, SandboxOutput,
};
pub use cron::{
    CreateCronTriggerRequest, CronTrigger, CronTriggerList, DeleteCronTriggerResponse,
    MAX_CRON_EXPR_LEN, MAX_CRON_TARGET_LEN, MAX_TRIGGER_NAME_LEN, UpdateCronTriggerRequest,
    validate_cron_trigger_name,
};
pub use error::{Error, Result};
pub use functions::{
    CreateFunctionPoolRequest, DeleteFunctionPoolResponse, FunctionPool, FunctionPoolList,
    FunctionQueueSample, FunctionRevision, FunctionRevisionStatus, FunctionStatus,
    MAX_FUNCTION_NAME_LEN, MAX_SCALE_WINDOW_MS, RetireFunctionRevisionResponse,
    ScaleFunctionRequest, ScaleFunctionResponse, UpdateFunctionPoolRequest, validate_function_name,
};
pub use ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
};
pub use json::{JsonNumber, JsonObject, JsonValue, parse_json, write_escaped_string};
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
pub use tunnels::{
    DeleteTunnelResponse, MAX_TUNNELS_PER_SANDBOX, Tunnel, TunnelAuth, TunnelCurrent,
    TunnelGenerationCurrent, TunnelInfo, TunnelList, TunnelToken, validate_tunnel_id,
    validate_tunnel_port,
};
pub use types::{
    AliasBinding, AliasListResponse, ApiDeletedSnapshot, ApiKeyMetadata, ApiVersionInfo,
    CreateMode, CreateSandboxRequest, CreateTenantRequest, CustomDomainRecord, DeleteAliasResponse,
    DeleteIngressRouteResponse, ENV_API_KEY, ENV_API_KEY_FILE, ENV_API_URL, ENV_GATEWAY_URL,
    ENV_PLATFORM_GATEWAY_URL, ENV_RPC_CA_CERT, ENV_RPC_SERVER_NAME, ENV_RPC_URL, ExecRequest,
    ExecResponse, ForkRequest, FrontendQuotasResponse, FrontendSandboxItem,
    FrontendSandboxResponse, FrontendSandboxesResponse, FrontendSandboxesSummary,
    FrontendWorkersResponse, FrontendWorkersSummary, HealthResponse, IngressLookupResponse,
    IngressRouteRecord, IssuedApiKey, IssuedServiceToken, RevokedServiceToken, SandboxExit,
    SandboxInfo, ServiceAuthMode, ServiceTokenList, ServiceTokenMetadata, ServiceTokenScope,
    ShardQuotaUsage, SnapshotMode, SnapshotRequest, SnapshotResponse, TenantQuotaSnapshot,
    TenantRecord, TerminateOutcome, TerminateResponse, TierQuotaConfig, TierQuotaUsage,
    UpsertIngressRouteRequest, WaitOptions, WorkerInfo, attach_ticket_request_to_json,
    attach_ticket_response_from_json, create_mode_str, decode_hex, encode_hex, exit_reason_str,
    generate_request_id, job_runtime_str, job_tier_str, parse_create_mode, parse_digest,
    parse_exit_reason, parse_job_id, parse_job_runtime, parse_job_tier, parse_kv_lines,
    parse_preemption_outcome, parse_request_id, preemption_outcome_str, validate_path_segment,
    validate_snapshot_manifest_digest,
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
