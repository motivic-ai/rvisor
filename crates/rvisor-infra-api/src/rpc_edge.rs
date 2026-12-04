//! Production `rvisor-rpc` (`RVRP`) binary SDK edge handler for `rvisor-infra-api` (Issue #98).
//!
//! Shares the exact same [`ApiState`], multi-shard `LogBackend`, [`TenantRegistry`],
//! [`TenantAliasDirectory`], and direct worker terminate path as HTTP/1.1 `/v1/sandboxes`
//! with fail-closed multi-tenant authentication, domain-separated `RequestId` deduplication,
//! per-tier rate/quota enforcement, strict deadline bounding, and bounded bidirectional
//! `StreamExec`.
//!
//! ## Dispatch Model (`RvrpServer` per-method inline vs streaming)
//! - `METHOD_CREATE_SANDBOX`, `METHOD_RESTORE_SANDBOX`, `METHOD_GET_SANDBOX`, and
//!   `METHOD_LIST_SANDBOXES` run inline
//!   on the connection's `mio` event loop (`handle_unary`, zero thread spawn) for minimal
//!   steady-state unary latency. Note that `CreateSandbox` with `wait_ready: true` blocks
//!   while waiting for placement/readiness up to `min(call_deadline, default_wait_timeout_ms)`;
//!   multiplexed callers expecting long readiness waits on a shared `ClientConn` should set
//!   a tight `CallOptions::deadline` or use a dedicated connection to avoid head-of-line
//!   blocking sibling streams on that connection.
//! - `METHOD_TERMINATE_SANDBOX`, `METHOD_SNAPSHOT_SANDBOX` and `METHOD_STREAM_EXEC` return
//!   `true` from `is_streaming`
//!   so `RvrpServer` dispatches them on dedicated per-stream handler threads (`handle_stream`).
//!   Moving `METHOD_TERMINATE_SANDBOX` off the event loop prevents placement-wait or direct
//!   worker TCP RPCs from head-of-line blocking sibling `GetSandbox`, `CreateSandbox`, or
//!   `PING` calls on the same multiplexed `ClientConn` while staying 100% wire-compatible
//!   with both `ClientConn::call_unary` and `SyncClientConn::call_unary_slice`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{JobQueryStatus, JobState};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, RECORD_VERSION, SnapshotMode, SnapshotStatus,
};
use rvisor_rpc::edge::{
    self, CreateSandboxRequest, CreateSandboxResponse, ExecStreamChunk, ExecStreamRequest,
    GetSandboxRequest, ListSandboxesRequest, ListSandboxesResponse, METHOD_CREATE_SANDBOX,
    METHOD_GET_SANDBOX, METHOD_LIST_SANDBOXES, METHOD_RESTORE_SANDBOX, METHOD_SNAPSHOT_SANDBOX,
    METHOD_STREAM_EXEC, METHOD_TERMINATE_SANDBOX, RestoreMode, RestoreSandboxRequest,
    SandboxRecord, SandboxState, SnapshotSandboxRequest, SnapshotSandboxResponse,
    TerminateSandboxRequest, TerminateSandboxResponse,
};
use rvisor_rpc::{RequestContext, RpcError, RpcHandler, ServerStream, StatusCode};

use crate::directory::{DirectoryError, normalize_dns_label, private_network_id};
use crate::http::trim_ascii_ows;
use crate::routes::{
    ApiState, DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_MEMORY_MIB,
    DEFAULT_TENANT_ID, RESUME_MISSING_SNAPSHOT_MSG, SnapshotOpError, TerminateOpError,
    VIVID_NO_CHECKPOINT, execute_snapshot, execute_terminate, extract_placement_ids,
    generate_request_id, is_resume_missing_manifest_error, job_tier_str, manifest_allowed,
    manifest_not_found, now_unix_ms, resume_target, served_job_policy, validate_sandbox_create,
};
use crate::tenancy::{AuthIdentity, QuotaDenial, scope_request_id_for_tenant};

type UnaryHandler =
    fn(&ApiRpcHandler, &RequestContext, AuthIdentity, &[u8]) -> Result<Vec<u8>, RpcError>;

/// One create or restore, decoded from either edge method.
struct EdgeCreate {
    request_id: [u8; 16],
    spec_digest: [u8; 32],
    manifest_digest: [u8; 32],
    mode: CreateMode,
    job_id: JobId,
    tier: edge::JobTier,
    preemption: edge::PreemptionOutcome,
    wait_ready: bool,
    cpu_millis: u32,
    memory_mib: u32,
    name: String,
}

const MAX_LIST_SANDBOXES: usize = 10_000;
const LIST_ENRICH_QUERY_CAP: usize = 256;
const MAX_THREADED_UNARY_REQ_BYTES: usize = 4096;

const MAX_EXEC_CHUNK_COUNT: u32 = 4096;
const MAX_EXEC_CHUNK_BYTES: u32 = 256 * 1024;
const MAX_EXEC_STDIN_CHUNK_BYTES: usize = 256 * 1024;
const MAX_EXEC_TOTAL_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_EXEC_TOTAL_CHUNKS: u32 = 16_384;
const EXEC_DELAY_SLICE: Duration = Duration::from_millis(10);

/// `RVRP` [`RpcHandler`] wired directly into [`crate::ApiServer`]'s shared [`ApiState`].
pub(crate) struct ApiRpcHandler {
    state: Arc<ApiState>,
}

impl ApiRpcHandler {
    pub(crate) fn new(state: Arc<ApiState>) -> Self {
        Self { state }
    }

    fn handle_create_sandbox(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req_body: &[u8],
    ) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let req = CreateSandboxRequest::decode(req_body)?;
        // Match HTTP create semantics while allowing image_digest fallback when spec_digest is zero.
        let spec_digest = if req.spec_digest != [0u8; 32] {
            req.spec_digest
        } else {
            req.image_digest
        };
        self.create(
            ctx,
            auth,
            EdgeCreate {
                request_id: req.request_id,
                spec_digest,
                manifest_digest: [0u8; 32],
                mode: CreateMode::Create,
                job_id: JobId::ZERO,
                tier: req.tier,
                preemption: req.preemption,
                wait_ready: req.wait_ready,
                cpu_millis: req.cpu_millis,
                memory_mib: req.memory_mib,
                name: req.name,
            },
        )
    }

    fn handle_restore_sandbox(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req_body: &[u8],
    ) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let req = RestoreSandboxRequest::decode(req_body)?;
        if req.mode == RestoreMode::Clone && req.manifest_digest == [0u8; 32] {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "RestoreSandbox needs a manifest_digest",
            ));
        }
        let (mode, job_id) = match req.mode {
            RestoreMode::Resume => (CreateMode::Resume, JobId::new(req.job_shard, req.job_seq)),
            RestoreMode::Clone => (CreateMode::Create, JobId::ZERO),
        };
        if mode == CreateMode::Resume && job_id.is_zero() {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "resume needs the job id to resume",
            ));
        }
        self.create(
            ctx,
            auth,
            EdgeCreate {
                request_id: req.request_id,
                spec_digest: [0u8; 32],
                manifest_digest: req.manifest_digest,
                mode,
                job_id,
                tier: req.tier,
                preemption: req.preemption,
                wait_ready: req.wait_ready,
                cpu_millis: req.cpu_millis,
                memory_mib: req.memory_mib,
                name: req.name,
            },
        )
    }

    fn create(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req: EdgeCreate,
    ) -> Result<Vec<u8>, RpcError> {
        let normalized_name = if req.name.is_empty() {
            None
        } else {
            Some(normalize_dns_label(&req.name).map_err(|e| {
                RpcError::new(
                    StatusCode::InvalidArgument,
                    format!("invalid sandbox name `{}`: {e}", req.name),
                )
            })?)
        };

        let effective_tenant_id = match auth {
            AuthIdentity::Tenant(tid) => tid,
            AuthIdentity::Admin | AuthIdentity::Unauthenticated => DEFAULT_TENANT_ID,
        };

        let tier = from_rpc_tier(req.tier);
        let preemption = from_rpc_preemption(req.preemption);
        let cpu_millis = if req.cpu_millis == 0 {
            DEFAULT_CPU_MILLIS
        } else {
            req.cpu_millis
        };
        let memory_mib = if req.memory_mib == 0 {
            DEFAULT_MEMORY_MIB
        } else {
            req.memory_mib
        };

        let now_ms = now_unix_ms();
        let raw_request_id = if req.request_id == [0u8; 16] {
            generate_request_id()
        } else {
            req.request_id
        };
        let deadline_unix_ms = now_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS);

        let mut job_req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 0,
            tenant_id: effective_tenant_id,
            request_id: raw_request_id,
            manifest_digest: req.manifest_digest,
            spec_digest: req.spec_digest,
            cpu_millis,
            memory_mib,
            deadline_unix_ms,
            flags: CreateFlags::new(req.mode, tier, preemption, false),
            policy_id: 0,
            affinity_hint: AffinityHint::default(),
            job_id: req.job_id,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        let mut missing_snapshot = false;
        if req.mode == CreateMode::Resume {
            let target = resume_target(&self.state, auth, req.job_id)
                .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?
                .ok_or_else(|| {
                    RpcError::new(
                        StatusCode::NotFound,
                        format!("sandbox {} not found", req.job_id),
                    )
                })?;
            missing_snapshot = target.missing_current_snapshot(&job_req);
            job_req = target
                .apply(job_req)
                .map_err(|msg| RpcError::new(StatusCode::InvalidArgument, msg))?;
        }
        validate_sandbox_create(
            job_req.runtime,
            req.mode == CreateMode::Resume || req.manifest_digest != [0; 32],
            Some(preemption),
            normalized_name.as_ref().map(|_| ("name", None)).into_iter(),
        )
        .map_err(|msg| RpcError::new(StatusCode::InvalidArgument, msg))?;
        if job_req.runtime == rvisor_protocol::JobRuntime::Rvisor
            && job_req.spec_digest != [0u8; 32]
            && let Some(spec_store) = &self.state.spec_store
        {
            spec_store
                .validate_stored_net_policy(job_req.spec_digest)
                .map_err(|err| match err {
                    crate::spec::ComposeError::Invalid(msg) => {
                        RpcError::new(StatusCode::InvalidArgument, msg)
                    }
                    crate::spec::ComposeError::UnknownImage => {
                        RpcError::new(StatusCode::InvalidArgument, "unknown image")
                    }
                    crate::spec::ComposeError::Store(e) => {
                        RpcError::new(StatusCode::Unavailable, e.to_string())
                    }
                })?;
        }
        if !manifest_allowed(&self.state, &job_req)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?
        {
            return Err(RpcError::new(
                StatusCode::NotFound,
                manifest_not_found(&job_req.manifest_digest),
            ));
        }
        let effective_tenant_id = job_req.tenant_id;
        let memory_mib = job_req.memory_mib;
        let (tier, preemption) = served_job_policy(&self.state, job_req.flags)
            .map_err(|msg| RpcError::new(StatusCode::Unimplemented, msg))?;

        let quota_mode = self.state.tenants.quota_mode_for(effective_tenant_id);
        // Route deterministically on `raw_request_id` BEFORE domain-separating `job_req.request_id`
        // so HTTP and RVRP retries from the same tenant hit the exact same shard and dedup entry.
        let target_shard = self
            .state
            .backend
            .resolve_request_shard(&job_req, quota_mode);
        let log_request_id = match auth {
            AuthIdentity::Tenant(auth_tid) => scope_request_id_for_tenant(auth_tid, raw_request_id),
            AuthIdentity::Admin | AuthIdentity::Unauthenticated => raw_request_id,
        };
        job_req.request_id = log_request_id;
        let shard_count = self.state.backend.shard_count();

        let reservation = self
            .state
            .tenants
            .try_reserve_create(
                effective_tenant_id,
                target_shard,
                log_request_id,
                tier,
                memory_mib,
                deadline_unix_ms,
                shard_count,
                now_ms,
                || self.state.backend.list_jobs_for_shard(target_shard).ok(),
                |jid| self.state.backend.query_job(jid).ok(),
            )
            .map_err(map_quota_denial_rpc)?;

        let (outcome, verified_dedup_status) =
            match self
                .state
                .backend
                .append_create_to_shard(target_shard, job_req, now_ms)
            {
                Ok(Ok(out)) => {
                    let dedup_status = if out.deduplicated {
                        let queried = self
                            .state
                            .backend
                            .query_job(out.job_id)
                            .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?;
                        let other_tenant = matches!(auth, AuthIdentity::Tenant(auth_tid)
                        if !queried.found
                            || queried.create_request.is_none_or(|r| r.tenant_id != auth_tid));
                        let other_runtime = queried
                            .create_request
                            .is_some_and(|r| r.runtime != job_req.runtime);
                        if other_tenant || other_runtime {
                            return Err(RpcError::new(
                                StatusCode::AlreadyExists,
                                "request_id conflicts with an existing sandbox",
                            ));
                        }
                        queried.found.then_some(queried)
                    } else {
                        None
                    };
                    reservation.commit(out.job_id, out.deduplicated);
                    (out, dedup_status)
                }
                Ok(Err(log_msg)) => {
                    if missing_snapshot && is_resume_missing_manifest_error(&log_msg) {
                        return Err(RpcError::new(
                            StatusCode::InvalidArgument,
                            RESUME_MISSING_SNAPSHOT_MSG,
                        ));
                    }
                    return Err(map_log_create_error_rpc(&log_msg));
                }
                Err(err) => return Err(RpcError::new(StatusCode::Unavailable, err.message)),
            };

        // Never mutate `state.aliases` on an idempotent retry (`outcome.deduplicated == true`):
        // replaying an older create request must not roll back or resurrect an alias that was
        // subsequently rebound to another sandbox or deleted (ABA prevention).
        if !outcome.deduplicated
            && let Some(ref alias) = normalized_name
        {
            let home = private_network_id(outcome.job_id).map_err(map_directory_error_rpc)?;
            self.state
                .aliases
                .set(effective_tenant_id, home, alias, outcome.job_id)
                .map_err(map_directory_error_rpc)?;
        }

        let ready = if req.wait_ready {
            let remaining = ctx.deadline_at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "call deadline exceeded waiting for sandbox readiness",
                ));
            }
            let default_wait = Duration::from_millis(self.state.default_wait_timeout_ms);
            let bounded_by_deadline = remaining <= default_wait;
            let wait_ms = if self.state.default_wait_timeout_ms == 0 {
                0
            } else {
                // Ceil sub-millisecond remainder so `wait_ready` does not return 0.5 ms before `ctx.deadline_at`.
                let rem_ms = u64::try_from(remaining.as_nanos().div_ceil(1_000_000))
                    .unwrap_or(u64::MAX)
                    .max(1);
                rem_ms.min(self.state.default_wait_timeout_ms)
            };

            let ready_status = self
                .state
                .backend
                .wait_ready(outcome.job_id, wait_ms, &self.state.stop)
                .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?;

            if !ready_status.ready
                && (ready_status.failed_code != 0 || !ready_status.failed_message.is_empty())
            {
                let msg = if ready_status.failed_message.is_empty() {
                    format!(
                        "sandbox {} failed to become ready (code={})",
                        outcome.job_id, ready_status.failed_code
                    )
                } else {
                    format!(
                        "sandbox {} failed to become ready (code={}): {}",
                        outcome.job_id, ready_status.failed_code, ready_status.failed_message
                    )
                };
                return Err(RpcError::new(StatusCode::Internal, msg));
            }

            if !ready_status.ready
                && ready_status.state != JobState::Exited
                && (Instant::now() >= ctx.deadline_at
                    || (bounded_by_deadline && !self.state.stop.load(Ordering::Acquire)))
            {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "call deadline exceeded waiting for sandbox readiness",
                ));
            }

            Some(ready_status)
        } else {
            None
        };

        if ctx.method_id == METHOD_RESTORE_SANDBOX {
            let sandbox = match self.get_record(
                auth,
                outcome.job_id,
                verified_dedup_status.filter(|_| ready.is_none()),
            ) {
                Ok(record) => record,
                Err(e) if e.code == StatusCode::Unavailable && !outcome.deduplicated => {
                    let (state, placement, exit, exit_count) = ready
                        .as_ref()
                        .map_or((JobState::Pending, None, None, 0), |r| {
                            (r.state, r.placement, r.exit, r.exit_count)
                        });
                    let (worker_id, attempt, epoch) = extract_placement_ids(placement, exit);
                    SandboxRecord {
                        job_shard: outcome.job_id.shard,
                        job_seq: outcome.job_id.sequence,
                        state: to_rpc_state(state, exit.map(|e| e.reason)),
                        tier: to_rpc_tier(tier),
                        preemption: to_rpc_preemption(preemption),
                        worker_id: worker_id.unwrap_or(0),
                        attempt: attempt.map_or(0, |a| a.0),
                        epoch: epoch.map_or(0, |e| e.0),
                        cpu_millis: job_req.cpu_millis,
                        memory_mib,
                        exit_code: exit.map_or(0, |e| e.exit_code),
                        exit_count,
                        name: self
                            .state
                            .aliases
                            .alias_for_job(effective_tenant_id, outcome.job_id)
                            .unwrap_or_default(),
                        last_snapshot: [0; 32],
                        exit_reason: to_rpc_exit_reason(exit.map(|e| e.reason)),
                    }
                }
                Err(e) => return Err(e),
            };
            return Ok(edge::RestoreSandboxResponse {
                deduplicated: outcome.deduplicated,
                sandbox,
            }
            .encode());
        }

        if let Some(ready_status) = ready {
            let (worker_id, attempt, epoch) =
                extract_placement_ids(ready_status.placement, ready_status.exit);
            return Ok(CreateSandboxResponse {
                job_shard: outcome.job_id.shard,
                job_seq: outcome.job_id.sequence,
                state: to_rpc_state(ready_status.state, ready_status.exit.map(|e| e.reason)),
                deduplicated: outcome.deduplicated,
                worker_id: worker_id.unwrap_or(0),
                attempt: attempt.map_or(0, |a| a.0),
                epoch: epoch.map_or(0, |e| e.0),
            }
            .encode());
        }

        if let Some(q) = verified_dedup_status {
            let (worker_id, attempt, epoch) = extract_placement_ids(q.placement, q.exit);
            return Ok(CreateSandboxResponse {
                job_shard: outcome.job_id.shard,
                job_seq: outcome.job_id.sequence,
                state: to_rpc_state(q.state, q.exit.map(|e| e.reason)),
                deduplicated: true,
                worker_id: worker_id.unwrap_or(0),
                attempt: attempt.map_or(0, |a| a.0),
                epoch: epoch.map_or(0, |e| e.0),
            }
            .encode());
        }

        Ok(CreateSandboxResponse {
            job_shard: outcome.job_id.shard,
            job_seq: outcome.job_id.sequence,
            state: SandboxState::Pending,
            deduplicated: outcome.deduplicated,
            worker_id: 0,
            attempt: 0,
            epoch: 0,
        }
        .encode())
    }

    fn handle_get_sandbox(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req_body: &[u8],
    ) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let req = GetSandboxRequest::decode(req_body)?;
        let job_id = JobId::new(req.job_shard, req.job_seq);

        Ok(self.get_record(auth, job_id, None)?.encode())
    }

    fn get_record(
        &self,
        auth: AuthIdentity,
        job_id: JobId,
        queried: Option<JobQueryStatus>,
    ) -> Result<SandboxRecord, RpcError> {
        let status = match queried {
            Some(q) => q,
            None => self
                .state
                .backend
                .query_job(job_id)
                .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?,
        };

        if !status.found {
            return Err(RpcError::new(
                StatusCode::NotFound,
                format!("sandbox {} not found", job_id),
            ));
        }

        if let AuthIdentity::Tenant(auth_tid) = auth
            && status
                .create_request
                .is_none_or(|r| r.tenant_id != auth_tid)
        {
            return Err(RpcError::new(
                StatusCode::NotFound,
                format!("sandbox {} not found", job_id),
            ));
        }

        let owner_tid = status
            .create_request
            .map_or(DEFAULT_TENANT_ID, |r| r.tenant_id);
        let name = self
            .state
            .aliases
            .alias_for_job(owner_tid, job_id)
            .unwrap_or_default();

        Ok(sandbox_record_from_query(&status, name))
    }

    fn handle_list_sandboxes(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req_body: &[u8],
    ) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let req = ListSandboxesRequest::decode(req_body)?;

        let mut jobs = self
            .state
            .backend
            .list_jobs()
            .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?;

        let tenant_filter = match auth {
            AuthIdentity::Tenant(auth_tid) => {
                jobs.retain(|j| j.tenant_id == auth_tid);
                Some(auth_tid)
            }
            AuthIdentity::Admin | AuthIdentity::Unauthenticated => None,
        };

        jobs.sort_by_key(|j| (j.job_id.shard, j.job_id.sequence));

        let cap = if req.limit == 0 {
            MAX_LIST_SANDBOXES
        } else {
            (req.limit as usize).min(MAX_LIST_SANDBOXES)
        };
        if jobs.len() > cap {
            jobs.truncate(cap);
        }

        let alias_map = self.state.aliases.aliases_by_job(tenant_filter);
        let enrich = jobs.len() <= LIST_ENRICH_QUERY_CAP;

        let mut sandboxes = Vec::with_capacity(jobs.len());
        for (idx, job) in jobs.into_iter().enumerate() {
            if enrich || idx.is_multiple_of(64) {
                check_deadline(ctx.deadline_at)?;
            }
            let name = alias_map
                .get(&(job.tenant_id, job.job_id))
                .cloned()
                .unwrap_or_default();
            if enrich
                && let Ok(q) = self.state.backend.query_job(job.job_id)
                && q.found
            {
                sandboxes.push(sandbox_record_from_query(&q, name));
                continue;
            }
            sandboxes.push(SandboxRecord {
                job_shard: job.job_id.shard,
                job_seq: job.job_id.sequence,
                state: to_rpc_state(job.state, job.exit_reason),
                tier: to_rpc_tier(job.tier),
                preemption: to_rpc_preemption(job.preemption_outcome),
                worker_id: job.worker_id,
                attempt: job.attempt.0,
                epoch: job.epoch.0,
                cpu_millis: job.cpu_millis,
                memory_mib: job.memory_mib,
                exit_code: job.exit_code.unwrap_or(0),
                exit_count: u64::from(job.exit_code.is_some()),
                name,
                last_snapshot: [0; 32],
                exit_reason: to_rpc_exit_reason(job.exit_reason),
            });
        }

        Ok(ListSandboxesResponse { sandboxes }.encode())
    }

    fn handle_terminate_sandbox(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req_body: &[u8],
    ) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let req = TerminateSandboxRequest::decode(req_body)?;
        let job_id = JobId::new(req.job_shard, req.job_seq);

        match execute_terminate(
            job_id,
            req.grace_ms,
            auth,
            &self.state,
            Some(ctx.deadline_at),
        ) {
            Ok(success) => Ok(TerminateSandboxResponse {
                job_shard: job_id.shard,
                job_seq: job_id.sequence,
                status: success.status as u8,
                exit_code: success.exit_code,
            }
            .encode()),
            Err(TerminateOpError::NotFound) => Err(RpcError::new(
                StatusCode::NotFound,
                format!("sandbox {} not found", job_id),
            )),
            Err(TerminateOpError::DeadlineExceeded) => Err(RpcError::new(
                StatusCode::DeadlineExceeded,
                "call deadline exceeded while terminating sandbox",
            )),
            Err(TerminateOpError::JobNotPlaced) => Err(RpcError::new(
                StatusCode::FailedPrecondition,
                "sandbox has not been placed on a worker yet",
            )),
            Err(TerminateOpError::WorkerNotFound(msg)) => {
                Err(RpcError::new(StatusCode::Unavailable, msg))
            }
            Err(TerminateOpError::WorkerJobNotFound) => Err(RpcError::new(
                StatusCode::FailedPrecondition,
                "hosting worker reported sandbox not found",
            )),
            Err(TerminateOpError::StaleTerm) => Err(RpcError::new(
                StatusCode::Aborted,
                "worker rejected terminate due to stale leader_term, lease_term, or placement epoch",
            )),
            Err(TerminateOpError::WorkerUnreachable(msg)) => {
                Err(RpcError::new(StatusCode::Unavailable, msg))
            }
            Err(TerminateOpError::BackendUnavailable(err)) => {
                Err(RpcError::new(StatusCode::Unavailable, err.message))
            }
        }
    }

    fn handle_snapshot_sandbox(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        req_body: &[u8],
    ) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let req = SnapshotSandboxRequest::decode(req_body)?;
        let job_id = JobId::new(req.job_shard, req.job_seq);
        let mode = match req.mode {
            edge::SnapshotMode::Fork => SnapshotMode::Fork,
            edge::SnapshotMode::Stop => SnapshotMode::Stop,
        };
        let not_found = || {
            RpcError::new(
                StatusCode::NotFound,
                format!("sandbox {} not found", job_id),
            )
        };
        let ok = execute_snapshot(job_id, mode, auth, &self.state).map_err(|err| match err {
            SnapshotOpError::NotCheckpointable => {
                RpcError::new(StatusCode::InvalidArgument, VIVID_NO_CHECKPOINT)
            }
            SnapshotOpError::NotFound => not_found(),
            SnapshotOpError::NotRunning(st) => RpcError::new(
                StatusCode::FailedPrecondition,
                format!("sandbox {} is {st}", job_id),
            ),
            SnapshotOpError::Refused(status, msg) => {
                let code = match status {
                    SnapshotStatus::Committed | SnapshotStatus::Failed => StatusCode::Internal,
                    SnapshotStatus::NotFound | SnapshotStatus::AlreadyExited => {
                        StatusCode::FailedPrecondition
                    }
                    SnapshotStatus::StaleTerm => StatusCode::Aborted,
                };
                RpcError::new(code, msg)
            }
            SnapshotOpError::StopNotRecorded(msg) => RpcError::new(StatusCode::Aborted, msg),
            SnapshotOpError::StopUnconfirmed(msg) => RpcError::new(StatusCode::Unavailable, msg),
            SnapshotOpError::WorkerNotFound(msg) | SnapshotOpError::WorkerUnreachable(msg) => {
                RpcError::new(StatusCode::Unavailable, msg)
            }
            SnapshotOpError::BackendUnavailable(e) => {
                RpcError::new(StatusCode::Unavailable, e.message)
            }
        })?;
        Ok(SnapshotSandboxResponse {
            job_shard: job_id.shard,
            job_seq: job_id.sequence,
            manifest_digest: ok.manifest.digest,
            captured_parts: ok.captured_parts.0,
        }
        .encode())
    }

    /// Unary method run on its own handler thread so a slow worker call cannot block the loop.
    fn handle_stream_unary(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        stream: &mut ServerStream,
        handler: UnaryHandler,
    ) -> Result<(), RpcError> {
        check_deadline(ctx.deadline_at)?;
        let mut req_buf = Vec::with_capacity(64);
        while let Some(chunk) = stream.recv_next()? {
            if req_buf.len().saturating_add(chunk.len()) > MAX_THREADED_UNARY_REQ_BYTES {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    format!("request exceeds max {MAX_THREADED_UNARY_REQ_BYTES} bytes"),
                ));
            }
            req_buf.extend_from_slice(&chunk);
        }
        check_stream_active(stream, &self.state)?;
        let resp = handler(self, ctx, auth, &req_buf)?;
        check_stream_active(stream, &self.state)?;
        stream.send_data(&resp)?;
        Ok(())
    }

    fn handle_stream_exec(
        &self,
        ctx: &RequestContext,
        auth: AuthIdentity,
        stream: &mut ServerStream,
    ) -> Result<(), RpcError> {
        check_deadline(ctx.deadline_at)?;
        let Some(first_raw) = stream.recv_next()? else {
            return Err(RpcError::new(
                StatusCode::InvalidArgument,
                "stream closed before initial ExecStreamRequest",
            ));
        };
        let first_req = ExecStreamRequest::decode(&first_raw)?;
        let target_job = JobId::new(first_req.job_shard, first_req.job_seq);

        // Verify target sandbox exists and belongs to the authenticated tenant (fail-closed).
        let status = self
            .state
            .backend
            .query_job(target_job)
            .map_err(|e| RpcError::new(StatusCode::Unavailable, e.message))?;
        if !status.found {
            return Err(RpcError::new(
                StatusCode::NotFound,
                format!("sandbox {} not found", target_job),
            ));
        }
        if let AuthIdentity::Tenant(auth_tid) = auth
            && status
                .create_request
                .is_none_or(|r| r.tenant_id != auth_tid)
        {
            return Err(RpcError::new(
                StatusCode::NotFound,
                format!("sandbox {} not found", target_job),
            ));
        }

        let mut seq_out = 0u32;
        let mut total_output_bytes = 0usize;
        let mut inbound_frames: u32 = 1;

        process_exec_request(
            first_req,
            stream,
            &self.state,
            &mut seq_out,
            &mut total_output_bytes,
        )?;

        while let Some(raw) = stream.recv_next()? {
            if stream.is_cancelled() {
                return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
            }
            if stream.deadline_exceeded() {
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "exec stream deadline exceeded",
                ));
            }
            inbound_frames = inbound_frames.saturating_add(1);
            if inbound_frames > MAX_EXEC_TOTAL_CHUNKS {
                return Err(RpcError::new(
                    StatusCode::ResourceExhausted,
                    format!(
                        "exec stream inbound frame count exceeded cap of {MAX_EXEC_TOTAL_CHUNKS}"
                    ),
                ));
            }
            let req = ExecStreamRequest::decode(&raw)?;
            let req_job = JobId::new(req.job_shard, req.job_seq);
            if !req_job.is_zero() && req_job != target_job {
                return Err(RpcError::new(
                    StatusCode::InvalidArgument,
                    "cannot switch target sandbox mid-stream",
                ));
            }
            process_exec_request(
                req,
                stream,
                &self.state,
                &mut seq_out,
                &mut total_output_bytes,
            )?;
        }

        Ok(())
    }
}

impl RpcHandler for ApiRpcHandler {
    fn is_streaming(&self, method_id: u16) -> bool {
        matches!(
            method_id,
            METHOD_STREAM_EXEC | METHOD_TERMINATE_SANDBOX | METHOD_SNAPSHOT_SANDBOX
        )
    }

    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        check_deadline(ctx.deadline_at)?;
        let auth = authenticate_rpc(ctx, &self.state)?;

        match ctx.method_id {
            METHOD_CREATE_SANDBOX => self.handle_create_sandbox(ctx, auth, req_body),
            METHOD_GET_SANDBOX => self.handle_get_sandbox(ctx, auth, req_body),
            METHOD_LIST_SANDBOXES => self.handle_list_sandboxes(ctx, auth, req_body),
            METHOD_TERMINATE_SANDBOX => self.handle_terminate_sandbox(ctx, auth, req_body),
            METHOD_RESTORE_SANDBOX => self.handle_restore_sandbox(ctx, auth, req_body),
            METHOD_SNAPSHOT_SANDBOX => self.handle_snapshot_sandbox(ctx, auth, req_body),
            other => Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown RPC method {other}"),
            )),
        }
    }

    fn handle_stream(
        &self,
        ctx: &RequestContext,
        stream: &mut ServerStream,
    ) -> Result<(), RpcError> {
        check_deadline(ctx.deadline_at)?;
        let auth = authenticate_rpc(ctx, &self.state)?;

        match ctx.method_id {
            METHOD_STREAM_EXEC => self.handle_stream_exec(ctx, auth, stream),
            METHOD_TERMINATE_SANDBOX => {
                self.handle_stream_unary(ctx, auth, stream, Self::handle_terminate_sandbox)
            }
            METHOD_SNAPSHOT_SANDBOX => {
                self.handle_stream_unary(ctx, auth, stream, Self::handle_snapshot_sandbox)
            }
            other => Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown streaming RPC method {other}"),
            )),
        }
    }
}

fn process_exec_request(
    req: ExecStreamRequest,
    stream: &mut ServerStream,
    state: &ApiState,
    seq_out: &mut u32,
    total_output_bytes: &mut usize,
) -> Result<(), RpcError> {
    if req.chunk_count > MAX_EXEC_CHUNK_COUNT {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            format!(
                "chunk_count {} exceeds max {MAX_EXEC_CHUNK_COUNT}",
                req.chunk_count
            ),
        ));
    }
    if req.chunk_bytes > MAX_EXEC_CHUNK_BYTES {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            format!(
                "chunk_bytes {} exceeds max {MAX_EXEC_CHUNK_BYTES}",
                req.chunk_bytes
            ),
        ));
    }
    if req.stdin_chunk.len() > MAX_EXEC_STDIN_CHUNK_BYTES {
        return Err(RpcError::new(
            StatusCode::InvalidArgument,
            format!(
                "stdin_chunk length {} exceeds max {MAX_EXEC_STDIN_CHUNK_BYTES}",
                req.stdin_chunk.len()
            ),
        ));
    }

    let projected_chunks = seq_out
        .saturating_add(req.chunk_count)
        .saturating_add(u32::from(!req.stdin_chunk.is_empty()));
    if projected_chunks > MAX_EXEC_TOTAL_CHUNKS {
        return Err(RpcError::new(
            StatusCode::ResourceExhausted,
            format!("exec stream chunk count would exceed cap of {MAX_EXEC_TOTAL_CHUNKS} chunks"),
        ));
    }

    let bulk_bytes = usize::try_from(u64::from(req.chunk_count) * u64::from(req.chunk_bytes))
        .unwrap_or(usize::MAX);
    let projected = total_output_bytes
        .saturating_add(bulk_bytes)
        .saturating_add(req.stdin_chunk.len());
    if projected > MAX_EXEC_TOTAL_OUTPUT_BYTES {
        return Err(RpcError::new(
            StatusCode::ResourceExhausted,
            format!("exec stream output would exceed cap of {MAX_EXEC_TOTAL_OUTPUT_BYTES} bytes"),
        ));
    }

    if req.chunk_count > 0 {
        let payload = vec![b'x'; req.chunk_bytes as usize];
        for _ in 0..req.chunk_count {
            if req.delay_ms > 0 {
                sleep_interruptible(stream, req.delay_ms, state)?;
            } else {
                check_stream_active(stream, state)?;
            }
            let encoded = ExecStreamChunk {
                seq: *seq_out,
                data: payload.clone(),
            }
            .encode();
            stream.send_data(&encoded)?;
            *seq_out = seq_out.wrapping_add(1);
            *total_output_bytes = total_output_bytes.saturating_add(payload.len());
        }
    }

    if !req.stdin_chunk.is_empty() {
        if req.chunk_count == 0 && req.delay_ms > 0 {
            sleep_interruptible(stream, req.delay_ms, state)?;
        } else {
            check_stream_active(stream, state)?;
        }
        let len = req.stdin_chunk.len();
        let encoded = ExecStreamChunk {
            seq: *seq_out,
            data: req.stdin_chunk,
        }
        .encode();
        stream.send_data(&encoded)?;
        *seq_out = seq_out.wrapping_add(1);
        *total_output_bytes = total_output_bytes.saturating_add(len);
    } else if req.chunk_count == 0 && req.delay_ms > 0 {
        sleep_interruptible(stream, req.delay_ms, state)?;
    }

    Ok(())
}

fn check_stream_active(stream: &ServerStream, state: &ApiState) -> Result<(), RpcError> {
    if stream.is_cancelled() {
        return Err(RpcError::new(StatusCode::Cancelled, "cancelled by client"));
    }
    if stream.deadline_exceeded() {
        return Err(RpcError::new(
            StatusCode::DeadlineExceeded,
            "exec stream deadline exceeded",
        ));
    }
    if state.stop.load(Ordering::Acquire) {
        return Err(RpcError::new(
            StatusCode::Unavailable,
            "server shutting down",
        ));
    }
    Ok(())
}

fn sleep_interruptible(
    stream: &ServerStream,
    delay_ms: u32,
    state: &ApiState,
) -> Result<(), RpcError> {
    let target = Instant::now() + Duration::from_millis(u64::from(delay_ms));
    loop {
        check_stream_active(stream, state)?;
        let now = Instant::now();
        if now >= target {
            return Ok(());
        }
        let rem_delay = target.saturating_duration_since(now);
        let rem_deadline = stream.deadline_at().saturating_duration_since(now);
        let slice = rem_delay.min(rem_deadline).min(EXEC_DELAY_SLICE);
        if slice.is_zero() {
            check_stream_active(stream, state)?;
            return Ok(());
        }
        thread::sleep(slice);
    }
}

fn check_deadline(deadline_at: Instant) -> Result<(), RpcError> {
    if Instant::now() >= deadline_at {
        return Err(RpcError::new(
            StatusCode::DeadlineExceeded,
            "call deadline exceeded",
        ));
    }
    Ok(())
}

fn is_valid_token_syntax(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

fn parse_bearer_metadata_value(raw: &str) -> Result<&str, RpcError> {
    let trimmed = trim_ascii_ows(raw);
    let Some((scheme, rest)) = trimmed.split_once([' ', '\t']) else {
        return Err(RpcError::new(
            StatusCode::Unauthenticated,
            "invalid authorization metadata: expected `Bearer <token>`",
        ));
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(RpcError::new(
            StatusCode::Unauthenticated,
            "invalid authorization scheme: expected `Bearer`",
        ));
    }
    let token = trim_ascii_ows(rest);
    if !is_valid_token_syntax(token) {
        return Err(RpcError::new(
            StatusCode::Unauthenticated,
            "empty or malformed bearer token",
        ));
    }
    Ok(token)
}

fn any_channel_matches_signer_key(ctx: &RequestContext, state: &ApiState) -> bool {
    let Some(ref signer_key) = state.ingress_signer_key else {
        return false;
    };
    if let Some(ref raw) = ctx.auth_token
        && signer_key.verify(trim_ascii_ows(raw))
    {
        return true;
    }
    for (k, v) in &ctx.metadata {
        if !k.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let trimmed = trim_ascii_ows(v);
        if signer_key.verify(trimmed) {
            return true;
        }
        if let Some((scheme, rest)) = trimmed.split_once([' ', '\t'])
            && scheme.eq_ignore_ascii_case("bearer")
            && signer_key.verify(trim_ascii_ows(rest))
        {
            return true;
        }
    }
    false
}

fn any_channel_matches_router_token(ctx: &RequestContext, state: &ApiState) -> bool {
    if state.router_tokens.is_empty() {
        return false;
    }
    if let Some(ref raw) = ctx.auth_token
        && state
            .router_tokens
            .authenticate(trim_ascii_ows(raw))
            .is_some()
    {
        return true;
    }
    for (k, v) in &ctx.metadata {
        if !k.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let trimmed = trim_ascii_ows(v);
        if state.router_tokens.authenticate(trimmed).is_some() {
            return true;
        }
        if let Some((scheme, rest)) = trimmed.split_once([' ', '\t'])
            && scheme.eq_ignore_ascii_case("bearer")
            && state
                .router_tokens
                .authenticate(trim_ascii_ows(rest))
                .is_some()
        {
            return true;
        }
    }
    false
}

fn extract_rpc_token(ctx: &RequestContext) -> Result<Option<&str>, RpcError> {
    let mut auth_meta = ctx
        .metadata
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str());
    let first_meta = auth_meta.next();
    let has_duplicate_meta = auth_meta.next().is_some();

    if has_duplicate_meta {
        return Err(RpcError::new(
            StatusCode::Unauthenticated,
            "duplicate authorization metadata",
        ));
    }

    if let Some(ref raw) = ctx.auth_token {
        if first_meta.is_some() {
            return Err(RpcError::new(
                StatusCode::Unauthenticated,
                "cannot supply both auth_token and authorization metadata",
            ));
        }
        let trimmed = trim_ascii_ows(raw);
        if !is_valid_token_syntax(trimmed) {
            return Err(RpcError::new(
                StatusCode::Unauthenticated,
                "invalid auth_token",
            ));
        }
        return Ok(Some(trimmed));
    }

    match first_meta {
        None => Ok(None),
        Some(raw) => parse_bearer_metadata_value(raw).map(Some),
    }
}

fn authenticate_rpc(ctx: &RequestContext, state: &ApiState) -> Result<AuthIdentity, RpcError> {
    // Reject the dedicated internal ingress signer key across ALL auth channels in BOTH
    // open mode and authenticated mode (strict privilege-domain separation).
    if any_channel_matches_signer_key(ctx, state) {
        return Err(RpcError::new(
            StatusCode::Unauthenticated,
            "ingress signer token is not accepted on SDK RPC edge",
        ));
    }
    if any_channel_matches_router_token(ctx, state) {
        return Err(RpcError::new(
            StatusCode::PermissionDenied,
            "scoped router credential is not accepted on SDK RPC edge",
        ));
    }

    let extracted = extract_rpc_token(ctx)?;

    let has_admin = state.admin_key.is_some();
    let has_tenants = state.tenants.has_tenants();
    if !has_admin && !has_tenants {
        return Ok(AuthIdentity::Unauthenticated);
    }

    let Some(token) = extracted else {
        return Err(RpcError::new(
            StatusCode::Unauthenticated,
            "missing bearer token",
        ));
    };

    if let Some(ref admin) = state.admin_key
        && admin.verify(token)
    {
        return Ok(AuthIdentity::Admin);
    }

    if let Some(tenant_id) = state.tenants.authenticate_token(token) {
        if let Some(rec) = state.tenants.get_tenant(tenant_id)
            && !rec.enabled
        {
            return Err(RpcError::new(
                StatusCode::PermissionDenied,
                format!("tenant {tenant_id} is disabled"),
            ));
        }
        return Ok(AuthIdentity::Tenant(tenant_id));
    }

    Err(RpcError::new(
        StatusCode::Unauthenticated,
        "invalid bearer token",
    ))
}

fn map_directory_error_rpc(err: DirectoryError) -> RpcError {
    match err {
        DirectoryError::Forbidden(msg) => RpcError::new(StatusCode::PermissionDenied, msg),
        DirectoryError::InvalidAlias(msg)
        | DirectoryError::InvalidInput(msg)
        | DirectoryError::InvalidHostname(msg)
        | DirectoryError::InvalidPlatformLabel(msg) => {
            RpcError::new(StatusCode::InvalidArgument, msg)
        }
        other => RpcError::new(StatusCode::Internal, other.to_string()),
    }
}

fn sandbox_record_from_query(status: &JobQueryStatus, name: String) -> SandboxRecord {
    let (worker_id, attempt, epoch) = extract_placement_ids(status.placement, status.exit);
    let tier = status
        .create_request
        .and_then(|r| r.flags.tier().ok())
        .map_or(edge::JobTier::OnDemand, to_rpc_tier);
    let preemption = status
        .create_request
        .and_then(|r| r.flags.preemption_outcome().ok())
        .map_or(edge::PreemptionOutcome::Move, to_rpc_preemption);
    let cpu_millis = status.create_request.map_or(0, |r| r.cpu_millis);
    let memory_mib = status.create_request.map_or(0, |r| r.memory_mib);

    SandboxRecord {
        job_shard: status.job_id.shard,
        job_seq: status.job_id.sequence,
        state: to_rpc_state(status.state, status.exit.map(|e| e.reason)),
        tier,
        preemption,
        worker_id: worker_id.unwrap_or(0),
        attempt: attempt.map_or(0, |a| a.0),
        epoch: epoch.map_or(0, |e| e.0),
        cpu_millis,
        memory_mib,
        exit_code: status.exit.map_or(0, |e| e.exit_code),
        exit_count: status.exit_count,
        name,
        last_snapshot: status.current_snapshot().unwrap_or_default(),
        exit_reason: to_rpc_exit_reason(status.exit.map(|e| e.reason)),
    }
}

fn map_quota_denial_rpc(denial: QuotaDenial) -> RpcError {
    match denial {
        QuotaDenial::TenantDisabled { tenant_id } => RpcError::new(
            StatusCode::PermissionDenied,
            format!("tenant {tenant_id} is disabled"),
        ),
        QuotaDenial::RateLimited {
            tenant_id,
            tier,
            retry_after_secs,
            retry_after_ms,
        } => {
            let tier_s = job_tier_str(tier);
            let msg = format!(
                "create rate limit exceeded for tenant {tenant_id} tier `{tier_s}`; retry after {retry_after_secs}s"
            );
            let details = format!(
                "reason=rate_limit_exceeded;tier={tier_s};retry_after_secs={retry_after_secs};retry_after_ms={retry_after_ms}"
            )
            .into_bytes();
            RpcError::with_details(StatusCode::ResourceExhausted, msg, details)
        }
        QuotaDenial::ConcurrentJobsExceeded {
            tenant_id,
            shard_id,
            tier,
            current,
            limit,
        } => {
            let tier_s = job_tier_str(tier);
            let msg = format!(
                "concurrent jobs quota exceeded for tenant {tenant_id} tier `{tier_s}` on shard {shard_id}: {current}/{limit}"
            );
            let details = format!(
                "reason=concurrent_jobs_exceeded;tier={tier_s};shard_id={shard_id};current={current};limit={limit}"
            )
            .into_bytes();
            RpcError::with_details(StatusCode::ResourceExhausted, msg, details)
        }
        QuotaDenial::MemoryQuotaExceeded {
            tenant_id,
            shard_id,
            tier,
            current_mib,
            requested_mib,
            limit_mib,
        } => {
            let tier_s = job_tier_str(tier);
            let msg = format!(
                "memory quota exceeded for tenant {tenant_id} tier `{tier_s}` on shard {shard_id}: {current_mib} + {requested_mib} > {limit_mib} MiB"
            );
            let details = format!(
                "reason=memory_quota_exceeded;tier={tier_s};shard_id={shard_id};current_mib={current_mib};requested_mib={requested_mib};limit_mib={limit_mib}"
            )
            .into_bytes();
            RpcError::with_details(StatusCode::ResourceExhausted, msg, details)
        }
    }
}

fn map_log_create_error_rpc(msg: &str) -> RpcError {
    if msg.starts_with("io error:") || crate::router::is_transient_leader_error(msg) {
        RpcError::new(StatusCode::Unavailable, msg)
    } else if msg.starts_with("log corruption:") || msg.starts_with("counter overflow:") {
        RpcError::new(StatusCode::Internal, msg)
    } else if msg.starts_with("job ") && msg.ends_with(" not found") {
        RpcError::new(StatusCode::NotFound, msg)
    } else if msg.starts_with("resume precondition failed") {
        RpcError::new(StatusCode::FailedPrecondition, msg)
    } else if (msg.starts_with("job ") && msg.ends_with(" is already live"))
        || msg.starts_with("request_id conflict:")
    {
        RpcError::new(StatusCode::AlreadyExists, msg)
    } else {
        RpcError::new(StatusCode::InvalidArgument, msg)
    }
}

const fn from_rpc_tier(t: edge::JobTier) -> rvisor_protocol::JobTier {
    match t {
        edge::JobTier::OnDemand => rvisor_protocol::JobTier::OnDemand,
        edge::JobTier::Spot => rvisor_protocol::JobTier::Spot,
    }
}

const fn to_rpc_tier(t: rvisor_protocol::JobTier) -> edge::JobTier {
    match t {
        rvisor_protocol::JobTier::OnDemand => edge::JobTier::OnDemand,
        // `edge::JobTier` has no batch yet; a started batch job is reclaimable exactly like spot.
        rvisor_protocol::JobTier::Spot | rvisor_protocol::JobTier::Batch => edge::JobTier::Spot,
    }
}

const fn from_rpc_preemption(p: edge::PreemptionOutcome) -> rvisor_protocol::PreemptionOutcome {
    match p {
        edge::PreemptionOutcome::Move => rvisor_protocol::PreemptionOutcome::Move,
        edge::PreemptionOutcome::Stop => rvisor_protocol::PreemptionOutcome::Stop,
        edge::PreemptionOutcome::Terminate => rvisor_protocol::PreemptionOutcome::Terminate,
    }
}

const fn to_rpc_preemption(p: rvisor_protocol::PreemptionOutcome) -> edge::PreemptionOutcome {
    match p {
        rvisor_protocol::PreemptionOutcome::Move => edge::PreemptionOutcome::Move,
        rvisor_protocol::PreemptionOutcome::Stop => edge::PreemptionOutcome::Stop,
        rvisor_protocol::PreemptionOutcome::Terminate => edge::PreemptionOutcome::Terminate,
    }
}

const fn to_rpc_exit_reason(reason: Option<ExitReason>) -> edge::SandboxExitReason {
    match reason {
        None => edge::SandboxExitReason::None,
        Some(ExitReason::Exited) => edge::SandboxExitReason::Exited,
        Some(ExitReason::Signaled) => edge::SandboxExitReason::Signaled,
        Some(ExitReason::Moved) => edge::SandboxExitReason::Moved,
        Some(ExitReason::Killed) => edge::SandboxExitReason::Killed,
        Some(ExitReason::Failed) => edge::SandboxExitReason::Failed,
    }
}

/// As `sandbox_state_str`: a job whose last exit is `Moved` is stopped and resumable.
const fn to_rpc_state(s: JobState, exit: Option<ExitReason>) -> SandboxState {
    match (s, exit) {
        (JobState::Pending | JobState::Placed, _) => SandboxState::Pending,
        (JobState::Running, _) => SandboxState::Running,
        (JobState::Exited, Some(ExitReason::Moved)) => SandboxState::Stopped,
        (JobState::Exited, _) => SandboxState::Exited,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use rvisor_infra_log::{ShardLog, SharedShardLog};
    use rvisor_protocol::LeaderTerm;

    use crate::backend::{ApiBackend, LogBackend};
    use crate::directory::{CertificateKeySource, IngressDirectory, TenantAliasDirectory};
    use crate::internal_ingress::{
        IngressSignRateLimit, SignRateLimiter, VersionWaiterSlots, WakeDemandTracker,
    };
    use crate::routes::AdminKeyHash;
    use crate::tenancy::TenantRegistry;

    fn make_state(admin_key: Option<&str>, signer_key: Option<&str>) -> ApiState {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        ApiState {
            backend: LogBackend::from_config(ApiBackend::EmbeddedLog(log), Duration::from_secs(1))
                .expect("embedded backend"),
            admin_key: admin_key.map(|k| AdminKeyHash::from_plaintext(k).unwrap()),
            ingress_signer_key: signer_key.map(|k| AdminKeyHash::from_plaintext(k).unwrap()),
            tenants: TenantRegistry::new(),
            aliases: TenantAliasDirectory::new(),
            ingress: IngressDirectory::default(),
            certs: CertificateKeySource::new(),
            service_tokens: crate::service_auth::ServiceTokenStore::new(),
            router_tokens: crate::router_tokens::RouterTokenStore::new(),
            functions: Arc::new(crate::functions::FunctionPoolStore::default()),
            workflows: crate::workflows::WorkflowStore::new(),
            image_builds: crate::image_builds::ImageBuildStore::new(),
            context_upload_limits: crate::image_build_contexts::ContextUploadLimits::default(),
            context_upload_slots: crate::image_build_contexts::ContextUploadSlots::new(1),
            ingress_wakeup_handler: None,
            wake_demand: WakeDemandTracker::new(),
            version_waiters: VersionWaiterSlots::new(1),
            ingress_remote_signer: None,
            ingress_sign_limiter: SignRateLimiter::new(IngressSignRateLimit::default()),
            cron_triggers: crate::cron::CronTriggerStore::new(),
            membership: None,
            spec_store: None,
            worker_rpc_timeout: Duration::from_secs(1),
            worker_mtls: None,
            terminate_wait_timeout: Duration::from_secs(1),
            default_wait_timeout_ms: 1000,
            enable_batch_tier: false,
            stop: Arc::new(AtomicBool::new(false)),
            attaches: crate::console::AttachSlots::new(1),
            execs: crate::exec::ExecSlots::new(1),
            peer_key: None,
            tunnel_token_key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[0x42u8; 32]),
            tunnel_watch_rounds: std::sync::atomic::AtomicU64::new(0),
            attach_ticket_issuer: None,
            attach_ticket_ttl_ms: rvisor_protocol::DEFAULT_ATTACH_TICKET_TTL_MS,
            attach_ticket_edge_addr: None,
            admission_hold: crate::functions::ADMISSION_HOLD,
            admission_valid_ms: crate::functions::ADMISSION_VALID,
            admission_sample_stale: crate::functions::ADMISSION_SAMPLE_STALE,
            clock: None,
        }
    }

    fn make_ctx(auth_token: Option<&str>, meta: Vec<(&str, &str)>) -> RequestContext {
        RequestContext {
            method_id: METHOD_LIST_SANDBOXES,
            stream_id: 1,
            flags: 0,
            deadline_at: Instant::now() + Duration::from_secs(5),
            auth_token: auth_token.map(ToOwned::to_owned),
            metadata: meta
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }

    #[test]
    fn open_mode_returns_unauthenticated_and_rejects_signer_key_and_smuggling() {
        let state = make_state(None, Some("signer-tok-123"));

        // Open mode with no auth returns Unauthenticated (never Admin).
        let id = authenticate_rpc(&make_ctx(None, vec![]), &state).expect("open mode allowed");
        assert_eq!(id, AuthIdentity::Unauthenticated);

        // Signer key in auth_token -> Unauthenticated.
        assert_eq!(
            authenticate_rpc(&make_ctx(Some("signer-tok-123"), vec![]), &state)
                .unwrap_err()
                .code,
            StatusCode::Unauthenticated
        );

        // Signer key in authorization metadata -> Unauthenticated.
        assert_eq!(
            authenticate_rpc(
                &make_ctx(None, vec![("authorization", "Bearer signer-tok-123")]),
                &state
            )
            .unwrap_err()
            .code,
            StatusCode::Unauthenticated
        );

        // Signer key smuggled alongside another auth_token -> Unauthenticated.
        assert_eq!(
            authenticate_rpc(
                &make_ctx(
                    Some("other-tok"),
                    vec![("Authorization", "Bearer signer-tok-123")]
                ),
                &state
            )
            .unwrap_err()
            .code,
            StatusCode::Unauthenticated
        );

        // Dual auth smuggling even without signer key -> Unauthenticated.
        assert_eq!(
            authenticate_rpc(
                &make_ctx(Some("tok-a"), vec![("authorization", "Bearer tok-a")]),
                &state
            )
            .unwrap_err()
            .code,
            StatusCode::Unauthenticated
        );
    }

    #[test]
    fn auth_mode_rejects_dual_auth_and_non_graphic_tokens() {
        let state = make_state(Some("admin-secret"), None);

        // Dual auth with matching admin token in both channels -> Unauthenticated.
        assert_eq!(
            authenticate_rpc(
                &make_ctx(
                    Some("admin-secret"),
                    vec![("authorization", "Bearer admin-secret")]
                ),
                &state
            )
            .unwrap_err()
            .code,
            StatusCode::Unauthenticated
        );

        // Control chars, internal space, DEL, and non-ASCII -> Unauthenticated.
        for bad in [
            "admin-secret\r\n",
            "admin\0secret",
            "admin\x1fsecret",
            "admin\x7fsecret",
            "admin secret",
            "admin\u{00A0}secret",
        ] {
            assert_eq!(
                authenticate_rpc(&make_ctx(Some(bad), vec![]), &state)
                    .unwrap_err()
                    .code,
                StatusCode::Unauthenticated,
                "expected rejection for auth_token={bad:?}"
            );
            assert_eq!(
                authenticate_rpc(
                    &make_ctx(None, vec![("authorization", &format!("Bearer {bad}"))]),
                    &state
                )
                .unwrap_err()
                .code,
                StatusCode::Unauthenticated,
                "expected rejection for metadata={bad:?}"
            );
        }
    }

    #[test]
    fn rpc_auth_rejects_scoped_router_tokens_in_open_and_authenticated_modes() {
        for admin in [None, Some("admin-secret")] {
            let state = make_state(admin, None);
            let issued = state
                .router_tokens
                .issue(10, "svc-a", "router-1", 1_700_000_000_000)
                .expect("issue router token");
            let tok = issued.token.as_str();
            let bearer = format!("Bearer {tok}");

            for ctx in [
                make_ctx(Some(tok), vec![]),
                make_ctx(None, vec![("authorization", &bearer)]),
                make_ctx(None, vec![("authorization", tok)]),
                make_ctx(Some("other"), vec![("authorization", &bearer)]),
            ] {
                assert_eq!(
                    authenticate_rpc(&ctx, &state).unwrap_err().code,
                    StatusCode::PermissionDenied,
                    "router token must be rejected on RVRP (admin={admin:?})"
                );
            }
        }
    }
}
