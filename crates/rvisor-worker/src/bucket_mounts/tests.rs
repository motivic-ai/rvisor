use super::*;

#[test]
fn parses_s3_r2_and_gcs_uris_into_grants() {
    let resolver = StaticBucketCredentialResolver::new().with_credentials(
        42,
        "cloud-creds",
        CloudBucketCredentials::new("AKIA_TEST_KEY", "SECRET_TEST_VALUE")
            .with_session_token("TOK_123"),
    );

    let s3_spec = CloudBucketMountSpec::new("/data/s3", "s3://ml-weights/llama3/")
        .with_secret_name("cloud-creds")
        .with_region("us-west-2");
    let s3_grant = resolve_bucket_grant(42, 1, &s3_spec, &resolver).expect("s3 grant");
    assert_eq!(s3_grant.tenant_id, 42);
    assert_eq!(s3_grant.grant_id, 1);
    assert_eq!(s3_grant.bucket, "ml-weights");
    assert_eq!(s3_grant.prefix, "llama3/");
    assert_eq!(s3_grant.endpoint, "https://s3.us-west-2.amazonaws.com");
    assert_eq!(s3_grant.region, "us-west-2");
    assert!(s3_grant.read_only);
    assert_eq!(s3_grant.credentials.access_key_id, "AKIA_TEST_KEY");
    assert_eq!(s3_grant.credentials.secret_access_key, "SECRET_TEST_VALUE");
    assert_eq!(
        s3_grant.credentials.session_token.as_deref(),
        Some("TOK_123")
    );

    let r2_spec = CloudBucketMountSpec::new("/data/r2", "r2://artifacts/builds")
        .with_read_only(false)
        .with_secret_name("cloud-creds")
        .with_endpoint("https://acct123.r2.cloudflarestorage.com");
    let r2_grant = resolve_bucket_grant(42, 2, &r2_spec, &resolver).expect("r2 grant");
    assert_eq!(r2_grant.bucket, "artifacts");
    assert_eq!(r2_grant.prefix, "builds");
    assert_eq!(
        r2_grant.endpoint,
        "https://acct123.r2.cloudflarestorage.com"
    );
    assert_eq!(r2_grant.region, "auto");
    assert!(!r2_grant.read_only);

    let gcs_spec = CloudBucketMountSpec::new("/data/gcs", "gs://public-datasets/imagenet");
    let gcs_grant = resolve_bucket_grant(42, 3, &gcs_spec, &resolver).expect("gcs grant");
    assert_eq!(gcs_grant.bucket, "public-datasets");
    assert_eq!(gcs_grant.prefix, "imagenet");
    assert_eq!(gcs_grant.endpoint, "https://storage.googleapis.com");
    assert_eq!(gcs_grant.region, "auto");
    assert!(gcs_grant.read_only);
    assert!(gcs_grant.credentials.access_key_id.is_empty());
    assert!(gcs_grant.credentials.secret_access_key.is_empty());
}

#[test]
fn rejects_mount_path_traversal_and_invalid_paths() {
    let invalid_paths = [
        "",
        "/",
        "data",
        "relative/path",
        "/data/../etc",
        "/../etc",
        "/data/./sub",
        "/data//sub",
        "/data\0evil",
        "/data\\evil",
        "/data\nnewline",
    ];
    for bad in invalid_paths {
        let err = validate_mount_path(bad).expect_err(&format!("expected error for {bad:?}"));
        assert!(
            matches!(err, BucketMountError::InvalidMountPath(_)),
            "unexpected error for {bad:?}: {err:?}"
        );
    }

    let too_long = format!("/{}", "a".repeat(MAX_MOUNT_PATH_BYTES));
    assert!(matches!(
        validate_mount_path(&too_long),
        Err(BucketMountError::InvalidMountPath(_))
    ));

    assert_eq!(validate_mount_path("/data").unwrap(), "/data");
    assert_eq!(validate_mount_path("/data/").unwrap(), "/data");
    assert_eq!(
        validate_mount_path("/mnt/datasets/v1").unwrap(),
        "/mnt/datasets/v1"
    );
}

#[test]
fn rejects_duplicate_mount_paths_after_normalization() {
    let resolver = StaticBucketCredentialResolver::new();
    let specs = vec![
        CloudBucketMountSpec::new("/data", "s3://bucket-a/p1"),
        CloudBucketMountSpec::new("/data/", "s3://bucket-b/p2"),
    ];
    let err = resolve_bucket_grants(7, &specs, &resolver).expect_err("duplicate path");
    assert_eq!(
        err,
        BucketMountError::DuplicateMountPath("/data".to_owned())
    );
}

#[test]
fn credentials_debug_redacts_all_secret_fields() {
    let creds = CloudBucketCredentials::new("AKIA_SUPER_SECRET_ID", "VERY_SECRET_KEY_MATERIAL")
        .with_session_token("STS_SESSION_TOKEN_XYZ");
    let rendered = format!("{creds:?}");
    assert!(!rendered.contains("AKIA_SUPER_SECRET_ID"), "{rendered}");
    assert!(!rendered.contains("VERY_SECRET_KEY_MATERIAL"), "{rendered}");
    assert!(!rendered.contains("STS_SESSION_TOKEN_XYZ"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");

    let resolver = StaticBucketCredentialResolver::new().with_credentials(1, "s1", creds);
    let resolver_dbg = format!("{resolver:?}");
    assert!(
        !resolver_dbg.contains("AKIA_SUPER_SECRET_ID"),
        "{resolver_dbg}"
    );
    assert!(
        !resolver_dbg.contains("VERY_SECRET_KEY_MATERIAL"),
        "{resolver_dbg}"
    );
    assert!(
        !resolver_dbg.contains("STS_SESSION_TOKEN_XYZ"),
        "{resolver_dbg}"
    );
}

#[test]
fn missing_secret_fails_closed_and_enforces_tenant_isolation() {
    let resolver = StaticBucketCredentialResolver::new().with_credentials(
        10,
        "aws-ro",
        CloudBucketCredentials::new("KEY10", "SEC10"),
    );

    // Same tenant succeeds.
    let spec =
        CloudBucketMountSpec::new("/data", "s3://tenant10-bucket/sub").with_secret_name("aws-ro");
    assert!(resolve_bucket_grant(10, 1, &spec, &resolver).is_ok());

    // Different tenant fails closed with SecretNotFound.
    let err = resolve_bucket_grant(11, 1, &spec, &resolver).expect_err("cross-tenant must fail");
    assert_eq!(
        err,
        BucketMountError::SecretNotFound {
            tenant_id: 11,
            secret_name: "aws-ro".to_owned(),
        }
    );

    // Missing secret name fails closed.
    let missing_spec = CloudBucketMountSpec::new("/data", "s3://tenant10-bucket/sub")
        .with_secret_name("nonexistent");
    assert!(matches!(
        resolve_bucket_grant(10, 1, &missing_spec, &resolver),
        Err(BucketMountError::SecretNotFound { tenant_id: 10, .. })
    ));
}

#[test]
fn rejects_unsupported_uri_scheme_and_zero_max_object_bytes() {
    let resolver = StaticBucketCredentialResolver::new();
    let bad_uri = CloudBucketMountSpec::new("/data", "ftp://bucket/key");
    assert!(matches!(
        resolve_bucket_grant(1, 1, &bad_uri, &resolver),
        Err(BucketMountError::InvalidUri(_))
    ));

    let zero_cap = CloudBucketMountSpec::new("/data", "s3://bucket/key").with_max_object_bytes(0);
    assert!(matches!(
        resolve_bucket_grant(1, 1, &zero_cap, &resolver),
        Err(BucketMountError::InvalidConfig(_))
    ));
}
