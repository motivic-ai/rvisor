#![forbid(unsafe_code)]

//! Unit, validation, JSON roundtrip, and live `rvisor-infra-api` integration tests
//! for `/v1/functions*`, `/v1/internal/functions`, `/v1/triggers/cron*`, and
//! `/v1/internal/triggers/cron`.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, CreateCronTriggerRequest, CreateFunctionPoolRequest, CreateTenantRequest,
    CronTrigger, CronTriggerList, DeleteCronTriggerResponse, DeleteFunctionPoolResponse, Error,
    FunctionPool, FunctionPoolList, FunctionQueueSample, FunctionRevision, FunctionRevisionStatus,
    FunctionStatus, JobRuntime, JobTier, MAX_SCALE_WINDOW_MS, RetireFunctionRevisionResponse,
    ScaleFunctionRequest, ScaleFunctionResponse, UpdateCronTriggerRequest,
    UpdateFunctionPoolRequest, parse_json, validate_cron_trigger_name, validate_function_name,
};

const ADMIN_KEY: &str = "rvk_sdk_fn_cron_test_admin";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-fn-cron-{label}-{}-{}",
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

struct LiveApi {
    child: Child,
    http_url: String,
    _dir: TempDir,
}

impl Drop for LiveApi {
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

fn start_live_api() -> Option<LiveApi> {
    let Some(bin) = api_bin() else {
        eprintln!("skipping live test: build `rvisor-infra-api` first");
        return None;
    };
    let dir = TempDir::new("live");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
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
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening address");
        if let Some(addr) = line.strip_prefix("listening=") {
            api.http_url = format!("http://{addr}");
            break;
        }
    }
    Some(api)
}

#[test]
fn function_and_cron_name_validation_enforces_dns_label_rules() {
    for good in ["a", "0", "infer", "my-func-1", &"a".repeat(63)] {
        assert!(validate_function_name(good).is_ok(), "expected ok: {good}");
        assert!(
            validate_cron_trigger_name(good).is_ok(),
            "expected ok: {good}"
        );
    }
    for bad in [
        "",
        "-abc",
        "abc-",
        "Upper",
        "under_score",
        "has space",
        "has.dot",
        "../evil",
        "a/b",
        &"a".repeat(64),
    ] {
        assert!(
            matches!(validate_function_name(bad), Err(Error::InvalidInput(_))),
            "expected err for function name: {bad:?}"
        );
        assert!(
            matches!(validate_cron_trigger_name(bad), Err(Error::InvalidInput(_))),
            "expected err for trigger name: {bad:?}"
        );
    }
}

#[test]
fn function_and_cron_json_roundtrips() {
    let rev1 = FunctionRevision {
        revision: 1,
        queue_object_id: 77,
        image: Some("registry.local/infer:v1".to_owned()),
        spec_digest: None,
        created_at_unix_ms: 1_700_000_000_000,
        current: true,
    };
    let pool = FunctionPool {
        name: "infer".to_owned(),
        tenant_id: 2,
        revision: 1,
        image: Some("registry.local/infer:v1".to_owned()),
        spec_digest: None,
        queue_object_id: 77,
        shape_class: 1,
        cpu_millis: 2000,
        memory_mib: 1024,
        tier: JobTier::Spot,
        runtime: JobRuntime::Rvisor,
        target_concurrency: 4,
        max_concurrency: 8,
        min_replicas: 1,
        max_replicas: 16,
        buffer_replicas: 1,
        scaleup_window_ms: 5_000,
        scaledown_window_ms: 60_000,
        stale_after_ms: 10_000,
        queue_age_target_ms: Some(250),
        created_at_unix_ms: 1_700_000_000_000,
        updated_at_unix_ms: 1_700_000_001_000,
        next_revision: Some(2),
        revisions: Some(vec![rev1]),
        current: None,
    };
    let pool_rt = FunctionPool::from_json_value(&pool.to_json_value()).unwrap();
    assert_eq!(pool, pool_rt);

    // Unknown future fields are ignored cleanly.
    let mut with_extra = pool.to_json_value();
    if let rvisor_sdk::JsonValue::Object(ref mut obj) = with_extra {
        obj.insert("future_field".into(), rvisor_sdk::JsonValue::from("ok"));
    }
    assert_eq!(FunctionPool::from_json_value(&with_extra).unwrap(), pool);

    // Status roundtrip with both None and Some(FunctionQueueSample).
    let status = FunctionStatus {
        name: "infer".to_owned(),
        revisions: vec![
            FunctionRevisionStatus {
                revision: 1,
                current: false,
                desired: 0,
                starting: 0,
                ready: 0,
                stopping: 0,
                sample: None,
            },
            FunctionRevisionStatus {
                revision: 2,
                current: true,
                desired: 2,
                starting: 1,
                ready: 1,
                stopping: 0,
                sample: Some(FunctionQueueSample {
                    queued: 5,
                    in_flight: 2,
                    oldest_queued_age_ms: 42,
                    sampled_at_unix_ms: 1_700_000_005_000,
                }),
            },
        ],
    };
    let status_json = status.to_json_value().to_json_string();
    assert!(status_json.contains(r#""queued":null"#));
    let status_rt = FunctionStatus::from_json_value(&parse_json(&status_json).unwrap()).unwrap();
    assert_eq!(status, status_rt);

    // Partial queue sample must fail strictly.
    let partial = parse_json(
        r#"{"revision":1,"current":true,"desired":0,"starting":0,"ready":0,"stopping":0,"queued":1,"in_flight":null,"oldest_queued_age_ms":null,"sampled_at_unix_ms":null}"#,
    )
    .unwrap();
    assert!(matches!(
        FunctionRevisionStatus::from_json_value(&partial),
        Err(Error::Protocol(_))
    ));

    let retire = RetireFunctionRevisionResponse {
        deleted: true,
        name: "infer".to_owned(),
        revision: 2,
    };
    assert_eq!(
        RetireFunctionRevisionResponse::from_json_value(&retire.to_json_value()).unwrap(),
        retire
    );

    let scale_resp = ScaleFunctionResponse {
        revision: 1,
        desired: 2,
        starting: 1,
        ready: 1,
        stopping: 0,
    };
    assert_eq!(
        ScaleFunctionResponse::from_json_value(&scale_resp.to_json_value()).unwrap(),
        scale_resp
    );

    let list = FunctionPoolList {
        functions: vec![pool.clone()],
    };
    let list_rt = FunctionPoolList::from_json_value(&list.to_json_value()).unwrap();
    assert_eq!(list, list_rt);

    let del = DeleteFunctionPoolResponse {
        deleted: true,
        name: "infer".to_owned(),
    };
    let del_rt = DeleteFunctionPoolResponse::from_json_value(&del.to_json_value()).unwrap();
    assert_eq!(del, del_rt);

    // Patch serializes explicit null for cleared fields, includes max_concurrency & expected_revision,
    // and omits untouched fields.
    let patch_json = UpdateFunctionPoolRequest::new()
        .with_min_replicas(2)
        .with_max_concurrency(8)
        .with_expected_revision(2)
        .clear_queue_age_target_ms()
        .clear_spec_digest()
        .to_json_value()
        .unwrap()
        .to_json_string();
    let parsed = parse_json(&patch_json).unwrap();
    assert_eq!(parsed.get("min_replicas").and_then(|v| v.as_u64()), Some(2));
    assert_eq!(
        parsed.get("max_concurrency").and_then(|v| v.as_u64()),
        Some(8)
    );
    assert_eq!(
        parsed.get("expected_revision").and_then(|v| v.as_u64()),
        Some(2)
    );
    assert!(parsed.get("queue_age_target_ms").unwrap().is_null());
    assert!(parsed.get("spec_digest").unwrap().is_null());
    assert!(parsed.get("image").is_none());

    // Cron trigger roundtrip with null optional fields.
    let trigger = CronTrigger {
        schedule_id: 7,
        tenant_id: 3,
        name: "nightly".to_owned(),
        expr: "0 2 * * *".to_owned(),
        target_function: Some("backup-fn".to_owned()),
        target_image: None,
        spec_digest: None,
        at_least_once: true,
        cancel_existing_run: false,
        enabled: true,
        next_firing_unix_sec: Some(1_700_006_400),
        last_fired_unix_sec: None,
        created_at_unix_ms: 1_700_000_000_000,
        updated_at_unix_ms: 1_700_000_000_000,
    };
    let trig_json = trigger.to_json_value().to_json_string();
    assert!(trig_json.contains(r#""target_image":null"#));
    assert!(trig_json.contains(r#""last_fired_unix_sec":null"#));
    let trig_rt = CronTrigger::from_json_value(&parse_json(&trig_json).unwrap()).unwrap();
    assert_eq!(trigger, trig_rt);

    let trig_list = CronTriggerList {
        triggers: vec![trigger],
    };
    let trig_list_rt = CronTriggerList::from_json_value(&trig_list.to_json_value()).unwrap();
    assert_eq!(trig_list, trig_list_rt);

    let del_trig = DeleteCronTriggerResponse {
        deleted: true,
        name: "nightly".to_owned(),
    };
    let del_trig_rt =
        DeleteCronTriggerResponse::from_json_value(&del_trig.to_json_value()).unwrap();
    assert_eq!(del_trig, del_trig_rt);
}

#[test]
fn client_side_validation_rejects_invalid_function_and_cron_inputs() {
    let client = Client::connect("http://127.0.0.1:1").unwrap();

    // Missing both image and spec_digest.
    let missing_img = CreateFunctionPoolRequest::new("infer", 10);
    assert!(matches!(
        client.create_function(&missing_img),
        Err(Error::InvalidInput(_))
    ));

    // Zero queue_object_id / cpu / memory / concurrency / stale_after / queue_age_target.
    for bad in [
        CreateFunctionPoolRequest::new("infer", 0).with_image("img"),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_cpu_millis(0),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_memory_mib(0),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_target_concurrency(0),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_max_concurrency(0),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_target_concurrency(4)
            .with_max_concurrency(2),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_min_replicas(10)
            .with_max_replicas(5),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_scaleup_window_ms(MAX_SCALE_WINDOW_MS + 1),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_scaledown_window_ms(MAX_SCALE_WINDOW_MS + 1),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_stale_after_ms(0),
        CreateFunctionPoolRequest::new("infer", 1)
            .with_image("img")
            .with_queue_age_target_ms(0),
    ] {
        assert!(matches!(
            client.create_function(&bad),
            Err(Error::InvalidInput(_))
        ));
    }

    // Bad path segments on get/status/rollback/retire/delete.
    for bad_seg in ["", "..", "a/b", "a?b", "a b"] {
        assert!(matches!(
            client.get_function(bad_seg, None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            client.get_function_status(bad_seg, None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            client.rollback_function(bad_seg, 1, None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            client.retire_function_revision(bad_seg, 1, None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            client.delete_function(bad_seg, None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            client.get_cron_trigger(bad_seg, None),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            client.delete_cron_trigger(bad_seg, None),
            Err(Error::InvalidInput(_))
        ));
    }

    // Revision 0 and invalid scale/update inputs.
    assert!(matches!(
        client.rollback_function("infer", 0, None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.retire_function_revision("infer", 0, None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_target_concurrency(4)
                .with_max_concurrency(2),
            None,
        ),
        Err(Error::InvalidInput(_))
    ));
    let sample = FunctionQueueSample {
        queued: 1,
        in_flight: 0,
        oldest_queued_age_ms: 10,
        sampled_at_unix_ms: 100,
    };
    assert!(matches!(
        client.scale_internal_function(&ScaleFunctionRequest::new(
            1,
            "infer",
            0,
            1,
            sample.clone()
        )),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.scale_internal_function(&ScaleFunctionRequest::new(1, "BAD", 1, 1, sample)),
        Err(Error::InvalidInput(_))
    ));

    // Cron create validations.
    for bad in [
        CreateCronTriggerRequest::new("nightly", "0 2 * * *"), // no target
        CreateCronTriggerRequest::new("BAD", "0 2 * * *").with_target_function("fn"),
        CreateCronTriggerRequest::new("nightly", "* * * *").with_target_function("fn"),
        CreateCronTriggerRequest::new("nightly", "0 2 * * *")
            .with_target_function("fn")
            .with_tenant_id(0),
        CreateCronTriggerRequest::new("nightly", "0 2 * * *").with_target_function("   "),
    ] {
        assert!(matches!(
            client.create_cron_trigger(&bad),
            Err(Error::InvalidInput(_))
        ));
    }

    // Zero tenant_id on list/get/delete.
    assert!(matches!(
        client.list_functions(Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.list_cron_triggers(Some(0)),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn live_api_functions_crud_isolation_and_internal_discovery() {
    let Some(api) = start_live_api() else {
        return;
    };
    let admin = Client::new(ClientConfig::new(&api.http_url).with_api_key(ADMIN_KEY)).unwrap();
    let unauth = Client::connect(&api.http_url).unwrap();

    // Provision two tenants with distinct API keys.
    let mut t10 = CreateTenantRequest::new(10);
    t10.name = Some("fn-tenant-a".to_owned());
    admin.create_tenant(&t10).unwrap();
    let mut t20 = CreateTenantRequest::new(20);
    t20.name = Some("fn-tenant-b".to_owned());
    admin.create_tenant(&t20).unwrap();
    let key_a = admin
        .issue_tenant_key(10, Some("k-a"), None)
        .unwrap()
        .api_key;
    let key_b = admin
        .issue_tenant_key(20, Some("k-b"), None)
        .unwrap()
        .api_key;
    let tenant_a = Client::new(ClientConfig::new(&api.http_url).with_api_key(key_a)).unwrap();
    let tenant_b = Client::new(ClientConfig::new(&api.http_url).with_api_key(key_b)).unwrap();

    // Unauthenticated -> 401.
    assert_eq!(
        unauth.list_functions(None).unwrap_err().status_code(),
        Some(401)
    );
    assert_eq!(
        unauth.list_internal_functions().unwrap_err().status_code(),
        Some(401)
    );

    // Non-admin /v1/internal/functions -> 403.
    assert_eq!(
        tenant_a
            .list_internal_functions()
            .unwrap_err()
            .status_code(),
        Some(403)
    );

    // Non-admin runtime: bare -> 403.
    let bare_req = CreateFunctionPoolRequest::new("bare-fn", 100)
        .with_image("registry.local/bare:v1")
        .with_runtime(JobRuntime::Bare);
    assert_eq!(
        tenant_a
            .create_function(&bare_req)
            .unwrap_err()
            .status_code(),
        Some(403)
    );

    // Tenant spoof -> 403.
    let spoof_req = CreateFunctionPoolRequest::new("spoof", 101)
        .with_image("registry.local/img:v1")
        .with_tenant_id(20);
    assert_eq!(
        tenant_a
            .create_function(&spoof_req)
            .unwrap_err()
            .status_code(),
        Some(403)
    );

    // Tenant A creates "infer" with defaults.
    let created = tenant_a
        .create_function(
            &CreateFunctionPoolRequest::new("infer", 77)
                .with_image("registry.local/infer:v1")
                .with_target_concurrency(2)
                .with_max_concurrency(6),
        )
        .expect("create function");
    assert_eq!(created.name, "infer");
    assert_eq!(created.tenant_id, 10);
    assert_eq!(created.revision, 1);
    assert_eq!(created.next_revision, Some(2));
    assert_eq!(created.queue_object_id, 77);
    assert_eq!(created.tier, JobTier::Spot);
    assert_eq!(created.runtime, JobRuntime::Rvisor);
    assert_eq!(created.target_concurrency, 2);
    assert_eq!(created.max_concurrency, 6);
    assert_eq!(created.min_replicas, 0);
    assert_eq!(created.max_replicas, 16);
    assert_eq!(created.revisions.as_ref().unwrap().len(), 1);
    assert!(created.revisions.as_ref().unwrap()[0].current);

    // Status initially reports sample = None.
    let status0 = tenant_a.get_function_status("infer", None).expect("status");
    assert_eq!(status0.name, "infer");
    assert_eq!(status0.revisions.len(), 1);
    assert_eq!(status0.revisions[0].revision, 1);
    assert!(status0.revisions[0].current);
    assert_eq!(status0.revisions[0].sample, None);

    // Non-admin /v1/internal/functions/scale -> 403.
    let sample = FunctionQueueSample {
        queued: 3,
        in_flight: 1,
        oldest_queued_age_ms: 25,
        sampled_at_unix_ms: 1_700_000_005_000,
    };
    assert_eq!(
        tenant_a
            .scale_internal_function(&ScaleFunctionRequest::new(
                10,
                "infer",
                1,
                0,
                sample.clone()
            ))
            .unwrap_err()
            .status_code(),
        Some(403)
    );
    // Admin /v1/internal/functions/scale with desired=0 records the queue sample.
    let scaled = admin
        .scale_internal_function(&ScaleFunctionRequest::new(
            10,
            "infer",
            1,
            0,
            sample.clone(),
        ))
        .expect("admin scale");
    assert_eq!(scaled.revision, 1);
    assert_eq!(scaled.desired, 0);
    let status1 = tenant_a.get_function_status("infer", None).unwrap();
    assert_eq!(status1.revisions[0].sample, Some(sample));

    // Duplicate -> 409.
    assert_eq!(
        tenant_a
            .create_function(
                &CreateFunctionPoolRequest::new("infer", 77).with_image("registry.local/infer:v1"),
            )
            .unwrap_err()
            .status_code(),
        Some(409)
    );

    // Tenant B can create its own "infer" and cannot see tenant A's "only-a".
    tenant_a
        .create_function(
            &CreateFunctionPoolRequest::new("only-a", 78).with_image("registry.local/a:v1"),
        )
        .unwrap();
    tenant_b
        .create_function(
            &CreateFunctionPoolRequest::new("infer", 202).with_image("registry.local/b:v1"),
        )
        .unwrap();

    assert!(
        tenant_b
            .get_function("only-a", None)
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        tenant_b
            .update_function(
                "only-a",
                &UpdateFunctionPoolRequest::new().with_min_replicas(1),
                None,
            )
            .unwrap_err()
            .is_not_found()
    );
    assert!(
        tenant_b
            .delete_function("only-a", None)
            .unwrap_err()
            .is_not_found()
    );

    // Admin can create a bare function and list all via /v1/internal/functions.
    let bare_created = admin.create_function(&bare_req).expect("admin bare");
    assert_eq!(bare_created.runtime, JobRuntime::Bare);

    let internal = admin.list_internal_functions().expect("internal functions");
    assert_eq!(internal.functions.len(), 4);

    let t10_list = admin.list_functions(Some(10)).unwrap();
    assert_eq!(t10_list.functions.len(), 2);

    // PATCH with wrong expected_revision -> Error::RevisionConflict with next_revision = Some(2).
    let conflict = tenant_a
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_image("registry.local/infer:v2")
                .with_queue_object_id(79)
                .with_expected_revision(9),
            None,
        )
        .unwrap_err();
    assert!(conflict.is_revision_conflict());
    assert_eq!(conflict.status_code(), Some(409));
    assert!(matches!(
        conflict,
        Error::RevisionConflict {
            next_revision: Some(2),
            ..
        }
    ));

    // Scaling-only PATCH with expected_revision -> RevisionConflict with next_revision = None.
    let scaling_conflict = tenant_a
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_min_replicas(1)
                .with_expected_revision(2),
            None,
        )
        .unwrap_err();
    assert!(matches!(
        scaling_conflict,
        Error::RevisionConflict {
            next_revision: None,
            ..
        }
    ));

    // PATCH updates fields, creates revision 2 with matching expected_revision, and clears queue_age_target_ms.
    let patched = tenant_a
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_image("registry.local/infer:v2")
                .with_queue_object_id(79)
                .with_tier(JobTier::OnDemand)
                .with_max_concurrency(10)
                .with_min_replicas(2)
                .with_max_replicas(32)
                .with_queue_age_target_ms(250)
                .with_expected_revision(2),
            None,
        )
        .unwrap();
    assert_eq!(patched.revision, 2);
    assert_eq!(patched.next_revision, Some(3));
    assert_eq!(patched.image.as_deref(), Some("registry.local/infer:v2"));
    assert_eq!(patched.tier, JobTier::OnDemand);
    assert_eq!(patched.max_concurrency, 10);
    assert_eq!(patched.min_replicas, 2);
    assert_eq!(patched.max_replicas, 32);
    assert_eq!(patched.queue_age_target_ms, Some(250));
    assert_eq!(patched.revisions.as_ref().unwrap().len(), 2);

    // Internal discovery now reports both retained revisions for tenant 10 "infer" with `current`.
    let internal_after_v2 = admin.list_internal_functions().unwrap();
    let infer_rows: Vec<_> = internal_after_v2
        .functions
        .iter()
        .filter(|f| f.tenant_id == 10 && f.name == "infer")
        .collect();
    assert_eq!(infer_rows.len(), 2);
    let rev1_row = infer_rows.iter().find(|f| f.revision == 1).unwrap();
    let rev2_row = infer_rows.iter().find(|f| f.revision == 2).unwrap();
    assert_eq!(rev1_row.current, Some(false));
    assert_eq!(rev1_row.min_replicas, 0);
    assert_eq!(rev2_row.current, Some(true));

    // Drop min_replicas back to 0 so rollback doesn't try to spawn replicas without spec_digest.
    let cleared = tenant_a
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_min_replicas(0)
                .clear_queue_age_target_ms(),
            None,
        )
        .unwrap();
    assert_eq!(cleared.queue_age_target_ms, None);

    // Roll back to revision 1, then retire non-current revision 2.
    let rolled = tenant_a.rollback_function("infer", 1, None).unwrap();
    assert_eq!(rolled.revision, 1);
    assert_eq!(rolled.next_revision, Some(3));
    assert_eq!(rolled.queue_object_id, 77);

    let retired = tenant_a.retire_function_revision("infer", 2, None).unwrap();
    assert!(retired.deleted);
    assert_eq!(retired.name, "infer");
    assert_eq!(retired.revision, 2);
    let after_retire = tenant_a.get_function("infer", None).unwrap();
    assert_eq!(after_retire.revisions.as_ref().unwrap().len(), 1);

    // Server-side 400 when PATCH violates min_replicas > max_replicas against stored record.
    assert_eq!(
        tenant_a
            .update_function(
                "infer",
                &UpdateFunctionPoolRequest::new().with_min_replicas(99),
                None,
            )
            .unwrap_err()
            .status_code(),
        Some(400)
    );

    // DELETE and subsequent 404.
    let del = tenant_a.delete_function("infer", None).unwrap();
    assert!(del.deleted);
    assert_eq!(del.name, "infer");
    assert!(
        tenant_a
            .get_function("infer", None)
            .unwrap_err()
            .is_not_found()
    );
}

#[test]
fn live_api_cron_triggers_crud_isolation_and_internal_discovery() {
    let Some(api) = start_live_api() else {
        return;
    };
    let admin = Client::new(ClientConfig::new(&api.http_url).with_api_key(ADMIN_KEY)).unwrap();
    let unauth = Client::connect(&api.http_url).unwrap();

    let mut t30 = CreateTenantRequest::new(30);
    t30.name = Some("cron-tenant-a".to_owned());
    admin.create_tenant(&t30).unwrap();
    let mut t40 = CreateTenantRequest::new(40);
    t40.name = Some("cron-tenant-b".to_owned());
    admin.create_tenant(&t40).unwrap();
    let key_a = admin
        .issue_tenant_key(30, Some("k-a"), None)
        .unwrap()
        .api_key;
    let key_b = admin
        .issue_tenant_key(40, Some("k-b"), None)
        .unwrap()
        .api_key;
    let tenant_a = Client::new(ClientConfig::new(&api.http_url).with_api_key(key_a)).unwrap();
    let tenant_b = Client::new(ClientConfig::new(&api.http_url).with_api_key(key_b)).unwrap();

    // Unauthenticated -> 401.
    assert_eq!(
        unauth.list_cron_triggers(None).unwrap_err().status_code(),
        Some(401)
    );
    assert_eq!(
        unauth
            .list_internal_cron_triggers(None)
            .unwrap_err()
            .status_code(),
        Some(401)
    );

    // Non-admin /v1/internal/triggers/cron -> 403.
    assert_eq!(
        tenant_a
            .list_internal_cron_triggers(None)
            .unwrap_err()
            .status_code(),
        Some(403)
    );

    // Never-firing cron expression -> server 400.
    assert_eq!(
        tenant_a
            .create_cron_trigger(
                &CreateCronTriggerRequest::new("never", "0 0 31 2 *")
                    .with_target_function("backup-fn"),
            )
            .unwrap_err()
            .status_code(),
        Some(400)
    );

    // Create -> 201 with defaults.
    let created = tenant_a
        .create_cron_trigger(
            &CreateCronTriggerRequest::new("nightly-backup", "0 2 * * *")
                .with_target_function("backup-fn"),
        )
        .expect("create cron trigger");
    assert_eq!(created.tenant_id, 30);
    assert_eq!(created.name, "nightly-backup");
    assert_eq!(created.expr, "0 2 * * *");
    assert_eq!(created.target_function.as_deref(), Some("backup-fn"));
    assert!(created.at_least_once);
    assert!(!created.cancel_existing_run);
    assert!(created.enabled);
    assert!(created.next_firing_unix_sec.is_some());

    // Duplicate -> 409.
    assert_eq!(
        tenant_a
            .create_cron_trigger(
                &CreateCronTriggerRequest::new("nightly-backup", "*/5 * * * *")
                    .with_target_function("backup-fn"),
            )
            .unwrap_err()
            .status_code(),
        Some(409)
    );

    // Tenant B cross-tenant isolation.
    assert!(
        tenant_b
            .get_cron_trigger("nightly-backup", None)
            .unwrap_err()
            .is_not_found()
    );
    assert_eq!(
        tenant_b
            .list_cron_triggers(Some(30))
            .unwrap_err()
            .status_code(),
        Some(403)
    );

    // Tenant B creates its own trigger with the same name.
    let created_b = tenant_b
        .create_cron_trigger(
            &CreateCronTriggerRequest::new("nightly-backup", "*/10 * * * *")
                .with_target_image("ghcr.io/rvisor/job:v1")
                .with_at_least_once(false)
                .with_cancel_existing_run(true),
        )
        .unwrap();
    assert_eq!(created_b.tenant_id, 40);
    assert!(!created_b.at_least_once);
    assert!(created_b.cancel_existing_run);

    // Admin sees both via /v1/internal/triggers/cron and can filter by tenant_id.
    let all_internal = admin.list_internal_cron_triggers(None).unwrap();
    assert_eq!(all_internal.triggers.len(), 2);
    let filtered_internal = admin.list_internal_cron_triggers(Some(40)).unwrap();
    assert_eq!(filtered_internal.triggers.len(), 1);
    assert_eq!(filtered_internal.triggers[0].tenant_id, 40);

    // PATCH updates expr, flags, targets, and disabling clears next_firing_unix_sec.
    let patched = tenant_a
        .update_cron_trigger(
            "nightly-backup",
            &UpdateCronTriggerRequest::new()
                .with_expr("*/15 * * * *")
                .with_at_least_once(false)
                .with_cancel_existing_run(true)
                .clear_target_function()
                .with_target_image("ghcr.io/rvisor/backup:v2"),
            None,
        )
        .unwrap();
    assert_eq!(patched.expr, "*/15 * * * *");
    assert!(!patched.at_least_once);
    assert!(patched.cancel_existing_run);
    assert_eq!(patched.target_function, None);
    assert_eq!(
        patched.target_image.as_deref(),
        Some("ghcr.io/rvisor/backup:v2")
    );

    let disabled = tenant_a
        .update_cron_trigger(
            "nightly-backup",
            &UpdateCronTriggerRequest::new().with_enabled(false),
            None,
        )
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.next_firing_unix_sec, None);

    // DELETE and subsequent 404.
    let del = tenant_a
        .delete_cron_trigger("nightly-backup", None)
        .unwrap();
    assert!(del.deleted);
    assert_eq!(del.name, "nightly-backup");
    assert!(
        tenant_a
            .get_cron_trigger("nightly-backup", None)
            .unwrap_err()
            .is_not_found()
    );
}
