#![forbid(unsafe_code)]

//! Zero-dependency Rust client SDK for the rvisor HTTP API v1 (Issue #4 contract).
//!
//! # Environment Configuration
//!
//! - `RVISOR_API_URL` (fallbacks: `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`)
//! - `RVISOR_API_KEY` (optional; sent as `Authorization: Bearer <key>`)
//!
//! # Transport
//!
//! Uses a lightweight HTTP/1.1 client over `std::net::TcpStream` with pooled keep-alive
//! connections by default (see `BENCHMARKS.md` for loopback measurements comparing keep-alive
//! connection reuse against fresh connections per request).

pub mod client;
pub mod console;
pub mod error;
mod http;
pub mod json;
pub mod types;

pub use client::{
    Client, ClientConfig, resolve_api_key_from_env, resolve_api_key_with, resolve_api_url_from_env,
    resolve_api_url_with,
};
pub use console::{
    AttachOptions, ConsoleEvent, ConsoleExit, ConsoleSession, ConsoleWriter, SandboxOutput,
};
pub use error::{Error, Result};
pub use json::{JsonNumber, JsonObject, JsonValue, parse_json, write_escaped_string};
pub use rvisor_protocol::{
    Attempt, CreateMode, Digest, ExitReason, JobId, JobTier, PlacementEpoch, PreemptionOutcome,
    RequestId, ShapeClassId, WorkerId,
};
pub use types::{
    AliasBinding, AliasListResponse, ApiKeyMetadata, CreateSandboxRequest, CreateTenantRequest,
    CustomDomainRecord, DeleteAliasResponse, DeleteIngressRouteResponse, ENV_API_KEY, ENV_API_URL,
    ENV_GATEWAY_URL, ENV_PLATFORM_GATEWAY_URL, ExecRequest, ExecResponse, ForkRequest,
    FrontendQuotasResponse, FrontendSandboxItem, FrontendSandboxResponse,
    FrontendSandboxesResponse, FrontendSandboxesSummary, FrontendWorkersResponse,
    FrontendWorkersSummary, HealthResponse, IngressLookupResponse, IngressRouteRecord,
    IssuedApiKey, SandboxExit, SandboxInfo, ShardQuotaUsage, SnapshotMode, SnapshotRequest,
    SnapshotResponse, TenantQuotaSnapshot, TenantRecord, TerminateOutcome, TerminateResponse,
    TierQuotaConfig, TierQuotaUsage, UpsertIngressRouteRequest, WaitOptions, WorkerInfo,
    create_mode_str, decode_hex, encode_hex, exit_reason_str, format_job_id, generate_request_id,
    job_tier_str, parse_create_mode, parse_digest, parse_exit_reason, parse_job_id, parse_job_tier,
    parse_kv_lines, parse_preemption_outcome, parse_request_id, preemption_outcome_str,
    validate_path_segment,
};
