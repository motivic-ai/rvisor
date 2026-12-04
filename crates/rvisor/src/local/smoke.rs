use std::thread;
use std::time::{Duration, Instant};

use rvisor_sdk::{
    Client, ClientConfig, CreateSandboxRequest, ExecRequest, ForkRequest, JobTier,
    PreemptionOutcome, SnapshotMode, SnapshotRequest, TerminateOutcome, WaitOptions,
    generate_request_id,
};

use crate::json::{JsonObject, JsonValue};

use super::config::{EffectiveBackend, LocalUpOptions};
use super::process::install_termination_flag;
use super::stack::LocalStack;

pub struct SmokeReport {
    pub backend: EffectiveBackend,
    pub strict_g1: bool,
    pub api_url: String,
    pub rpc_url: Option<String>,
    pub job_id: String,
    pub idempotent_retry_matched: bool,
    pub workers_count: usize,
    pub terminate_status: String,
    pub exit_code: i32,
    pub exit_count: u64,
    pub m2_m3_status: String,
    pub guest: Option<String>,
    pub create_to_ready_us: Option<u64>,
    pub terminate_to_exit_us: Option<u64>,
    pub sigterm_retried: bool,
    pub elapsed_ms: u64,
}

impl SmokeReport {
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("ok".into(), JsonValue::Bool(true));
        obj.insert("backend".into(), JsonValue::from(self.backend.as_str()));
        obj.insert("simulator".into(), JsonValue::Bool(self.backend.is_sim()));
        obj.insert("strict_g1".into(), JsonValue::Bool(self.strict_g1));
        obj.insert("api_url".into(), JsonValue::from(self.api_url.as_str()));
        obj.insert(
            "rpc_url".into(),
            self.rpc_url
                .as_deref()
                .map_or(JsonValue::Null, JsonValue::from),
        );
        obj.insert("job_id".into(), JsonValue::from(self.job_id.as_str()));
        obj.insert(
            "idempotent_retry_matched".into(),
            JsonValue::Bool(self.idempotent_retry_matched),
        );
        obj.insert(
            "workers_count".into(),
            JsonValue::from(self.workers_count as u64),
        );
        obj.insert(
            "terminate_status".into(),
            JsonValue::from(self.terminate_status.as_str()),
        );
        obj.insert("exit_code".into(), JsonValue::from(self.exit_code));
        obj.insert("exit_count".into(), JsonValue::from(self.exit_count));
        obj.insert(
            "m2_m3_status".into(),
            JsonValue::from(self.m2_m3_status.as_str()),
        );
        if let Some(ref guest) = self.guest {
            obj.insert("guest".into(), JsonValue::from(guest.as_str()));
        }
        if let Some(us) = self.create_to_ready_us {
            obj.insert("create_to_ready_us".into(), JsonValue::from(us));
        }
        if let Some(us) = self.terminate_to_exit_us {
            obj.insert("terminate_to_exit_us".into(), JsonValue::from(us));
        }
        obj.insert(
            "sigterm_retried".into(),
            JsonValue::Bool(self.sigterm_retried),
        );
        obj.insert("elapsed_ms".into(), JsonValue::from(self.elapsed_ms));
        JsonValue::Object(obj)
    }
}

/// Warden `Ready` precedes the guest's own `rt_sigaction(SIGTERM)`, so wait before terminating.
/// Issue #338 tracks a guest-driven ready signal to replace both settles.
pub const GUEST_SIGTERM_SETTLE: Duration = Duration::from_millis(250);
pub const GUEST_SIGTERM_RETRY_SETTLE: Duration = Duration::from_secs(1);
/// `128 + SIGTERM`: the guest died by the default action before installing its handler.
pub const SIGTERM_DEFAULT_EXIT: i32 = 143;

/// Run an end-to-end smoke suite against a fresh ephemeral local stack and cleanly tear it down.
pub fn run_local_smoke(opts: &LocalUpOptions) -> Result<SmokeReport, String> {
    let start = Instant::now();
    let shutdown = install_termination_flag();
    let stack = LocalStack::start_with_shutdown(opts, Some(&shutdown))?;

    if stack.backend().is_sim() {
        eprintln!(
            "[rvisor local smoke] SIMULATOR MODE: verifying API v1 contract against in-process simulator (NOT a real warden)."
        );
    } else {
        eprintln!(
            "[rvisor local smoke] running against {} at {}",
            stack.backend().as_str(),
            stack.api_url()
        );
    }

    let mut cfg = ClientConfig::new(stack.api_url());
    if let Some(ref key) = opts.api_key {
        cfg = cfg.with_api_key(key);
    }
    if let Some(rpc_url) = stack.rpc_url() {
        cfg = cfg.with_rpc_url(rpc_url);
    }
    let client = Client::new(cfg).map_err(|e| e.to_string())?;

    // 1. Health check.
    let health = client
        .health()
        .map_err(|e| format!("health check failed: {e}"))?;
    if !health.is_ok() {
        return Err(format!(
            "healthz returned non-ok status `{}`",
            health.status
        ));
    }

    // 2. Create + idempotent retry. A seeded real guest is created with `wait`.
    let req_id = generate_request_id();
    let mut create_req = CreateSandboxRequest::new()
        .with_request_id(req_id)
        .with_image("rvisor/smoke")
        .with_tier(JobTier::OnDemand)
        .with_preemption_outcome(PreemptionOutcome::Move);
    if let Some(guest) = stack.guest() {
        create_req = create_req
            .with_image(rvisor_blob::hex_encode(&guest.image_id))
            .with_command(vec![guest.name.clone()])
            .with_wait(true);
    }
    let create_start = Instant::now();
    let created = client
        .create_sandbox(&create_req)
        .map_err(|e| format!("create failed: {e}"))?;
    let create_to_ready = create_start.elapsed();
    let retry = client
        .create_sandbox(&create_req)
        .map_err(|e| format!("idempotent create retry failed: {e}"))?;
    if created.job_id != retry.job_id {
        return Err(format!(
            "idempotent retry returned different job_id ({} vs {})",
            created.id_string(),
            retry.id_string()
        ));
    }

    // 3. Get, list, workers.
    let fetched = client
        .get_sandbox(created.job_id)
        .map_err(|e| format!("get_sandbox failed: {e}"))?;
    if fetched.job_id != created.job_id {
        return Err("get_sandbox returned mismatched job_id".into());
    }
    if stack.guest().is_some() && fetched.state != "running" {
        return Err(format!(
            "expected real guest to be running after wait create, got state `{}`",
            fetched.state
        ));
    }
    let listed = client
        .list_sandboxes()
        .map_err(|e| format!("list_sandboxes failed: {e}"))?;
    if !listed.iter().any(|s| s.job_id == created.job_id) {
        return Err("created sandbox not found in list_sandboxes".into());
    }
    let mut admin_cfg = ClientConfig::new(stack.internal_api_url().unwrap_or(stack.api_url()));
    if let Some(ref key) = opts.api_key {
        admin_cfg = admin_cfg.with_api_key(key);
    }
    let admin = rvisor_sdk::AdminClient::new(admin_cfg).map_err(|e| e.to_string())?;
    let workers = admin
        .list_workers()
        .map_err(|e| format!("list_workers failed: {e}"))?;

    // 4. Probe M2/M3 endpoints before terminate (verify 501 in strict G1, or simulated responses).
    let m2_m3_status = if opts.strict_g1 {
        let exec_err = client
            .exec_sandbox(created.job_id, &ExecRequest::new(["echo", "smoke"]))
            .err()
            .ok_or_else(|| "expected 501 for exec in --strict-g1 mode".to_owned())?;
        if !exec_err.is_not_implemented() {
            return Err(format!(
                "expected 501 for exec in --strict-g1, got: {exec_err}"
            ));
        }
        let snap_err = client
            .snapshot_sandbox(created.job_id, &SnapshotRequest::new(SnapshotMode::Pass))
            .err()
            .ok_or_else(|| "expected 501 for snapshot in --strict-g1 mode".to_owned())?;
        if !snap_err.is_not_implemented() {
            return Err(format!(
                "expected 501 for snapshot in --strict-g1, got: {snap_err}"
            ));
        }
        // The API serves fork; only the simulator still refuses it in this mode.
        if stack.backend().is_sim() {
            let fork_err = client
                .fork_sandbox(created.job_id, &ForkRequest::new())
                .err()
                .ok_or_else(|| "expected 501 for fork in --strict-g1 mode".to_owned())?;
            if !fork_err.is_not_implemented() {
                return Err(format!(
                    "expected 501 for fork in --strict-g1, got: {fork_err}"
                ));
            }
        }
        "strict-g1-501".to_owned()
    } else if stack.backend().is_sim() {
        let exec_resp = client
            .exec_sandbox(created.job_id, &ExecRequest::new(["echo", "smoke"]))
            .map_err(|e| format!("sim exec failed: {e}"))?;
        if exec_resp.exit_code != 0 || exec_resp.stdout.trim() != "smoke" {
            return Err(format!("unexpected sim exec output: {exec_resp:?}"));
        }
        let snap = client
            .snapshot_sandbox(created.job_id, &SnapshotRequest::new(SnapshotMode::Pass))
            .map_err(|e| format!("sim snapshot failed: {e}"))?;
        if snap.snapshot_id.is_empty() {
            return Err("empty snapshot_id from sim snapshot".into());
        }
        let forked = client
            .fork_sandbox(created.job_id, &ForkRequest::new())
            .map_err(|e| format!("sim fork failed: {e}"))?;
        let _ = client.terminate_sandbox(forked.job_id, None);
        "simulated-ok".to_owned()
    } else {
        "skipped-real-g1".to_owned()
    };

    // 5. Terminate + verify exact-once exit (exit_code=0, exit_count=1).
    let sigterm = |job_id, settle| -> Result<_, String> {
        if stack.guest().is_some() {
            thread::sleep(settle);
        }
        let term_start = Instant::now();
        let term = client
            .terminate_sandbox(job_id, Some(5000))
            .map_err(|e| format!("terminate failed: {e}"))?;
        let exited = client
            .wait_for_exit(
                job_id,
                WaitOptions::new()
                    .with_poll_interval(Duration::from_millis(5))
                    .with_timeout(Duration::from_secs(10)),
            )
            .map_err(|e| format!("wait_for_exit failed: {e}"))?;
        let exit = exited
            .exit
            .ok_or_else(|| "sandbox reported exited without exit record".to_owned())?;
        Ok((term, exit, term_start.elapsed()))
    };
    let mut job_id = created.job_id;
    let (mut term, mut exit, mut terminate_to_exit) = sigterm(job_id, GUEST_SIGTERM_SETTLE)?;
    let sigterm_retried = stack.guest().is_some() && exit.exit_code == SIGTERM_DEFAULT_EXIT;
    if sigterm_retried {
        eprintln!(
            "[rvisor local smoke] guest {} exited {SIGTERM_DEFAULT_EXIT}: SIGTERM beat its handler; retrying once with a fresh guest",
            created.id_string()
        );
        let retry_req = create_req.clone().with_request_id(generate_request_id());
        job_id = client
            .create_sandbox(&retry_req)
            .map_err(|e| format!("retry create failed: {e}"))?
            .job_id;
        (term, exit, terminate_to_exit) = sigterm(job_id, GUEST_SIGTERM_RETRY_SETTLE)?;
    }
    if exit.exit_code != 0 || exit.exit_count != 1 {
        return Err(format!(
            "expected exit_code=0 and exit_count=1, got exit_code={} exit_count={}",
            exit.exit_code, exit.exit_count
        ));
    }

    // Second terminate should report already_exited and preserve exit_count=1.
    let term2 = client
        .terminate_sandbox(job_id, None)
        .map_err(|e| format!("second terminate failed: {e}"))?;
    if term2.status != TerminateOutcome::AlreadyExited {
        return Err(format!(
            "expected second terminate to report already_exited, got {:?}",
            term2.status
        ));
    }

    Ok(SmokeReport {
        backend: stack.backend(),
        strict_g1: stack.strict_g1(),
        api_url: stack.api_url().to_owned(),
        rpc_url: stack.rpc_url().map(ToOwned::to_owned),
        job_id: job_id.to_string(),
        idempotent_retry_matched: true,
        workers_count: workers.len(),
        terminate_status: term.status.as_str().to_owned(),
        exit_code: exit.exit_code,
        exit_count: exit.exit_count,
        m2_m3_status,
        guest: stack.guest().map(|g| g.name.clone()),
        create_to_ready_us: stack.guest().map(|_| create_to_ready.as_micros() as u64),
        terminate_to_exit_us: stack.guest().map(|_| terminate_to_exit.as_micros() as u64),
        sigterm_retried,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}
