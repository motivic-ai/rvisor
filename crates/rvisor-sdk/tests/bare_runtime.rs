#![forbid(unsafe_code)]

//! Unit and live `rvisor-infra-api` tests for `runtime: rvisor | bare` (#603).

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, CreateSandboxRequest, CreateTenantRequest, Error, JobRuntime,
    PreemptionOutcome, SandboxInfo, job_runtime_str, parse_digest, parse_job_runtime, parse_json,
};

const ADMIN_KEY: &str = "rvk_sdk_bare_runtime_admin";
const SPEC_HEX: &str = "2222222222222222222222222222222222222222222222222222222222222222";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-bare-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Api {
    child: Child,
    http: String,
    rpc: Option<String>,
    _dir: TempDir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

fn start_api(admin_key: Option<&str>, with_rpc: bool) -> Option<Api> {
    let Some(bin) = api_bin() else {
        eprintln!("skipping: build `rvisor-infra-api` first (cargo build --bin rvisor-infra-api)");
        return None;
    };
    let dir = TempDir::new("api");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(key) = admin_key {
        cmd.args(["--api-key", key]);
    }
    if with_rpc {
        cmd.args(["--rpc-listen", "127.0.0.1:0"]);
    }
    let mut api = Api {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http: String::new(),
        rpc: None,
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut http = None;
    let mut rpc = None;
    while http.is_none() || (with_rpc && rpc.is_none()) {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report its addresses");
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(a.to_owned());
        } else if let Some(a) = line.strip_prefix("rpc_listen=") {
            rpc = Some(a.to_owned());
        }
    }
    api.http = format!("http://{}", http.unwrap());
    api.rpc = rpc.map(|a| format!("rvrp://{a}"));
    Some(api)
}

#[test]
fn parse_and_format_job_runtime() {
    assert_eq!(job_runtime_str(JobRuntime::Rvisor), "rvisor");
    assert_eq!(job_runtime_str(JobRuntime::Bare), "bare");
    assert_eq!(parse_job_runtime("rvisor").unwrap(), JobRuntime::Rvisor);
    assert_eq!(parse_job_runtime("RVISOR").unwrap(), JobRuntime::Rvisor);
    assert_eq!(parse_job_runtime(" bare ").unwrap(), JobRuntime::Bare);
    assert_eq!(job_runtime_str(JobRuntime::Vivid), "vivid");
    assert_eq!(parse_job_runtime("vivid").unwrap(), JobRuntime::Vivid);
    assert_eq!(parse_job_runtime(" VIVID ").unwrap(), JobRuntime::Vivid);
    for bad in ["", "vm", "docker", "container"] {
        let err = parse_job_runtime(bad)
            .expect_err(&format!("expected error for `{bad}`"))
            .to_string();
        assert!(
            err.contains("`rvisor`, `bare`, or `vivid`"),
            "unexpected error for `{bad}`: {err}"
        );
    }
    assert!(rvisor_sdk::functions::parse_job_runtime("vivid").is_err());
    assert!(rvisor_sdk::functions::parse_job_runtime("VIVID").is_err());
    assert!(rvisor_sdk::workflows::parse_job_runtime("vivid").is_err());
    assert!(rvisor_sdk::workflows::parse_job_runtime("VIVID").is_err());
}

#[test]
fn sandbox_info_parses_runtime_in_json_and_kv_and_allows_omission() {
    let json_bare =
        parse_json(r#"{"job_id":"job-0000000000000001","state":"pending","runtime":"bare"}"#)
            .unwrap();
    let info = SandboxInfo::from_json_value(&json_bare).unwrap();
    assert_eq!(info.runtime, Some(JobRuntime::Bare));
    assert!(
        info.to_json_value()
            .to_json_string()
            .contains(r#""runtime":"bare""#)
    );

    let json_rvisor =
        parse_json(r#"{"job_id":"job-0000000000000002","state":"running","runtime":"rvisor"}"#)
            .unwrap();
    let info = SandboxInfo::from_json_value(&json_rvisor).unwrap();
    assert_eq!(info.runtime, Some(JobRuntime::Rvisor));

    let json_vivid =
        parse_json(r#"{"job_id":"job-000000000000000b","state":"pending","runtime":"vivid"}"#)
            .unwrap();
    let info = SandboxInfo::from_json_value(&json_vivid).unwrap();
    assert_eq!(info.runtime, Some(JobRuntime::Vivid));
    assert!(
        info.to_json_value()
            .to_json_string()
            .contains(r#""runtime":"vivid""#)
    );
    assert!(info.to_kv_text().contains("runtime=vivid\n"));

    let json_omitted =
        parse_json(r#"{"job_id":"job-0000000000000003","state":"pending"}"#).unwrap();
    let info = SandboxInfo::from_json_value(&json_omitted).unwrap();
    assert_eq!(info.runtime, None);

    let json_null =
        parse_json(r#"{"job_id":"job-000000000000000y","state":"pending","runtime":null}"#)
            .unwrap();
    let info = SandboxInfo::from_json_value(&json_null).unwrap();
    assert_eq!(info.runtime, None);

    let kv_bare = "job_id=job-0000000000000004\nstate=pending\nruntime=bare\n";
    let info = SandboxInfo::from_kv_text(kv_bare).unwrap();
    assert_eq!(info.runtime, Some(JobRuntime::Bare));

    let kv_vivid = "job_id=job-000000000000000c\nstate=pending\nruntime=vivid\n";
    let info = SandboxInfo::from_kv_text(kv_vivid).unwrap();
    assert_eq!(info.runtime, Some(JobRuntime::Vivid));

    let kv_omitted = "job_id=job-0000000000000005\nstate=pending\n";
    let info = SandboxInfo::from_kv_text(kv_omitted).unwrap();
    assert_eq!(info.runtime, None);

    for bad_payload in [
        r#"{"job_id":"job-0000000000000006","state":"pending","runtime":"vm"}"#,
        r#"{"job_id":"job-0000000000000007","state":"pending","runtime":""}"#,
        r#"{"job_id":"job-0000000000000008","state":"pending","runtime":123}"#,
        r#"{"job_id":"job-0000000000000009","state":"pending","runtime":true}"#,
        r#"{"job_id":"job-000000000000000a","state":"pending","runtime":{}}"#,
    ] {
        let bad_json = parse_json(bad_payload).unwrap();
        assert!(
            SandboxInfo::from_json_value(&bad_json).is_err(),
            "expected error for `{bad_payload}`"
        );
    }
}

#[test]
fn with_runtime_does_not_clobber_preemption_outcome() {
    let req = CreateSandboxRequest::new().with_runtime(JobRuntime::Bare);
    assert_eq!(req.runtime, Some(JobRuntime::Bare));
    assert_eq!(req.preemption_outcome, None);

    // Both builder orders preserve explicit preemption_outcome so the server can reject it.
    let runtime_first = CreateSandboxRequest::new()
        .with_runtime(JobRuntime::Bare)
        .with_preemption_outcome(PreemptionOutcome::Move);
    assert_eq!(
        runtime_first.preemption_outcome,
        Some(PreemptionOutcome::Move)
    );

    let preemption_first = CreateSandboxRequest::new()
        .with_preemption_outcome(PreemptionOutcome::Move)
        .with_runtime(JobRuntime::Bare);
    assert_eq!(
        preemption_first.preemption_outcome,
        Some(PreemptionOutcome::Move)
    );

    // Direct struct mutation leaves preemption_outcome as None (omitted on the wire).
    let mut direct = CreateSandboxRequest::new();
    direct.runtime = Some(JobRuntime::Bare);
    assert_eq!(direct.preemption_outcome, None);
}

#[test]
fn create_sandbox_request_serializes_vivid_runtime() {
    let req = CreateSandboxRequest::new().with_runtime(JobRuntime::Vivid);
    assert_eq!(req.runtime, Some(JobRuntime::Vivid));
    let json = req.to_json_value([0x11; 16]).unwrap().to_json_string();
    assert!(
        json.contains(r#""runtime":"vivid""#),
        "expected runtime=vivid in payload: {json}"
    );
}

#[test]
fn live_bare_runtime_auth_lifecycle_and_visibility() {
    let Some(api) = start_api(Some(ADMIN_KEY), false) else {
        return;
    };
    let spec = parse_digest(SPEC_HEX).unwrap();
    let admin = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();

    // Create a tenant and issue a tenant API key.
    admin.create_tenant(&CreateTenantRequest::new(1)).unwrap();
    let issued = admin.issue_tenant_key(1, Some("tenant-key"), None).unwrap();
    let tenant = Client::new(ClientConfig::new(&api.http).with_api_key(&issued.api_key)).unwrap();

    // 1. Tenant key is refused with 403 forbidden_runtime for bare runtime.
    let bare_req = CreateSandboxRequest::new()
        .with_runtime(JobRuntime::Bare)
        .with_spec_digest(spec)
        .with_memory_mib(64)
        .with_wait_ready(false);
    let err = tenant
        .create_sandbox(&bare_req)
        .expect_err("tenant must not create bare job");
    match &err {
        Error::HttpStatus { status, error, .. } => {
            assert_eq!(*status, 403, "err={err:?}");
            assert_eq!(error.as_deref(), Some("forbidden_runtime"), "err={err:?}");
        }
        other => panic!("expected 403 HttpStatus, got {other:?}"),
    }

    // 2. Tenant can still create an ordinary rvisor sandbox; create/get/list expose runtime=rvisor.
    let rvisor_req = CreateSandboxRequest::new()
        .with_runtime(JobRuntime::Rvisor)
        .with_memory_mib(64)
        .with_wait_ready(false);
    let rvisor_sb = tenant.create_sandbox(&rvisor_req).unwrap();
    assert_eq!(rvisor_sb.runtime, Some(JobRuntime::Rvisor));
    let fetched = tenant.get_sandbox(rvisor_sb.job_id).unwrap();
    assert_eq!(fetched.runtime, Some(JobRuntime::Rvisor));
    let listed = tenant.list_sandboxes().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].job_id, rvisor_sb.job_id);
    assert_eq!(listed[0].runtime, Some(JobRuntime::Rvisor));

    // 3. Admin key creates bare job; create/get/list expose runtime=bare.
    let bare_sb = admin.create_sandbox(&bare_req).unwrap();
    assert_eq!(bare_sb.runtime, Some(JobRuntime::Bare));
    let fetched_bare = admin.get_sandbox(bare_sb.job_id).unwrap();
    assert_eq!(fetched_bare.runtime, Some(JobRuntime::Bare));
    let admin_list = admin.list_sandboxes().unwrap();
    let bare_entry = admin_list
        .iter()
        .find(|s| s.job_id == bare_sb.job_id)
        .expect("bare job in admin list");
    assert_eq!(bare_entry.runtime, Some(JobRuntime::Bare));
    let rvisor_entry = admin_list
        .iter()
        .find(|s| s.job_id == rvisor_sb.job_id)
        .expect("rvisor job in admin list");
    assert_eq!(rvisor_entry.runtime, Some(JobRuntime::Rvisor));

    // 4. Bare job is invisible to tenant key (404 on get, omitted from list).
    let get_err = tenant
        .get_sandbox(bare_sb.job_id)
        .expect_err("bare job must be invisible to tenant");
    assert!(get_err.is_not_found(), "expected 404, got {get_err:?}");
    let tenant_list = tenant.list_sandboxes().unwrap();
    assert!(
        tenant_list.iter().all(|s| s.job_id != bare_sb.job_id),
        "bare job leaked into tenant list: {tenant_list:?}"
    );
}

#[test]
fn live_bare_runtime_fails_closed_in_open_mode() {
    let Some(api) = start_api(None, false) else {
        return;
    };
    let spec = parse_digest(SPEC_HEX).unwrap();
    let client = Client::new(ClientConfig::new(&api.http)).unwrap();
    let bare_req = CreateSandboxRequest::new()
        .with_runtime(JobRuntime::Bare)
        .with_spec_digest(spec)
        .with_wait_ready(false);
    let err = client
        .create_sandbox(&bare_req)
        .expect_err("open mode must not grant bare runtime");
    match &err {
        Error::HttpStatus { status, error, .. } => {
            assert_eq!(*status, 403, "err={err:?}");
            assert_eq!(error.as_deref(), Some("forbidden_runtime"), "err={err:?}");
        }
        other => panic!("expected 403 HttpStatus, got {other:?}"),
    }
}

#[test]
fn live_bare_runtime_falls_back_from_rvrp_to_http() {
    let Some(api) = start_api(Some(ADMIN_KEY), true) else {
        return;
    };
    let rpc_url = api.rpc.as_deref().expect("rpc_listen");
    let spec = parse_digest(SPEC_HEX).unwrap();

    // Client configured with both HTTP and RVRP endpoints.
    let rpc_client = Client::new(
        ClientConfig::new(&api.http)
            .with_api_key(ADMIN_KEY)
            .with_rpc_url(rpc_url),
    )
    .unwrap();
    let http_client = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();

    let bare_req = CreateSandboxRequest::new()
        .with_runtime(JobRuntime::Bare)
        .with_spec_digest(spec)
        .with_memory_mib(64)
        .with_wait_ready(false);

    // Must fall back to HTTP rather than silently dropping runtime=bare over RVRP.
    let created = rpc_client.create_sandbox(&bare_req).unwrap();
    assert_eq!(
        created.runtime,
        Some(JobRuntime::Bare),
        "expected HTTP fallback returning runtime=bare"
    );

    // Confirm on the server via HTTP GET that the persisted job really has runtime=bare.
    let fetched = http_client.get_sandbox(created.job_id).unwrap();
    assert_eq!(fetched.runtime, Some(JobRuntime::Bare));
}

#[test]
fn live_bare_runtime_preemption_outcome_builder_orders_and_direct_mutation() {
    let Some(api) = start_api(Some(ADMIN_KEY), false) else {
        return;
    };
    let spec = parse_digest(SPEC_HEX).unwrap();
    let admin = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();

    // 1. Both builder orders with explicit Move + Bare must be rejected 400 by the server.
    let preemption_first = CreateSandboxRequest::new()
        .with_preemption_outcome(PreemptionOutcome::Move)
        .with_runtime(JobRuntime::Bare)
        .with_spec_digest(spec)
        .with_wait_ready(false);
    let runtime_first = CreateSandboxRequest::new()
        .with_runtime(JobRuntime::Bare)
        .with_preemption_outcome(PreemptionOutcome::Move)
        .with_spec_digest(spec)
        .with_wait_ready(false);

    for (label, req) in [
        ("preemption_first", &preemption_first),
        ("runtime_first", &runtime_first),
    ] {
        let err = admin
            .create_sandbox(req)
            .expect_err(&format!("{label}: bare + Move must be rejected"));
        match &err {
            Error::HttpStatus { status, .. } => {
                assert_eq!(*status, 400, "{label}: expected 400, got {err:?}");
            }
            other => panic!("{label}: expected 400 HttpStatus, got {other:?}"),
        }
    }

    // 2. Direct struct mutation omits preemption_outcome and succeeds (201) with server default Terminate.
    let mut direct = CreateSandboxRequest::new();
    direct.runtime = Some(JobRuntime::Bare);
    direct.spec_digest = Some(spec);
    direct.wait_ready = Some(false);
    assert_eq!(direct.preemption_outcome, None);
    let created = admin
        .create_sandbox(&direct)
        .expect("direct struct mutation bare create should succeed");
    assert_eq!(created.runtime, Some(JobRuntime::Bare));
    assert_eq!(
        created.preemption_outcome,
        Some(PreemptionOutcome::Terminate)
    );
}
