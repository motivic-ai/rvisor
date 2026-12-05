use super::*;

#[test]
fn validate_secret_name_accepts_valid_and_rejects_traversal() {
    for good in ["OPENAI_API_KEY", "stripe.live-key_1", "a", "x-1.2_3"] {
        assert_eq!(validate_secret_name(good).unwrap(), good);
    }
    let max_len = "a".repeat(MAX_SECRET_NAME_LEN);
    assert_eq!(validate_secret_name(&max_len).unwrap(), max_len);

    let too_long = "a".repeat(MAX_SECRET_NAME_LEN + 1);
    for bad in [
        "",
        ".",
        "..",
        "a..b",
        "a/b",
        "has space",
        "bad:char",
        &too_long,
    ] {
        assert!(
            validate_secret_name(bad).is_err(),
            "expected error for `{bad}`"
        );
    }
}

#[test]
fn put_secret_request_redacts_value_in_debug() {
    let req = PutSecretRequest::new("sk-super-secret-value-12345")
        .with_description("prod key")
        .with_allowed_hosts(["api.openai.com"]);
    let dbg = format!("{req:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("sk-super-secret-value-12345"));
    assert!(dbg.contains("prod key"));

    assert!(PutSecretRequest::new("").validate().is_err());
    assert!(
        PutSecretRequest::new("ok")
            .with_allowed_hosts(["bad host"])
            .validate()
            .is_err()
    );
}

#[test]
fn secret_mount_validates_and_round_trips_json() {
    let mount = SecretMount::egress_proxy("OPENAI_API_KEY", ["api.openai.com"])
        .with_placeholder("__OPENAI_KEY__")
        .with_scope(SecretSubstitutionScope::HeadersAndBody)
        .with_env_var("OPENAI_API_KEY");
    let raw = mount.to_json_string().unwrap();
    assert!(raw.contains("\"mode\":\"egress\""));
    assert!(raw.contains("\"scope\":\"headers_and_body\""));
    let parsed = SecretMount::from_json_str(&raw).unwrap();
    assert_eq!(parsed, mount);

    // Egress mode requires non-empty allowed_hosts.
    let empty_hosts = SecretMount::egress_proxy("OPENAI_API_KEY", Vec::<String>::new());
    assert!(empty_hosts.validate().is_err());

    let bad_host = SecretMount::egress_proxy("OPENAI_API_KEY", ["api.openai.com\n"]);
    assert!(bad_host.validate().is_err());

    let env_mount = SecretMount::env("DB_PASS", "DATABASE_PASSWORD");
    let env_raw = env_mount.to_json_string().unwrap();
    assert!(env_raw.contains("\"mode\":\"env\""));
    assert_eq!(SecretMount::from_json_str(&env_raw).unwrap(), env_mount);
}

#[test]
fn secret_metadata_and_list_round_trip() {
    let meta = SecretMetadata {
        name: "OPENAI_API_KEY".into(),
        version: 3,
        description: Some("OpenAI key".into()),
        allowed_hosts: Some(vec!["api.openai.com".into()]),
        created_unix_ms: 1_700_000_000_000,
        updated_unix_ms: 1_700_000_001_000,
    };
    let list = SecretListResponse {
        items: vec![meta.clone()],
        next_cursor: Some("cur-2".into()),
    };
    let json = list.to_json_string();
    assert_eq!(SecretListResponse::from_json_str(&json).unwrap(), list);
    assert_eq!(
        SecretMetadata::from_json_str(&meta.to_json_string()).unwrap(),
        meta
    );
}

#[test]
fn list_secrets_query_encodes_cursor_and_limit() {
    assert_eq!(ListSecretsQuery::new().to_path(), "/v1/secrets");
    assert_eq!(
        ListSecretsQuery::new()
            .with_cursor("a/b c")
            .with_limit(25)
            .to_path(),
        "/v1/secrets?cursor=a%2Fb%20c&limit=25"
    );
}
