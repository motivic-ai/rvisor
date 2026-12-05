#![forbid(unsafe_code)]

//! Unit, validation, JSON roundtrip, and live `rvisor-infra-api` integration tests
//! for `/v1/functions*`, `/internal/v1/functions`, `/v1/triggers/cron*`, and
//! `/internal/v1/triggers/cron`.

mod common;
use common::{JsonValue, parse_json};

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    AdminClient, Client, ClientConfig, CreateCronTriggerRequest, CreateFunctionPoolRequest,
    CreateTenantRequest, CronTrigger, CronTriggerList, DeleteCronTriggerResponse,
    DeleteFunctionPoolResponse, Error, FunctionPool, FunctionPoolList, FunctionQueueSample,
    FunctionRevision, FunctionRevisionStatus, FunctionStatus, JobRuntime, JobTier,
    MAX_SCALE_WINDOW_MS, RetireFunctionRevisionResponse, ScaleFunctionRequest,
    ScaleFunctionResponse, UpdateCronTriggerRequest, UpdateFunctionPoolRequest,
    validate_cron_trigger_name, validate_function_name,
};

const ADMIN_KEY: &str = "rvk_sdk_fn_cron_test_admin";

struct LiveApi {
    child: Child,
    http_url: String,
    internal_http_url: String,
    _dir: tempfile::TempDir,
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
    let dir = common::tempdir("rvisor-sdk-fn-cron-live-");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
    ])
    .arg("--state-dir")
    .arg(dir.path().join("state"))
    .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
        internal_http_url: String::new(),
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
    let mut internal_http = None;
    while http.is_none() || internal_http.is_none() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening address");
        if let Some(addr) = line.strip_prefix("listening=") {
            http = Some(format!("http://{addr}"));
        } else if let Some(addr) = line.strip_prefix("internal_listen=") {
            internal_http = Some(format!("http://{addr}"));
        }
    }
    api.http_url = http.unwrap();
    api.internal_http_url = internal_http.unwrap();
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
        image: Some("registry.local/infer:v1".to_owned()),
        created_at_unix_ms: 1_700_000_000_000,
        current: true,
    };
    let pool = FunctionPool {
        id: "func-00000000000000000001".to_owned(),
        name: "infer".to_owned(),
        tenant_id: 2,
        revision: 1,
        image: Some("registry.local/infer:v1".to_owned()),
        vcpus: 2.0,
        ram_mib: 1024,
        tier: JobTier::Spot,
        runtime: JobRuntime::Warden,
        target_concurrency: 4,
        max_concurrency: 8,
        min_replicas: 1,
        max_replicas: 16,
        buffer_replicas: 1,
        scaleup_window_ms: 5_000,
        scaledown_window_ms: 60_000,
        stale_after_ms: 10_000,
        queue_age_target_ms: Some(250),
        max_queued: None,
        created_at_unix_ms: 1_700_000_000_000,
        updated_at_unix_ms: 1_700_000_001_000,
        revisions: vec![rev1],
    };
    let pool_rt = FunctionPool::from_json_str(&pool.to_json_string()).unwrap();
    assert_eq!(pool, pool_rt);

    // Unknown future fields are ignored cleanly.
    let mut with_extra = parse_json(&pool.to_json_string()).unwrap();
    if let common::JsonValue::Object(ref mut obj) = with_extra {
        obj.insert("future_field".into(), common::JsonValue::from("ok"));
    }
    assert_eq!(
        FunctionPool::from_json_str(&with_extra.to_json_string()).unwrap(),
        pool
    );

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
    let status_json = status.to_json_string();
    assert!(status_json.contains(r#""queued":null"#));
    let status_rt = FunctionStatus::from_json_str(&status_json).unwrap();
    assert_eq!(status, status_rt);

    // Partial queue sample must fail strictly.
    let partial = parse_json(
        r#"{"revision":1,"current":true,"desired":0,"starting":0,"ready":0,"stopping":0,"queued":1,"in_flight":null,"oldest_queued_age_ms":null,"sampled_at_unix_ms":null}"#,
    )
    .unwrap();
    assert!(matches!(
        FunctionRevisionStatus::from_json_str(&partial.to_json_string()),
        Err(Error::Protocol(_))
    ));

    let retire = RetireFunctionRevisionResponse {
        deleted: true,
        name: "infer".to_owned(),
        revision: 2,
    };
    assert_eq!(
        RetireFunctionRevisionResponse::from_json_str(&retire.to_json_string()).unwrap(),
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
        ScaleFunctionResponse::from_json_str(&scale_resp.to_json_string()).unwrap(),
        scale_resp
    );

    let list = FunctionPoolList {
        functions: vec![pool.clone()],
    };
    let list_rt = FunctionPoolList::from_json_str(&list.to_json_string()).unwrap();
    assert_eq!(list, list_rt);

    let del = DeleteFunctionPoolResponse {
        deleted: true,
        id: "func-00000000000000000001".to_owned(),
    };
    let del_rt = DeleteFunctionPoolResponse::from_json_str(&del.to_json_string()).unwrap();
    assert_eq!(del, del_rt);

    // Strict response parsing: zero-value rejections, wrong types, and missing required fields.
    let valid_pool_val = parse_json(&pool.to_json_string()).unwrap();
    let bad_pool_patches: &[(&str, common::JsonValue)] = &[
        ("id", common::JsonValue::from("")),
        ("revision", common::JsonValue::from(0u64)),
        ("max_concurrency", common::JsonValue::from(0u64)),
        ("max_concurrency", common::JsonValue::from(true)),
        ("tenant_id", common::JsonValue::from(-1i64)),
        ("tenant_id", parse_json("1.5").unwrap()),
        ("tenant_id", common::JsonValue::from("1")),
        ("tenant_id", common::JsonValue::from(true)),
        ("ram_mib", common::JsonValue::from(1u64 << 32)),
        ("min_replicas", common::JsonValue::from(-1i64)),
        ("min_replicas", parse_json("1.0").unwrap()),
        ("min_replicas", common::JsonValue::from("0")),
        ("queue_age_target_ms", common::JsonValue::from("bad")),
        ("queue_age_target_ms", common::JsonValue::from(-1i64)),
        ("queue_age_target_ms", common::JsonValue::from(true)),
        ("queue_age_target_ms", parse_json("1.5").unwrap()),
        ("created_at_unix_ms", common::JsonValue::Null),
        ("created_at_unix_ms", common::JsonValue::from(true)),
        ("created_at_unix_ms", common::JsonValue::from("100")),
        ("updated_at_unix_ms", common::JsonValue::Null),
        ("updated_at_unix_ms", common::JsonValue::from(-1i64)),
        ("name", common::JsonValue::from(123u64)),
        ("name", common::JsonValue::from("")),
        ("image", common::JsonValue::from(123u64)),
        ("tier", common::JsonValue::from(123u64)),
        ("runtime", common::JsonValue::from("vm")),
    ];
    for (k, v) in bad_pool_patches {
        let mut obj = valid_pool_val.as_object().unwrap().clone();
        obj.insert((*k).into(), v.clone());
        assert!(
            matches!(
                FunctionPool::from_json_str(&JsonValue::Object(obj).to_json_string()),
                Err(Error::Protocol(_))
            ),
            "expected Protocol error for {k}={v:?}"
        );
    }
    for missing in ["created_at_unix_ms", "updated_at_unix_ms"] {
        let mut obj = valid_pool_val.as_object().unwrap().clone();
        obj.remove(missing);
        assert!(
            matches!(
                FunctionPool::from_json_str(&JsonValue::Object(obj).to_json_string()),
                Err(Error::Protocol(_))
            ),
            "expected Protocol error when `{missing}` is omitted"
        );
    }

    // FunctionRevision strictness: revision=0, missing/wrong created_at_unix_ms, non-string image.
    let valid_rev_val = parse_json(&pool.revisions[0].to_json_string()).unwrap();
    for (k, v) in [
        ("revision", common::JsonValue::from(0u64)),
        ("created_at_unix_ms", common::JsonValue::Null),
        ("created_at_unix_ms", common::JsonValue::from(true)),
        ("image", common::JsonValue::from(42u64)),
        ("current", common::JsonValue::from("true")),
    ] {
        let mut obj = valid_rev_val.as_object().unwrap().clone();
        obj.insert(k.into(), v.clone());
        assert!(
            matches!(
                FunctionRevision::from_json_str(&JsonValue::Object(obj).to_json_string()),
                Err(Error::Protocol(_))
            ),
            "expected Protocol error for FunctionRevision {k}={v:?}"
        );
    }
    {
        let mut obj = valid_rev_val.as_object().unwrap().clone();
        obj.remove("created_at_unix_ms");
        assert!(matches!(
            FunctionRevision::from_json_str(&JsonValue::Object(obj).to_json_string()),
            Err(Error::Protocol(_))
        ));
    }

    // RetireFunctionRevisionResponse and DeleteFunctionPoolResponse require JSON bool `deleted`
    // and non-empty string `name` / `id`.
    for raw in [
        r#"{"name":"infer","revision":2}"#,
        r#"{"deleted":null,"name":"infer","revision":2}"#,
        r#"{"deleted":"true","name":"infer","revision":2}"#,
        r#"{"deleted":1,"name":"infer","revision":2}"#,
        r#"{"deleted":true,"name":123,"revision":2}"#,
        r#"{"deleted":true,"name":"","revision":2}"#,
    ] {
        assert!(
            matches!(
                RetireFunctionRevisionResponse::from_json_str(raw),
                Err(Error::Protocol(_))
            ),
            "expected Protocol error for retire {raw}"
        );
    }
    for raw in [
        r#"{"id":"func-1"}"#,
        r#"{"deleted":null,"id":"func-1"}"#,
        r#"{"deleted":"true","id":"func-1"}"#,
        r#"{"deleted":1,"id":"func-1"}"#,
        r#"{"deleted":true,"id":123}"#,
        r#"{"deleted":true,"id":""}"#,
    ] {
        assert!(
            matches!(
                DeleteFunctionPoolResponse::from_json_str(raw),
                Err(Error::Protocol(_))
            ),
            "expected Protocol error for delete {raw}"
        );
    }

    // Patch serializes explicit null for cleared fields, includes max_concurrency & expected_revision,
    // and omits untouched fields.
    let patch_json = UpdateFunctionPoolRequest::new()
        .with_min_replicas(2)
        .with_max_concurrency(8)
        .with_expected_revision(2)
        .clear_queue_age_target_ms()
        .clear_spec_digest()
        .to_json_string()
        .unwrap();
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
        id: "cron-00000000000000000007".to_owned(),
        tenant_id: 3,
        name: "nightly".to_owned(),
        expr: "0 2 * * *".to_owned(),
        target_function: Some("backup-fn".to_owned()),
        target_image: None,
        command: None,
        spec_digest: None,
        at_least_once: true,
        cancel_existing_run: false,
        enabled: true,
        next_firing_unix_ms: Some(1_700_006_400_000),
        last_fired_unix_ms: None,
        created_at_unix_ms: 1_700_000_000_000,
        updated_at_unix_ms: 1_700_000_000_000,
    };
    let trig_json = trigger.to_json_string();
    assert!(trig_json.contains(r#""target_image":null"#));
    assert!(trig_json.contains(r#""last_fired_unix_ms":null"#));
    let trig_rt = CronTrigger::from_json_str(&trig_json).unwrap();
    assert_eq!(trigger, trig_rt);

    let trig_list = CronTriggerList {
        triggers: vec![trigger],
    };
    let trig_list_rt = CronTriggerList::from_json_str(&trig_list.to_json_string()).unwrap();
    assert_eq!(trig_list, trig_list_rt);

    let del_trig = DeleteCronTriggerResponse {
        deleted: true,
        id: "cron-00000000000000000007".to_owned(),
    };
    let del_trig_rt = DeleteCronTriggerResponse::from_json_str(&del_trig.to_json_string()).unwrap();
    assert_eq!(del_trig, del_trig_rt);
}

#[test]
fn client_side_validation_rejects_invalid_function_and_cron_inputs() {
    let client = Client::connect("http://127.0.0.1:1").unwrap();
    let admin = AdminClient::connect("http://127.0.0.1:1").unwrap();

    // Missing both image and spec_digest.
    let missing_img = CreateFunctionPoolRequest::new("infer");
    assert!(matches!(
        client.create_function(&missing_img),
        Err(Error::InvalidInput(_))
    ));

    // Zero vcpus / ram_mib / concurrency / stale_after / queue_age_target.
    for bad in [
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_vcpus(0.0),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_ram_mib(0),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_target_concurrency(0),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_max_concurrency(0),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_target_concurrency(4)
            .with_max_concurrency(2),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_min_replicas(10)
            .with_max_replicas(5),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_scaleup_window_ms(MAX_SCALE_WINDOW_MS + 1),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_scaledown_window_ms(MAX_SCALE_WINDOW_MS + 1),
        CreateFunctionPoolRequest::new("infer")
            .with_image("img")
            .with_stale_after_ms(0),
        CreateFunctionPoolRequest::new("infer")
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
        admin.scale_internal_function(&ScaleFunctionRequest::new(1, "infer", 0, 1, sample.clone())),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        admin.scale_internal_function(&ScaleFunctionRequest::new(1, "BAD", 1, 1, sample)),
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

    // Non-function routes sharing append_tenant_query must keep rejecting tenant_id=0.
    assert!(matches!(
        client.delete_snapshot_for_tenant("snap-0123456789abcdef0123", 0),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.list_cron_triggers(Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.list_service_tokens("svc", Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.list_workspace_service_tokens(Some(0)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.list_workflows(Some(0)),
        Err(Error::InvalidInput(_))
    ));
}

fn read_http_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let first_line = lines.next()?.to_owned();
    let content_len = lines
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body_read = buf.len().saturating_sub(header_end);
    while body_read < content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        body_read += n;
    }
    Some(first_line)
}

#[test]
fn conflict_next_revision_parser_enforces_ascii_word_boundary_and_u64_bounds() {
    let long_nines = format!("next revision is {}", "9".repeat(5000));
    let long_zeros = format!("next revision is {}2", "0".repeat(20));
    let cases: &[(&str, Option<u64>)] = &[
        ("expected new revision 9, but next revision is 2", Some(2)),
        ("next revision is 42.", Some(42)),
        ("next revision is 18446744073709551615", Some(u64::MAX)),
        ("next revision is \u{00b2}", None),
        ("next revision is 3\u{00b2}", None),
        ("next revision is 3beta", None),
        ("next revision is 3_0", None),
        ("next revision is 18446744073709551616", None),
        ("next revision is 0", None),
        (long_zeros.as_str(), None),
        (long_nines.as_str(), None),
        ("patch does not create a new revision", None),
    ];

    for &(msg, expected) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = format!(
            r#"{{"error":"revision_conflict","message":"{}"}}"#,
            msg.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request_line(&mut stream);
            let resp = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let client = Client::connect(format!("http://{addr}")).unwrap();
        let err = client
            .update_function(
                "infer",
                &UpdateFunctionPoolRequest::new().with_expected_revision(9),
                None,
            )
            .unwrap_err();
        handle.join().unwrap();
        match err {
            Error::RevisionConflict { next_revision, .. } => {
                assert_eq!(next_revision, expected, "message_len={}", msg.len());
            }
            other => panic!("expected RevisionConflict, got {other:?}"),
        }
    }
}

#[test]
fn public_and_internal_function_pool_required_fields_enforced() {
    let base_public = r#"{
        "id": "func-00000000000000000001",
        "name": "infer",
        "tenant_id": 1,
        "revision": 1,
        "image": "registry.local/infer:v1",
        "vcpus": 1.0,
        "ram_mib": 512,
        "tier": "spot",
        "runtime": "warden",
        "target_concurrency": 2,
        "max_concurrency": 4,
        "min_replicas": 0,
        "max_replicas": 8,
        "buffer_replicas": 0,
        "scaleup_window_ms": 0,
        "scaledown_window_ms": 60000,
        "stale_after_ms": 10000,
        "created_at_unix_ms": 1700000000000,
        "updated_at_unix_ms": 1700000000000
    }"#;
    let missing_revs_str = base_public.to_owned();

    let base_internal = r#"{
        "name": "infer",
        "tenant_id": 1,
        "revision": 1,
        "image": "registry.local/infer:v1",
        "queue_object_id": 77,
        "shape_class": 0,
        "cpu_millis": 1000,
        "memory_mib": 512,
        "tier": "spot",
        "runtime": "warden",
        "target_concurrency": 2,
        "max_concurrency": 4,
        "min_replicas": 0,
        "max_replicas": 8,
        "buffer_replicas": 0,
        "scaleup_window_ms": 0,
        "scaledown_window_ms": 60000,
        "stale_after_ms": 10000,
        "created_at_unix_ms": 1700000000000,
        "updated_at_unix_ms": 1700000000000
    }"#;
    let missing_current_str = base_internal.to_owned();

    let serve_once = |status_line: &'static str,
                      body: String|
     -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request_line(&mut stream);
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        (format!("http://{addr}"), h)
    };

    let bad_public = &missing_revs_str;
    let (url, h) = serve_once("201 Created", bad_public.clone());
    let client = Client::connect(url).unwrap();
    let req = CreateFunctionPoolRequest::new("infer").with_image("registry.local/infer:v1");
    let err = client.create_function(&req).unwrap_err();
    h.join().unwrap();
    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");

    let (url, h) = serve_once("200 OK", bad_public.clone());
    let client = Client::connect(url).unwrap();
    let err = client.get_function("infer", None).unwrap_err();
    h.join().unwrap();
    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");

    let (url, h) = serve_once("200 OK", bad_public.clone());
    let client = Client::connect(url).unwrap();
    let err = client
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new().with_min_replicas(1),
            None,
        )
        .unwrap_err();
    h.join().unwrap();
    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");

    let (url, h) = serve_once("200 OK", bad_public.clone());
    let client = Client::connect(url).unwrap();
    let err = client.rollback_function("infer", 1, None).unwrap_err();
    h.join().unwrap();
    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");

    let (url, h) = serve_once("200 OK", format!(r#"{{"functions":[{bad_public}]}}"#));
    let client = Client::connect(url).unwrap();
    let err = client.list_functions(None).unwrap_err();
    h.join().unwrap();
    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");

    let (url, h) = serve_once(
        "200 OK",
        format!(r#"{{"functions":[{missing_current_str}]}}"#),
    );
    let admin = AdminClient::connect(url).unwrap();
    let err = admin.list_internal_functions().unwrap_err();
    h.join().unwrap();
    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
}

#[test]
fn mutating_function_calls_are_not_retried_on_reused_socket_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let hits_bg = Arc::clone(&hits);
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = Arc::clone(&accepted);

    let bg = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    accepted_bg.fetch_add(1, Ordering::SeqCst);
                    let hits_c = Arc::clone(&hits_bg);
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let Some(first) = read_http_request_line(&mut stream) else {
                            return;
                        };
                        if first.starts_with("GET /healthz ") {
                            let body = br#"{"status":"ok"}"#;
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(body);
                            if let Some(second) = read_http_request_line(&mut stream) {
                                hits_c.lock().unwrap().push(second);
                            }
                            // Drop the reused keep-alive socket without replying.
                            return;
                        }
                        hits_c.lock().unwrap().push(first.clone());
                        if first.starts_with("GET /v1/functions ") {
                            let body = br#"{"functions":[]}"#;
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(body);
                        }
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let client =
        Client::new(ClientConfig::new(format!("http://{addr}")).with_api_key("k")).unwrap();
    type MutatingCase = (&'static str, Box<dyn Fn() -> Result<(), Error>>);
    let cases: [MutatingCase; 4] = [
        (
            "create",
            Box::new({
                let client = client.clone();
                move || {
                    client
                        .create_function(&CreateFunctionPoolRequest::new("infer").with_image("img"))
                        .map(|_| ())
                }
            }),
        ),
        (
            "update",
            Box::new({
                let client = client.clone();
                move || {
                    client
                        .update_function(
                            "infer",
                            &UpdateFunctionPoolRequest::new().with_min_replicas(1),
                            None,
                        )
                        .map(|_| ())
                }
            }),
        ),
        (
            "rollback",
            Box::new({
                let client = client.clone();
                move || client.rollback_function("infer", 1, None).map(|_| ())
            }),
        ),
        (
            "retire",
            Box::new({
                let client = client.clone();
                move || {
                    client
                        .retire_function_revision("infer", 1, None)
                        .map(|_| ())
                }
            }),
        ),
    ];

    for (label, action) in cases {
        hits.lock().unwrap().clear();
        assert!(client.health().unwrap().is_ok());
        let conns_after_prime = accepted.load(Ordering::SeqCst);
        let err = action().expect_err(&format!("{label} must fail on reused-socket drop"));
        assert!(
            err.is_transport(),
            "{label}: expected transport error, got {err:?}"
        );
        let seen = hits.lock().unwrap().clone();
        assert_eq!(
            seen.len(),
            1,
            "{label}: expected single attempt, saw {seen:?}"
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            conns_after_prime,
            "{label}: expected reused socket with no retry reconnect"
        );
    }

    // Control check: idempotent GET on the same reused-socket drop DOES retry once.
    hits.lock().unwrap().clear();
    assert!(client.health().unwrap().is_ok());
    let conns_after_prime = accepted.load(Ordering::SeqCst);
    assert!(client.list_functions(None).unwrap().functions.is_empty());
    assert_eq!(hits.lock().unwrap().len(), 2, "expected GET retry");
    assert_eq!(accepted.load(Ordering::SeqCst), conns_after_prime + 1);

    stop.store(true, Ordering::Relaxed);
    let _ = bg.join();
}

#[test]
fn live_api_functions_crud_isolation_and_internal_discovery() {
    let Some(api) = start_live_api() else {
        return;
    };
    let admin = Client::new(ClientConfig::new(&api.http_url).with_api_key(ADMIN_KEY)).unwrap();
    let admin_internal =
        AdminClient::new(ClientConfig::new(&api.internal_http_url).with_api_key(ADMIN_KEY))
            .unwrap();
    let unauth = Client::connect(&api.http_url).unwrap();
    let unauth_internal = AdminClient::connect(&api.internal_http_url).unwrap();

    // Provision two tenants with distinct API keys.
    let mut t10 = CreateTenantRequest::new(10);
    t10.name = Some("fn-tenant-a".to_owned());
    admin_internal.create_tenant(&t10).unwrap();
    let mut t20 = CreateTenantRequest::new(20);
    t20.name = Some("fn-tenant-b".to_owned());
    admin_internal.create_tenant(&t20).unwrap();
    let key_a = admin_internal
        .issue_tenant_key(10, Some("k-a"), None)
        .unwrap()
        .api_key;
    let key_b = admin_internal
        .issue_tenant_key(20, Some("k-b"), None)
        .unwrap()
        .api_key;
    let tenant_a = Client::new(ClientConfig::new(&api.http_url).with_api_key(&key_a)).unwrap();
    let tenant_a_internal =
        AdminClient::new(ClientConfig::new(&api.internal_http_url).with_api_key(&key_a)).unwrap();
    let tenant_b = Client::new(ClientConfig::new(&api.http_url).with_api_key(key_b)).unwrap();

    // Unauthenticated -> 401.
    assert_eq!(
        unauth.list_functions(None).unwrap_err().status_code(),
        Some(401)
    );
    assert_eq!(
        unauth_internal
            .list_internal_functions()
            .unwrap_err()
            .status_code(),
        Some(401)
    );

    // Non-admin /internal/v1/functions -> 403.
    assert_eq!(
        tenant_a_internal
            .list_internal_functions()
            .unwrap_err()
            .status_code(),
        Some(403)
    );

    // Non-admin runtime: bare -> 403.
    let bare_req = CreateFunctionPoolRequest::new("bare-fn")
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
    let spoof_req = CreateFunctionPoolRequest::new("spoof")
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
            &CreateFunctionPoolRequest::new("infer")
                .with_image("registry.local/infer:v1")
                .with_target_concurrency(2)
                .with_max_concurrency(6),
        )
        .expect("create function");
    assert!(created.id.starts_with("func-"));
    assert_eq!(created.name, "infer");
    assert_eq!(created.tenant_id, 10);
    assert_eq!(created.revision, 1);
    assert_eq!(created.tier, JobTier::Spot);
    assert_eq!(created.runtime, JobRuntime::Warden);
    assert_eq!(created.target_concurrency, 2);
    assert_eq!(created.max_concurrency, 6);
    assert_eq!(created.min_replicas, 0);
    assert_eq!(created.max_replicas, 16);
    assert_eq!(created.revisions.len(), 1);
    assert!(created.revisions[0].current);

    // Status initially reports sample = None.
    let status0 = tenant_a.get_function_status("infer", None).expect("status");
    assert_eq!(status0.name, "infer");
    assert_eq!(status0.revisions.len(), 1);
    assert_eq!(status0.revisions[0].revision, 1);
    assert!(status0.revisions[0].current);
    assert_eq!(status0.revisions[0].sample, None);

    // Non-admin /internal/v1/functions/scale -> 403.
    let sample = FunctionQueueSample {
        queued: 3,
        in_flight: 1,
        oldest_queued_age_ms: 25,
        sampled_at_unix_ms: 1_700_000_005_000,
    };
    assert_eq!(
        tenant_a_internal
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
    // Admin /internal/v1/functions/scale with desired=0 records the queue sample.
    let scaled = admin_internal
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
                &CreateFunctionPoolRequest::new("infer").with_image("registry.local/infer:v1"),
            )
            .unwrap_err()
            .status_code(),
        Some(409)
    );

    // Tenant B can create its own "infer" and cannot see tenant A's "only-a".
    tenant_a
        .create_function(
            &CreateFunctionPoolRequest::new("only-a").with_image("registry.local/a:v1"),
        )
        .unwrap();
    tenant_b
        .create_function(&CreateFunctionPoolRequest::new("infer").with_image("registry.local/b:v1"))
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

    // Admin can create a bare function (default operator tenant_id=0) and query it with tenant_id=Some(0).
    let bare_created = admin.create_function(&bare_req).expect("admin bare");
    assert_eq!(bare_created.runtime, JobRuntime::Bare);
    assert_eq!(bare_created.tenant_id, 0);

    let op_list = admin.list_functions(Some(0)).expect("list tenant 0");
    assert_eq!(op_list.functions.len(), 1);
    assert_eq!(op_list.functions[0].name, "bare-fn");
    assert_eq!(admin.get_function("bare-fn", Some(0)).unwrap().tenant_id, 0);
    assert_eq!(
        admin.get_function_status("bare-fn", Some(0)).unwrap().name,
        "bare-fn"
    );
    let op_v2 = admin
        .update_function(
            "bare-fn",
            &UpdateFunctionPoolRequest::new().with_image("registry.local/bare:v2"),
            Some(0),
        )
        .unwrap();
    assert_eq!(op_v2.revision, 2);
    assert_eq!(
        admin
            .rollback_function("bare-fn", 1, Some(0))
            .unwrap()
            .revision,
        1
    );
    assert!(
        admin
            .retire_function_revision("bare-fn", 2, Some(0))
            .unwrap()
            .deleted
    );

    let internal = admin_internal
        .list_internal_functions()
        .expect("internal functions");
    assert_eq!(internal.functions.len(), 4);

    assert!(admin.delete_function("bare-fn", Some(0)).unwrap().deleted);

    let t10_list = admin.list_functions(Some(10)).unwrap();
    assert_eq!(t10_list.functions.len(), 2);

    // PATCH with wrong expected_revision -> Error::RevisionConflict with current revision (1).
    let conflict = tenant_a
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_image("registry.local/infer:v2")
                .with_expected_revision(9),
            None,
        )
        .unwrap_err();
    assert!(conflict.is_revision_conflict());
    assert_eq!(conflict.error_code(), Some("revision_conflict"));
    assert_eq!(conflict.status_code(), Some(409));
    assert!(matches!(
        conflict,
        Error::RevisionConflict {
            next_revision: Some(1),
            ..
        }
    ));

    // Scaling-only PATCH with wrong expected_revision -> RevisionConflict with current revision (1).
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
            next_revision: Some(1),
            ..
        }
    ));

    // PATCH updates fields, creates revision 2 with matching expected_revision (1), and clears queue_age_target_ms.
    let patched = tenant_a
        .update_function(
            "infer",
            &UpdateFunctionPoolRequest::new()
                .with_image("registry.local/infer:v2")
                .with_tier(JobTier::OnDemand)
                .with_max_concurrency(10)
                .with_min_replicas(2)
                .with_max_replicas(32)
                .with_queue_age_target_ms(250)
                .with_expected_revision(1),
            None,
        )
        .unwrap();
    assert_eq!(patched.revision, 2);
    assert_eq!(patched.image.as_deref(), Some("registry.local/infer:v2"));
    assert_eq!(patched.tier, JobTier::OnDemand);
    assert_eq!(patched.max_concurrency, 10);
    assert_eq!(patched.min_replicas, 2);
    assert_eq!(patched.max_replicas, 32);
    assert_eq!(patched.queue_age_target_ms, Some(250));
    assert_eq!(patched.revisions.len(), 2);

    // Internal discovery now reports current revision first, then draining revisions ascending.
    let internal_after_v2 = admin_internal.list_internal_functions().unwrap();
    let infer_rows: Vec<_> = internal_after_v2
        .functions
        .iter()
        .filter(|f| f.tenant_id == 10 && f.name == "infer")
        .collect();
    assert_eq!(infer_rows.len(), 2);
    assert_eq!(infer_rows[0].revision, 2);
    assert!(infer_rows[0].current);
    assert_eq!(infer_rows[1].revision, 1);
    assert!(!infer_rows[1].current);
    assert_eq!(infer_rows[1].min_replicas, 0);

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

    let retired = tenant_a.retire_function_revision("infer", 2, None).unwrap();
    assert!(retired.deleted);
    assert_eq!(retired.name, "infer");
    assert_eq!(retired.revision, 2);
    let after_retire = tenant_a.get_function("infer", None).unwrap();
    assert_eq!(after_retire.revisions.len(), 1);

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
    assert_eq!(del.id, created.id);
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
    let admin_internal =
        AdminClient::new(ClientConfig::new(&api.internal_http_url).with_api_key(ADMIN_KEY))
            .unwrap();
    let unauth = Client::connect(&api.http_url).unwrap();
    let unauth_internal = AdminClient::connect(&api.internal_http_url).unwrap();

    let mut t30 = CreateTenantRequest::new(30);
    t30.name = Some("cron-tenant-a".to_owned());
    admin_internal.create_tenant(&t30).unwrap();
    let mut t40 = CreateTenantRequest::new(40);
    t40.name = Some("cron-tenant-b".to_owned());
    admin_internal.create_tenant(&t40).unwrap();
    let key_a = admin_internal
        .issue_tenant_key(30, Some("k-a"), None)
        .unwrap()
        .api_key;
    let key_b = admin_internal
        .issue_tenant_key(40, Some("k-b"), None)
        .unwrap()
        .api_key;
    let tenant_a = Client::new(ClientConfig::new(&api.http_url).with_api_key(&key_a)).unwrap();
    let tenant_a_internal =
        AdminClient::new(ClientConfig::new(&api.internal_http_url).with_api_key(&key_a)).unwrap();
    let tenant_b = Client::new(ClientConfig::new(&api.http_url).with_api_key(key_b)).unwrap();

    // Unauthenticated -> 401.
    assert_eq!(
        unauth.list_cron_triggers(None).unwrap_err().status_code(),
        Some(401)
    );
    assert_eq!(
        unauth_internal
            .list_internal_cron_triggers(None)
            .unwrap_err()
            .status_code(),
        Some(401)
    );

    // Non-admin /internal/v1/triggers/cron -> 403.
    assert_eq!(
        tenant_a_internal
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
    assert!(created.id.starts_with("cron-"));
    assert_eq!(created.tenant_id, 30);
    assert_eq!(created.name, "nightly-backup");
    assert_eq!(created.expr, "0 2 * * *");
    assert_eq!(created.target_function.as_deref(), Some("backup-fn"));
    assert!(created.at_least_once);
    assert!(!created.cancel_existing_run);
    assert!(created.enabled);
    assert!(created.next_firing_unix_ms.is_some());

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
            .get_cron_trigger(&created.id, None)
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

    // Admin sees both via /internal/v1/triggers/cron and can filter by tenant_id.
    let all_internal = admin_internal.list_internal_cron_triggers(None).unwrap();
    assert_eq!(all_internal.triggers.len(), 2);
    let filtered_internal = admin_internal
        .list_internal_cron_triggers(Some(40))
        .unwrap();
    assert_eq!(filtered_internal.triggers.len(), 1);
    assert_eq!(filtered_internal.triggers[0].tenant_id, 40);

    // PATCH updates expr, flags, targets, and disabling clears next_firing_unix_ms.
    let patched = tenant_a
        .update_cron_trigger(
            &created.id,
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
            &created.id,
            &UpdateCronTriggerRequest::new().with_enabled(false),
            None,
        )
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.next_firing_unix_ms, None);

    // DELETE and subsequent 404.
    let del = tenant_a.delete_cron_trigger(&created.id, None).unwrap();
    assert!(del.deleted);
    assert_eq!(del.id, created.id);
    assert!(
        tenant_a
            .get_cron_trigger(&created.id, None)
            .unwrap_err()
            .is_not_found()
    );
}

#[test]
fn admit_function_posts_count_to_admissions_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new((String::new(), String::new())));
    let captured_srv = Arc::clone(&captured);

    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap();
        let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let first_line = head.lines().next().unwrap_or("").to_owned();
        *captured_srv.lock().unwrap() = (first_line, body.to_owned());
        let resp_body = r#"{"revision":1,"queue_name":"fn/infer/rev/1","ready_replicas":1,"starting_replicas":0,"valid_for_ms":5000}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let client = Client::connect(format!("http://{addr}")).unwrap();
    assert!(client.admit_function("infer", 0, None).is_err());
    let admission = client.admit_function("infer", 2, None).unwrap();
    handle.join().unwrap();

    let (line, body) = captured.lock().unwrap().clone();
    assert_eq!(line, "POST /v1/functions/infer/admissions HTTP/1.1");
    assert_eq!(body, r#"{"count":2}"#);
    assert_eq!(admission.revision, 1);
    assert_eq!(admission.queue_name, "fn/infer/rev/1");
    assert_eq!(admission.ready_replicas, 1);
    assert_eq!(admission.starting_replicas, 0);
    assert_eq!(admission.valid_for_ms, 5000);
}
