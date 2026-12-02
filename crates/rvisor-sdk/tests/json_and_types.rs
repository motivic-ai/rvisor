#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use rvisor_sdk::{
    ClientConfig, CreateMode, CreateSandboxRequest, ENV_API_KEY, ENV_API_KEY_FILE, ENV_API_URL,
    ENV_GATEWAY_URL, ENV_PLATFORM_GATEWAY_URL, ENV_RPC_CA_CERT, ENV_RPC_SERVER_NAME, ENV_RPC_URL,
    Error, ExecRequest, ExitReason, JobId, JobTier, JsonNumber, JsonObject, JsonValue,
    PreemptionOutcome, SnapshotMode, decode_hex, encode_hex, generate_request_id, job_tier_str,
    parse_create_mode, parse_digest, parse_exit_reason, parse_job_id, parse_job_tier, parse_json,
    parse_preemption_outcome, parse_request_id, resolve_api_key_with, resolve_api_url_with,
};

#[test]
fn json_roundtrip_unicode_surrogates_and_control_chars() {
    let original = "hello \"world\" \\ \n\r\t\u{08}\u{0C}\u{00}\u{1F} café 🚀 日本語";
    let mut obj = JsonObject::new();
    obj.insert("text".into(), JsonValue::String(original.to_owned()));
    obj.insert(
        "u64_max".into(),
        JsonValue::Number(JsonNumber::Uint(u64::MAX)),
    );
    obj.insert(
        "i64_min".into(),
        JsonValue::Number(JsonNumber::Int(i64::MIN)),
    );
    obj.insert("neg".into(), JsonValue::from(-42i32));
    obj.insert("flag".into(), JsonValue::Bool(true));
    obj.insert("none".into(), JsonValue::Null);
    obj.insert(
        "arr".into(),
        JsonValue::Array(vec![JsonValue::from(1u32), JsonValue::from("two")]),
    );
    let val = JsonValue::Object(obj);

    let compact = val.to_json_string();
    assert!(!compact.contains('\u{00}'));
    assert!(!compact.contains('\u{1F}'));
    assert_eq!(parse_json(&compact).unwrap(), val);

    let pretty = val.to_json_pretty();
    assert_eq!(parse_json(&pretty).unwrap(), val);

    // Explicit UTF-16 surrogate pair escape for U+1F680 (🚀) and escaped solidus.
    let parsed = parse_json(r#"{"emoji":"\uD83D\uDE80","slash":"a\/b"}"#).unwrap();
    assert_eq!(parsed.get("emoji").and_then(JsonValue::as_str), Some("🚀"));
    assert_eq!(parsed.get("slash").and_then(JsonValue::as_str), Some("a/b"));
}

#[test]
fn json_rejects_malformed_inputs() {
    let bad_cases = [
        "",
        "   ",
        "{",
        "[1, 2,]",
        r#"{"a": 1} trailing"#,
        "01",
        "-01",
        "1.",
        "1e",
        r#""unterminated"#,
        "\"raw\nnewline\"",
        "\"raw\x00nul\"",
        r#""\uD83D""#,       // lone high surrogate
        r#""\uD83Dabc""#,    // high surrogate without low surrogate
        r#""\uDC00""#,       // lone low surrogate
        r#""\uD83D\u0041""#, // high surrogate + non-low surrogate
        r#""\x41""#,         // invalid escape
        r#""\u123""#,        // truncated \u
    ];
    for case in bad_cases {
        let err = match parse_json(case) {
            Err(e) => e,
            Ok(v) => panic!("expected JSON parse error for `{case:?}`, got {v:?}"),
        };
        assert!(
            matches!(err, Error::Protocol(_)),
            "expected Protocol error for `{case:?}`, got {err:?}"
        );
    }

    // Excessive nesting depth rejected instead of overflowing the stack.
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    assert!(matches!(parse_json(&deep), Err(Error::Protocol(_))));
}

#[test]
fn env_resolution_follows_canonical_precedence() {
    let map = BTreeMap::from([
        (
            ENV_PLATFORM_GATEWAY_URL,
            "http://platform.example:8080".to_owned(),
        ),
        (ENV_GATEWAY_URL, "http://gateway.example:8080".to_owned()),
        (ENV_API_URL, "http://api.example:8080".to_owned()),
        (ENV_API_KEY, "  secret-token  ".to_owned()),
    ]);
    assert_eq!(
        resolve_api_url_with(|k| map.get(k).cloned()).as_deref(),
        Some("http://api.example:8080")
    );
    assert_eq!(
        resolve_api_key_with(|k| map.get(k).cloned()).as_deref(),
        Some("secret-token")
    );

    let fallback1 = BTreeMap::from([
        (ENV_API_URL, "   ".to_owned()),
        (ENV_GATEWAY_URL, "http://gateway.example:8080".to_owned()),
        (
            ENV_PLATFORM_GATEWAY_URL,
            "http://platform.example:8080".to_owned(),
        ),
    ]);
    assert_eq!(
        resolve_api_url_with(|k| fallback1.get(k).cloned()).as_deref(),
        Some("http://gateway.example:8080")
    );

    let fallback2 = BTreeMap::from([(
        ENV_PLATFORM_GATEWAY_URL,
        "http://platform.example:8080".to_owned(),
    )]);
    assert_eq!(
        resolve_api_url_with(|k| fallback2.get(k).cloned()).as_deref(),
        Some("http://platform.example:8080")
    );

    let empty = BTreeMap::<&str, String>::new();
    assert!(resolve_api_url_with(|k| empty.get(k).cloned()).is_none());
    assert!(resolve_api_key_with(|k| empty.get(k).cloned()).is_none());

    let cfg = ClientConfig::from_env_with(
        |k| fallback2.get(k).cloned(),
        Some("http://override.local:9000"),
        Some("override-key"),
    )
    .unwrap();
    assert_eq!(cfg.base_url, "http://override.local:9000");
    assert_eq!(cfg.api_key.as_deref(), Some("override-key"));

    let missing = ClientConfig::from_env_with(|_| None, None, None);
    assert!(matches!(missing, Err(Error::InvalidConfig(_))));
}

#[test]
fn api_key_file_env_is_read_after_api_key_env() {
    let dir = std::env::temp_dir().join(format!("rvisor-sdk-key-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).display().to_string();
    std::fs::write(path("good.key"), "file-key\n").unwrap();
    std::fs::write(path("bad.key"), "two keys\n").unwrap();
    let cfg = |vars: &[(&str, String)]| {
        let mut map = BTreeMap::from([(ENV_API_URL, "http://api.example:8080".to_owned())]);
        map.extend(vars.iter().cloned());
        ClientConfig::from_env_with(|k| map.get(k).cloned(), None, None)
    };

    let from_file = cfg(&[(ENV_API_KEY_FILE, path("good.key"))]).unwrap();
    assert_eq!(from_file.api_key.as_deref(), Some("file-key"));
    let env_wins = cfg(&[
        (ENV_API_KEY_FILE, path("good.key")),
        (ENV_API_KEY, "env-key".to_owned()),
    ])
    .unwrap();
    assert_eq!(env_wins.api_key.as_deref(), Some("env-key"));
    for bad in ["bad.key", "missing.key"] {
        assert!(matches!(
            cfg(&[(ENV_API_KEY_FILE, path(bad))]),
            Err(Error::InvalidConfig(_))
        ));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rpc_env_resolution() {
    let env = BTreeMap::from([
        (ENV_API_URL, "http://api.example:8080".to_owned()),
        (ENV_RPC_URL, " rvrps://api.example:7443 ".to_owned()),
        (ENV_RPC_CA_CERT, "/etc/rvisor/ca.pem".to_owned()),
        (ENV_RPC_SERVER_NAME, "api.internal".to_owned()),
    ]);
    let cfg = ClientConfig::from_env_with(|k| env.get(k).cloned(), None, None).unwrap();
    assert_eq!(cfg.base_url, "http://api.example:8080");
    assert_eq!(cfg.rpc_url.as_deref(), Some("rvrps://api.example:7443"));
    assert_eq!(cfg.rpc_ca_cert.as_deref(), Some("/etc/rvisor/ca.pem"));
    assert_eq!(cfg.rpc_server_name.as_deref(), Some("api.internal"));

    // An explicit --url replaces both endpoints.
    let cfg =
        ClientConfig::from_env_with(|k| env.get(k).cloned(), Some("http://x:1"), None).unwrap();
    assert_eq!((cfg.base_url.as_str(), cfg.rpc_url), ("http://x:1", None));

    // RVISOR_RPC_URL alone is enough.
    let rpc_only = BTreeMap::from([(ENV_RPC_URL, "rvrp://127.0.0.1:9".to_owned())]);
    let cfg = ClientConfig::from_env_with(|k| rpc_only.get(k).cloned(), None, None).unwrap();
    assert_eq!(
        (cfg.base_url.as_str(), cfg.rpc_url),
        ("rvrp://127.0.0.1:9", None)
    );
}

#[test]
fn ids_hex_and_enums_roundtrip() {
    let id = JobId::new(3, 42);
    assert_eq!(id.to_string(), "job-001g00000000001a");
    assert_eq!(parse_job_id("job-001g00000000001a").unwrap(), id);
    assert!(parse_job_id("invalid").is_err());
    assert!(parse_job_id("3:42").is_err());

    let req_id = generate_request_id();
    let req_id2 = generate_request_id();
    assert_ne!(req_id, req_id2);
    let hex16 = encode_hex(&req_id);
    assert_eq!(hex16.len(), 32);
    assert_eq!(parse_request_id(&hex16).unwrap(), req_id);
    assert!(parse_request_id("0102").is_err());

    let digest_hex = "a".repeat(64);
    let digest = parse_digest(&digest_hex).unwrap();
    assert_eq!(digest, [0xaa; 32]);
    assert_eq!(decode_hex::<2>("AbCd", "test").unwrap(), [0xab, 0xcd]);

    assert_eq!(parse_create_mode("create").unwrap(), CreateMode::Create);
    assert_eq!(parse_create_mode("CLONE").unwrap(), CreateMode::Clone);
    assert_eq!(parse_create_mode("RESUME").unwrap(), CreateMode::Resume);
    assert!(parse_create_mode("other").is_err());

    assert_eq!(parse_job_tier("on-demand").unwrap(), JobTier::OnDemand);
    assert_eq!(parse_job_tier("spot").unwrap(), JobTier::Spot);
    assert_eq!(parse_job_tier("batch").unwrap(), JobTier::Batch);
    assert_eq!(job_tier_str(JobTier::Batch), "batch");
    assert!(parse_job_tier("gold").is_err());
    assert!(parse_job_tier("general").is_err());

    assert_eq!(
        parse_preemption_outcome("move").unwrap(),
        PreemptionOutcome::Move
    );
    assert_eq!(
        parse_preemption_outcome("stop").unwrap(),
        PreemptionOutcome::Stop
    );
    assert_eq!(
        parse_preemption_outcome("terminate").unwrap(),
        PreemptionOutcome::Terminate
    );
    assert!(parse_preemption_outcome("drop").is_err());

    assert_eq!(parse_exit_reason("exited").unwrap(), ExitReason::Exited);
    assert_eq!(parse_exit_reason("signaled").unwrap(), ExitReason::Signaled);
    assert_eq!(parse_exit_reason("moved").unwrap(), ExitReason::Moved);
    assert_eq!(parse_exit_reason("killed").unwrap(), ExitReason::Killed);
    assert_eq!(parse_exit_reason("failed").unwrap(), ExitReason::Failed);
    assert!(parse_exit_reason("unknown").is_err());

    assert_eq!(SnapshotMode::parse("stop").unwrap(), SnapshotMode::Stop);
    assert_eq!(SnapshotMode::parse("fork").unwrap(), SnapshotMode::Fork);
    assert_eq!(
        SnapshotMode::parse("template").unwrap(),
        SnapshotMode::Template
    );
    assert_eq!(SnapshotMode::parse("pass").unwrap(), SnapshotMode::Pass);
    assert!(SnapshotMode::parse("bad").is_err());
}

#[test]
fn request_validation_and_config_errors() {
    let bad_urls = [
        "",
        "https://127.0.0.1:8080",
        "ftp://127.0.0.1:8080",
        "http://",
        "http://127.0.0.1:0",
        "http://127.0.0.1:notaport",
        "http://user:pass@127.0.0.1:8080",
        "http://127.0.0.1:8080\r\nX-Injected: 1",
        "http://127.0.0.1:8080/api?foo=bar",
    ];
    for url in bad_urls {
        let err = rvisor_sdk::Client::connect(url)
            .err()
            .unwrap_or_else(|| panic!("expected invalid config for `{url}`"));
        assert!(matches!(err, Error::InvalidConfig(_)), "got {err:?}");
    }

    let bad_key = rvisor_sdk::Client::new(
        ClientConfig::new("http://127.0.0.1:8080").with_api_key("tok\r\nEvil: 1"),
    );
    assert!(matches!(bad_key, Err(Error::InvalidConfig(_))));

    let empty_exec = ExecRequest::new(Vec::<String>::new());
    assert!(matches!(
        empty_exec.to_json_value(),
        Err(Error::InvalidInput(_))
    ));

    let resume_without_id = CreateSandboxRequest::new().with_mode(CreateMode::Resume);
    let client = rvisor_sdk::Client::connect("http://127.0.0.1:1").unwrap();
    assert!(matches!(
        client.create_sandbox(&resume_without_id),
        Err(Error::InvalidInput(_))
    ));

    let clone_without_digest = CreateSandboxRequest::new().with_mode(CreateMode::Clone);
    assert!(matches!(
        client.create_sandbox(&clone_without_digest),
        Err(Error::InvalidInput(_))
    ));

    // SnapshotResponse JSON & KV roundtrip (both full M3 fields and legacy minimal fields).
    let snap_full = rvisor_sdk::SnapshotResponse::from_json_value(
        &parse_json(
            r#"{"job_id":"job-000g000000000009","mode":"fork","snapshot_id":"ab","manifest_digest":"ab","captured_parts":3}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(snap_full.job_id, Some(JobId::new(1, 9)));
    assert_eq!(snap_full.mode, Some(SnapshotMode::Fork));
    assert_eq!(snap_full.captured_parts, Some(3));
    let snap_kv = rvisor_sdk::SnapshotResponse::from_kv_text(&snap_full.to_kv_text()).unwrap();
    assert_eq!(snap_kv, snap_full);

    let snap_legacy = rvisor_sdk::SnapshotResponse::from_json_value(
        &parse_json(r#"{"snapshot_id":"s1","manifest_digest":"cd"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(snap_legacy.job_id, None);
    assert_eq!(snap_legacy.mode, None);
    assert_eq!(snap_legacy.captured_parts, None);

    // IPv6 loopback and default port 80 URLs parse cleanly.
    assert_eq!(
        rvisor_sdk::Client::connect("http://[::1]:8080/api/")
            .unwrap()
            .base_url(),
        "http://[::1]:8080/api"
    );
    assert_eq!(
        rvisor_sdk::Client::connect("http://127.0.0.1")
            .unwrap()
            .base_url(),
        "http://127.0.0.1"
    );
}

#[test]
fn hostile_json_unicode_escapes_error_without_panicking() {
    // Multibyte UTF-8 right inside \uXXXX must not panic on char-boundary slicing.
    assert!(matches!(parse_json("\"\\u000é\""), Err(Error::Protocol(_))));
    assert!(matches!(parse_json("\"\\ué\""), Err(Error::Protocol(_))));
    // RFC 8259 4HEXDIG forbids leading `+` or `-`.
    assert!(matches!(parse_json("\"\\u+041\""), Err(Error::Protocol(_))));
    assert!(matches!(parse_json("\"\\u-041\""), Err(Error::Protocol(_))));
}

#[test]
fn parses_job_id_and_worker_job_count() {
    use rvisor_sdk::{SandboxInfo, WorkerInfo};

    let sb_json = parse_json(r#"{"job_id":"job-000g000000000033","state":"running"}"#).unwrap();
    let sb = SandboxInfo::from_json_value(&sb_json).unwrap();
    assert_eq!(sb.job_id, JobId::new(1, 99));

    let sb_kv = SandboxInfo::from_kv_text("job_id=job-001000000000000c\nstate=running\n").unwrap();
    assert_eq!(sb_kv.job_id, JobId::new(2, 12));

    let w_json =
        parse_json(r#"{"worker_id":"worker-0000000000005","state":"ready","active_jobs":7}"#)
            .unwrap();
    let w = WorkerInfo::from_json_value(&w_json).unwrap();
    assert_eq!(w.active_jobs, Some(7));
}

#[test]
fn worker_id_is_its_text_form_in_json_and_plain_text() {
    use rvisor_sdk::{SandboxInfo, WorkerInfo};

    let text = "worker-fzzzzzzzzzzzz";
    let sb_json = parse_json(&format!(
        r#"{{"job_id":"job-000g000000000033","state":"running","worker_id":"{text}"}}"#
    ))
    .unwrap();
    let sb = SandboxInfo::from_json_value(&sb_json).unwrap();
    assert_eq!(sb.worker_id, Some(u64::MAX));
    assert_eq!(
        sb.to_json_value().as_object().unwrap().get("worker_id"),
        Some(&JsonValue::from(text))
    );
    let kv = sb.to_kv_text();
    assert!(kv.contains(&format!("worker_id={text}\n")), "{kv}");
    assert_eq!(
        SandboxInfo::from_kv_text(&kv).unwrap().worker_id,
        Some(u64::MAX)
    );

    let w_json = parse_json(&format!(r#"{{"worker_id":"{text}","state":"ready"}}"#)).unwrap();
    let w = WorkerInfo::from_json_value(&w_json).unwrap();
    assert_eq!(w.worker_id, u64::MAX);
    assert_eq!(
        w.to_json_value().as_object().unwrap().get("worker_id"),
        Some(&JsonValue::from(text))
    );

    for bad in [
        "7",
        r#""7""#,
        r#""job-000g000000000033""#,
        r#""worker-g000000000000""#,
    ] {
        let sb = parse_json(&format!(
            r#"{{"job_id":"job-000g000000000033","state":"running","worker_id":{bad}}}"#
        ))
        .unwrap();
        assert!(SandboxInfo::from_json_value(&sb).is_err(), "{bad}");
        let w = parse_json(&format!(r#"{{"worker_id":{bad},"state":"ready"}}"#)).unwrap();
        assert!(WorkerInfo::from_json_value(&w).is_err(), "{bad}");
    }
    assert!(
        SandboxInfo::from_kv_text("job_id=job-000g000000000033\nstate=running\nworker_id=7\n")
            .is_err()
    );
}

#[test]
fn m5_types_roundtrip_and_path_segment_validation() {
    use rvisor_sdk::{
        AliasBinding, AliasListResponse, CreateTenantRequest, CustomDomainRecord,
        DeleteAliasResponse, DeleteIngressRouteResponse, IngressLookupResponse, IngressRouteRecord,
        IssuedApiKey, TenantRecord, UpsertIngressRouteRequest, validate_path_segment,
    };

    // URL path/query injection rejection (including bare `.` and `..` path traversal).
    for bad in [
        "", "   ", ".", "..", "../etc", "a/b", "a?b=1", "a#frag", "a%20b", "a&b", "a b", "a\nb",
    ] {
        assert!(
            matches!(
                validate_path_segment(bad, "alias"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for {bad:?}"
        );
    }
    assert_eq!(
        validate_path_segment("web-api.example.com", "hostname").unwrap(),
        "web-api.example.com"
    );

    // Alias types roundtrip.
    let binding = AliasBinding {
        alias: "api".into(),
        tenant_id: 7,
        network_id: 7,
        job_id: JobId::new(1, 42),
        updated_at_unix_ms: 1_700_000_000_000,
    };
    let parsed_binding = AliasBinding::from_json_value(&binding.to_json_value()).unwrap();
    assert_eq!(parsed_binding, binding);

    let list = AliasListResponse {
        tenant_id: 7,
        aliases: vec![binding.clone()],
    };
    assert_eq!(
        AliasListResponse::from_json_value(&list.to_json_value()).unwrap(),
        list
    );

    let del_alias = DeleteAliasResponse {
        deleted: true,
        alias: "api".into(),
        tenant_id: 7,
        job_id: JobId::new(1, 42),
    };
    assert_eq!(
        DeleteAliasResponse::from_json_value(&del_alias.to_json_value()).unwrap(),
        del_alias
    );

    // Tenant request validation & record roundtrip.
    assert!(matches!(
        CreateTenantRequest::new(0).to_json_value(),
        Err(Error::InvalidInput(_))
    ));
    let mut create_t = CreateTenantRequest::new(9);
    create_t.name = Some("acme".into());
    create_t.issue_key = true;
    let create_t_json = create_t.to_json_value().unwrap();
    assert_eq!(
        create_t_json
            .as_object()
            .unwrap()
            .get("tenant_id")
            .and_then(|v| v.as_u64()),
        Some(9)
    );

    let issued = IssuedApiKey {
        key_id: "key-1".into(),
        tenant_id: 9,
        label: "ci".into(),
        api_key: "rvk_secret".into(),
        created_at_unix_ms: 123,
    };
    assert_eq!(
        IssuedApiKey::from_json_value(&issued.to_json_value()).unwrap(),
        issued
    );

    let tenant_json = parse_json(
        r#"{"tenant_id":9,"name":"acme","quota_mode":"home_shard","enabled":true,"created_at_unix_ms":55,"keys":[{"key_id":"k1","tenant_id":9,"label":"initial","revoked":false,"created_at_unix_ms":55}]}"#,
    )
    .unwrap();
    let trec = TenantRecord::from_json_value(&tenant_json).unwrap();
    assert_eq!(trec.tenant_id, 9);
    assert_eq!(trec.keys.len(), 1);
    assert_eq!(
        TenantRecord::from_json_value(&trec.to_json_value()).unwrap(),
        trec
    );

    // Ingress route, lookup, delete, and custom domain roundtrip.
    let req = UpsertIngressRouteRequest::single_job("app.example.com", JobId::new(0, 5), 8080);
    let req_json = req.to_json_value().unwrap();
    assert_eq!(
        req_json
            .as_object()
            .unwrap()
            .get("hostname")
            .and_then(|v| v.as_str()),
        Some("app.example.com")
    );

    let route = IngressRouteRecord {
        hostname: "app.example.com".into(),
        tenant_id: 9,
        domain_kind: "custom".into(),
        exposure_mode: "shared_proxy".into(),
        target_kind: "single_job".into(),
        job_id: Some(JobId::new(0, 5)),
        service_id: None,
        network_id: 9,
        port: Some(8080),
        tls_mode: Some("terminate".into()),
        auth_mode: None,
        cert_id: None,
        directory_version: 3,
        updated_at_unix_ms: 999,
    };
    assert_eq!(
        IngressRouteRecord::from_json_value(&route.to_json_value()).unwrap(),
        route
    );

    let del_route = DeleteIngressRouteResponse {
        deleted: true,
        hostname: "app.example.com".into(),
        directory_version: 4,
    };
    assert_eq!(
        DeleteIngressRouteResponse::from_json_value(&del_route.to_json_value()).unwrap(),
        del_route
    );

    let lookup_json = parse_json(
        r#"{"routable":true,"hostname":"app.example.com","directory_version":3,"tenant_id":9,"domain_kind":"custom","exposure_mode":"shared_proxy","target":{"kind":"single_job","job_id":"job-0000000000000005","port":8080},"cert_id":0,"ownership_state":"verified"}"#,
    )
    .unwrap();
    let lookup = IngressLookupResponse::from_json_value(&lookup_json).unwrap();
    assert!(lookup.routable);
    assert_eq!(lookup.job_id, Some(JobId::new(0, 5)));
    assert_eq!(lookup.port, Some(8080));
    assert_eq!(
        IngressLookupResponse::from_json_value(&lookup.to_json_value()).unwrap(),
        lookup
    );

    // API keys must be redacted in Debug formatting.
    let mut secret_req = CreateTenantRequest::new(9);
    secret_req.api_key = Some("rvk_super_secret_req".into());
    assert!(!format!("{secret_req:?}").contains("rvk_super_secret_req"));
    assert!(format!("{secret_req:?}").contains("<redacted>"));
    assert!(!format!("{issued:?}").contains("rvk_secret"));
    assert!(format!("{issued:?}").contains("<redacted>"));
    let mut secret_trec = trec.clone();
    secret_trec.api_key = Some("rvk_super_secret_trec".into());
    assert!(!format!("{secret_trec:?}").contains("rvk_super_secret_trec"));
    assert!(format!("{secret_trec:?}").contains("<redacted>"));

    // Client rejects tenant_id == 0 before issuing any network request.
    let dummy_client =
        rvisor_sdk::Client::new(rvisor_sdk::ClientConfig::new("http://127.0.0.1:1")).unwrap();
    assert!(matches!(
        dummy_client.get_tenant(0),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        dummy_client.issue_tenant_key(0, None, None),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        dummy_client.list_tenant_keys(0),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        dummy_client.get_tenant_quotas(0),
        Err(Error::InvalidInput(_))
    ));

    let dom = CustomDomainRecord {
        hostname: "app.example.com".into(),
        tenant_id: 9,
        ownership_state: "pending_ownership".into(),
        txt_token: Some("tok-123".into()),
        owner_since_unix_ms: None,
        directory_version: 2,
        updated_at_unix_ms: 500,
    };
    assert_eq!(
        CustomDomainRecord::from_json_value(&dom.to_json_value()).unwrap(),
        dom
    );
}

#[test]
fn worker_info_topology_fields_roundtrip_and_omission() {
    use rvisor_sdk::WorkerInfo;

    // All multi-region & hardware topology fields present.
    let raw = parse_json(
        r#"{
            "worker_id": "worker-000000000001a",
            "state": "ready",
            "endpoint": "10.0.1.5:9090",
            "arch": "x86_64",
            "reclaimable": false,
            "draining": false,
            "region_id": "us-east-1",
            "az_id": "us-east-1a",
            "vpc_id": "vpc-123456",
            "cpus": 64,
            "mem_mb": 262144,
            "cpu_millis_total": 64000,
            "cpu_millis_available": 48000,
            "memory_mib_total": 262144,
            "memory_mib_available": 200000,
            "active_jobs": 3,
            "lease_term": 7,
            "identity": "worker-42"
        }"#,
    )
    .unwrap();
    let w = WorkerInfo::from_json_value(&raw).unwrap();
    assert_eq!(w.worker_id, 42);
    assert_eq!(w.region_id.as_deref(), Some("us-east-1"));
    assert_eq!(w.az_id.as_deref(), Some("us-east-1a"));
    assert_eq!(w.vpc_id.as_deref(), Some("vpc-123456"));
    assert_eq!(w.cpus, Some(64));
    assert_eq!(w.mem_mb, Some(262_144));

    let rt = WorkerInfo::from_json_value(&w.to_json_value()).unwrap();
    assert_eq!(rt, w);

    // Topology fields omitted.
    let minimal_raw =
        parse_json(r#"{"worker_id": "worker-0000000000007", "state": "ready"}"#).unwrap();
    let minimal = WorkerInfo::from_json_value(&minimal_raw).unwrap();
    assert_eq!(minimal.region_id, None);
    assert_eq!(minimal.az_id, None);
    assert_eq!(minimal.vpc_id, None);
    assert_eq!(minimal.cpus, None);
    assert_eq!(minimal.mem_mb, None);
    let minimal_obj = minimal.to_json_value();
    let minimal_map = minimal_obj.as_object().unwrap();
    for key in ["region_id", "az_id", "vpc_id", "cpus", "mem_mb"] {
        assert!(!minimal_map.contains_key(key), "unexpected key {key}");
    }

    // Empty topology strings from membership view normalize to None.
    let empty_raw = parse_json(
        r#"{"worker_id": "worker-0000000000008", "state": "ready", "region_id": "", "az_id": "", "vpc_id": ""}"#,
    )
    .unwrap();
    let empty = WorkerInfo::from_json_value(&empty_raw).unwrap();
    assert_eq!(empty.region_id, None);
    assert_eq!(empty.az_id, None);
    assert_eq!(empty.vpc_id, None);
}
