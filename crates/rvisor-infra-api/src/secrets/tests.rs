use super::SecretStoreHandle;
use rvisor_common::id::{ID_PREFIX_SECRET, validate_opaque_id};
use rvisor_infra_data::SecretRecord;

use super::json_codec::{resolved_secrets_to_json, secret_list_to_json, secret_metadata_to_json};
use super::model::{
    CreateOrUpdateSecretRequest, ResolvedSecretEntry, SecretMetadata, SecretMountMode,
    parse_secret_mode, secret_mode_as_str, validate_allow_host, validate_secret_name,
};
use super::store::{InMemorySecretStore, SecretStoreBackend, SecretStoreError};

fn sample_egress_req(name: &str, value: &str) -> CreateOrUpdateSecretRequest {
    CreateOrUpdateSecretRequest {
        name: name.to_owned(),
        value: value.to_owned(),
        mode: SecretMountMode::Egress,
        allow_hosts: vec!["api.openai.com".to_owned(), "*.ANTHROPIC.COM".to_owned()],
        inject_headers: true,
        inject_body: false,
    }
}

fn sample_env_req(name: &str, value: &str) -> CreateOrUpdateSecretRequest {
    CreateOrUpdateSecretRequest {
        name: name.to_owned(),
        value: value.to_owned(),
        mode: SecretMountMode::Env,
        allow_hosts: Vec::new(),
        inject_headers: false,
        inject_body: false,
    }
}

#[test]
fn validate_secret_name_accepts_valid_and_rejects_bad() {
    for ok in [
        "OPENAI_API_KEY",
        "db.password-1",
        "a",
        &"x".repeat(128),
        "A0_b-9.z",
    ] {
        assert!(validate_secret_name(ok).is_ok(), "should accept `{ok}`");
    }

    for bad in [
        "",
        &"x".repeat(129),
        ".",
        "..",
        "a..b",
        "foo/bar",
        "has space",
        "tab\there",
        "newline\n",
        "non_ascii_é",
        "colon:bad",
    ] {
        assert!(validate_secret_name(bad).is_err(), "should reject `{bad}`");
    }
}

#[test]
fn validate_allow_host_matches_egress_proxy_rules() {
    assert_eq!(
        validate_allow_host("API.OpenAI.COM").unwrap(),
        "api.openai.com"
    );
    assert_eq!(
        validate_allow_host("*.Example.COM").unwrap(),
        "*.example.com"
    );
    assert_eq!(validate_allow_host("sub-1.a.b.io").unwrap(), "sub-1.a.b.io");

    for bad in [
        "",
        "*",
        "*.com",
        "*.*.example.com",
        "api.*.example.com",
        "api.example.com:443",
        "https://api.example.com",
        "api.example.com/v1",
        " api.example.com",
        ".example.com",
        "example.com.",
        "-bad.example.com",
        "bad-.example.com",
        "bad_host.example.com",
        "nonascii-é.example.com",
    ] {
        assert!(
            validate_allow_host(bad).is_err(),
            "should reject allow_host `{bad}`"
        );
    }
}

#[test]
fn mode_constraints_and_rvsr_roundtrip() {
    assert_eq!(secret_mode_as_str(SecretMountMode::Egress), "egress");
    assert_eq!(secret_mode_as_str(SecretMountMode::Env), "env");
    assert_eq!(
        parse_secret_mode("EGRESS").unwrap(),
        SecretMountMode::Egress
    );
    assert_eq!(parse_secret_mode(" env ").unwrap(), SecretMountMode::Env);
    assert!(parse_secret_mode("file").is_err());

    // Egress requires non-empty allow_hosts.
    let mut bad_egress = sample_egress_req("API_KEY", "sk-secret");
    bad_egress.allow_hosts.clear();
    assert!(
        bad_egress
            .to_record("secret-00000000000000000001".into(), 1, 1, 100, 100)
            .is_err()
    );

    // Env rejects non-empty allow_hosts, inject_headers=true, inject_body=true.
    let mut bad_env_hosts = sample_env_req("DB_PASS", "pw-123");
    bad_env_hosts.allow_hosts = vec!["db.internal".into()];
    assert!(
        bad_env_hosts
            .to_record("secret-00000000000000000001".into(), 1, 1, 100, 100)
            .is_err()
    );

    let mut bad_env_body = sample_env_req("DB_PASS", "pw-123");
    bad_env_body.inject_body = true;
    assert!(
        bad_env_body
            .to_record("secret-00000000000000000001".into(), 1, 1, 100, 100)
            .is_err()
    );

    let mut bad_env_headers = sample_env_req("DB_PASS", "pw-123");
    bad_env_headers.inject_headers = true;
    assert!(
        bad_env_headers
            .to_record("secret-00000000000000000001".into(), 1, 1, 100, 100)
            .is_err()
    );

    // Empty value is rejected.
    let empty_val = sample_egress_req("API_KEY", "");
    assert!(
        empty_val
            .to_record("secret-00000000000000000001".into(), 1, 1, 100, 100)
            .is_err()
    );

    // Valid egress secret encodes/decodes cleanly via RVSR and normalizes hosts.
    let req = sample_egress_req("OPENAI_API_KEY", "sk-live-supersecret-999");
    let rec = req
        .to_record("secret-00000000000000000001".into(), 42, 3, 1_000, 2_000)
        .expect("to_record");
    let encoded = rec.encode().expect("RVSR encode");
    let decoded = SecretRecord::decode(&encoded).expect("RVSR decode");
    assert_eq!(decoded, rec);
    assert_eq!(
        decoded.allow_hosts,
        vec!["api.openai.com".to_owned(), "*.anthropic.com".to_owned()]
    );

    let meta = SecretMetadata::from_record(&decoded);
    assert_eq!(meta.id, "secret-00000000000000000001");
    assert_eq!(meta.version, 3);
    assert_eq!(meta.created_at_unix_ms, 1_000);
    assert_eq!(meta.updated_at_unix_ms, 2_000);

    let resolved = ResolvedSecretEntry::try_from_record(&decoded).expect("resolved");
    assert_eq!(resolved.value, "sk-live-supersecret-999");
    assert_eq!(resolved.version, 3);
}

#[test]
fn debug_and_public_json_never_leak_secret_plaintext() {
    let secret_plaintext = "sk-TOP-SECRET-NEVER-LEAK-7777";
    let req = sample_egress_req("OPENAI_API_KEY", secret_plaintext);
    let req_dbg = format!("{req:?}");
    assert!(
        !req_dbg.contains(secret_plaintext),
        "request Debug leaked value: {req_dbg}"
    );
    assert!(req_dbg.contains("<REDACTED"));

    let resolved = ResolvedSecretEntry {
        name: "OPENAI_API_KEY".into(),
        mode: SecretMountMode::Egress,
        allow_hosts: vec!["api.openai.com".into()],
        inject_headers: true,
        inject_body: false,
        value: secret_plaintext.into(),
        version: 1,
    };
    let resolved_dbg = format!("{resolved:?}");
    assert!(
        !resolved_dbg.contains(secret_plaintext),
        "ResolvedSecretEntry Debug leaked value: {resolved_dbg}"
    );
    assert!(resolved_dbg.contains("<REDACTED"));

    let store = InMemorySecretStore::new();
    let meta = store.create(1, &req, 5_000).expect("create");
    assert!(
        validate_opaque_id(ID_PREFIX_SECRET, &meta.id).is_ok(),
        "id={}",
        meta.id
    );

    let meta_json = secret_metadata_to_json(&meta).to_json_string();
    assert!(!meta_json.contains(secret_plaintext));
    assert!(!meta_json.contains("\"value\""));
    assert!(meta_json.contains("\"allowed_hosts\":"));
    assert!(meta_json.contains("\"created_unix_ms\":"));
    assert!(meta_json.contains("\"updated_unix_ms\":"));

    let list_json = secret_list_to_json(&[meta]).to_json_string();
    assert!(!list_json.contains(secret_plaintext));
    assert!(!list_json.contains("\"value\""));
    assert!(list_json.contains("\"items\":["));

    let internal_json = resolved_secrets_to_json(&[resolved]).to_json_string();
    assert!(internal_json.contains(secret_plaintext));
    assert!(internal_json.contains("\"allowed_hosts\":"));
}

#[test]
fn in_memory_store_crud_isolation_and_limits() {
    let store = InMemorySecretStore::with_max_per_tenant(2);

    let m1 = store
        .create(10, &sample_egress_req("B_KEY", "val-b1"), 1_000)
        .expect("create B_KEY");
    assert_eq!(m1.version, 1);

    // Duplicate create fails with AlreadyExists.
    assert!(matches!(
        store.create(10, &sample_egress_req("B_KEY", "val-b2"), 1_100),
        Err(SecretStoreError::AlreadyExists(_))
    ));

    let m2 = store
        .create(10, &sample_env_req("A_ENV", "env-val-1"), 1_200)
        .expect("create A_ENV");
    assert_eq!(m2.version, 1);

    // Third secret for tenant 10 hits per-tenant limit.
    assert!(matches!(
        store.create(10, &sample_env_req("C_OVER", "over"), 1_300),
        Err(SecretStoreError::LimitExceeded(_))
    ));

    // Tenant 20 has independent namespace and quota.
    let t20 = store
        .create(20, &sample_egress_req("B_KEY", "tenant20-val"), 1_400)
        .expect("tenant 20 create");
    assert_ne!(t20.id, m1.id);

    // List for tenant 10 is sorted by name.
    let list10 = store.list_metadata(10).expect("list 10");
    let names10: Vec<&str> = list10.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names10, vec!["A_ENV", "B_KEY"]);

    // Upsert existing bumps version while preserving id and created_at_unix_ms.
    let (rotated, created) = store
        .upsert(10, "B_KEY", &sample_egress_req("B_KEY", "val-b2"), 2_000)
        .expect("rotate B_KEY");
    assert!(!created);
    assert_eq!(rotated.id, m1.id);
    assert_eq!(rotated.created_at_unix_ms, 1_000);
    assert_eq!(rotated.updated_at_unix_ms, 2_000);
    assert_eq!(rotated.version, 2);

    // Resolve for tenant 10 returns rotated value; missing secret fails with NotFound.
    let resolved = store
        .resolve_for_worker(10, &["B_KEY".into(), "A_ENV".into()])
        .expect("resolve");
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].value, "val-b2");
    assert_eq!(resolved[0].version, 2);
    assert_eq!(resolved[1].value, "env-val-1");

    assert!(matches!(
        store.resolve_for_worker(20, &["A_ENV".into()]),
        Err(SecretStoreError::NotFound(_))
    ));

    // Delete only removes caller's tenant entry.
    assert!(store.delete(10, "B_KEY").expect("delete"));
    assert!(!store.delete(10, "B_KEY").expect("delete again"));
    assert!(store.get_metadata(20, "B_KEY").expect("get t20").is_some());
}

#[test]
fn seal_secrets_for_spawn_enforces_tenant_isolation_aad_binding_and_redaction() {
    use rvisor_infra_svid::{
        SEALED_SCOPE_HEADERS, SEALED_SECRETS_KEY_LEN, SpawnSecretsAad, unseal_spawn_secrets,
    };
    use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

    let handle = SecretStoreHandle::in_memory();
    let seal_key = [0x42u8; SEALED_SECRETS_KEY_LEN];
    let job_id = JobId::new(2, 77);
    let attempt = Attempt(1);
    let epoch = PlacementEpoch(3);

    // Empty secret names list takes the zero-tax path.
    let empty = handle
        .seal_secrets_for_spawn(&seal_key, job_id, 10, attempt, epoch, &[])
        .expect("empty names returns empty vec");
    assert!(empty.is_empty());

    let db_secret = "postgres://admin:top-secret-db-pass@db.internal/prod";
    let api_secret = "sk-live-secret-egress-token-998877";
    handle
        .create(10, &sample_env_req("DATABASE_URL", db_secret), 1_000)
        .expect("create env secret");
    handle
        .create(10, &sample_egress_req("OPENAI_API_KEY", api_secret), 1_100)
        .expect("create egress secret");
    handle
        .create(
            20,
            &sample_env_req("OTHER_TENANT_KEY", "tenant-20-private"),
            1_200,
        )
        .expect("create tenant 20 secret");

    // Tenant 10 cannot seal tenant 20's secret.
    let cross_tenant_err = handle
        .seal_secrets_for_spawn(
            &seal_key,
            job_id,
            10,
            attempt,
            epoch,
            &["OTHER_TENANT_KEY".to_owned()],
        )
        .expect_err("cross-tenant seal must fail");
    assert!(matches!(cross_tenant_err, SecretStoreError::NotFound(_)));
    assert!(!cross_tenant_err.to_string().contains("tenant-20-private"));

    // Tenant 10 seals both DirectEnv (`env`) and ProxyInjected (`egress`) secrets.
    let sealed = handle
        .seal_secrets_for_spawn(
            &seal_key,
            job_id,
            10,
            attempt,
            epoch,
            &["DATABASE_URL".to_owned(), "OPENAI_API_KEY".to_owned()],
        )
        .expect("seal for tenant 10");
    assert!(!sealed.is_empty());
    let raw_str = String::from_utf8_lossy(&sealed);
    assert!(!raw_str.contains(db_secret));
    assert!(!raw_str.contains(api_secret));

    // Unseal with matching AAD recovers split env_secrets and egress_secrets.
    let good_aad = SpawnSecretsAad {
        job_id,
        tenant_id: 10,
        attempt,
        epoch,
    };
    let bundle = unseal_spawn_secrets(&seal_key, &good_aad, &sealed).expect("unseal");
    assert_eq!(
        bundle.env_secrets,
        vec![("DATABASE_URL".to_owned(), db_secret.to_owned())]
    );
    assert_eq!(bundle.egress_secrets.len(), 1);
    assert_eq!(bundle.egress_secrets[0].env_name, "OPENAI_API_KEY");
    assert_eq!(bundle.egress_secrets[0].value, api_secret);
    assert_eq!(
        bundle.egress_secrets[0].allow_hosts,
        vec!["api.openai.com", "*.anthropic.com"]
    );
    assert_eq!(bundle.egress_secrets[0].scope, SEALED_SCOPE_HEADERS);

    // Debug representation never leaks secret values.
    let dbg = format!("{bundle:?}");
    assert!(!dbg.contains(db_secret));
    assert!(!dbg.contains(api_secret));

    // Wrong tenant / job / attempt / epoch AAD fails closed.
    let wrong_tenant = SpawnSecretsAad {
        tenant_id: 20,
        ..good_aad
    };
    assert!(unseal_spawn_secrets(&seal_key, &wrong_tenant, &sealed).is_err());
    let wrong_epoch = SpawnSecretsAad {
        epoch: PlacementEpoch(4),
        ..good_aad
    };
    assert!(unseal_spawn_secrets(&seal_key, &wrong_epoch, &sealed).is_err());
}
