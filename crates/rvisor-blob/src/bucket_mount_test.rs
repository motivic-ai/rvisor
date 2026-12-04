use super::*;

#[test]
fn parse_s3_r2_gcs_uris_and_display() {
    let s3 = BucketUri::parse("s3://my-bucket").unwrap();
    assert_eq!(s3.provider, BucketProvider::S3);
    assert_eq!(s3.bucket, "my-bucket");
    assert_eq!(s3.prefix, "");
    assert_eq!(s3.to_string(), "s3://my-bucket");
    assert_eq!(s3.default_region(), "us-east-1");
    assert_eq!(
        s3.default_endpoint("us-west-2", None).unwrap(),
        "https://s3.us-west-2.amazonaws.com"
    );

    let r2 = BucketUri::parse("r2://team-assets/datasets/v1/").unwrap();
    assert_eq!(r2.provider, BucketProvider::R2);
    assert_eq!(r2.bucket, "team-assets");
    assert_eq!(r2.prefix, "datasets/v1/");
    assert_eq!(r2.to_string(), "r2://team-assets/datasets/v1/");
    assert_eq!(r2.default_region(), "auto");
    assert!(r2.default_endpoint("auto", None).is_err());
    assert_eq!(
        r2.default_endpoint("auto", Some("acct-1234")).unwrap(),
        "https://acct-1234.r2.cloudflarestorage.com"
    );

    let gcs = BucketUri::parse("gs://ml-checkpoints/run-7").unwrap();
    assert_eq!(gcs.provider, BucketProvider::Gcs);
    assert_eq!(gcs.bucket, "ml-checkpoints");
    assert_eq!(gcs.prefix, "run-7");
    assert_eq!(gcs.to_string(), "gs://ml-checkpoints/run-7");
    assert_eq!(gcs.default_region(), "auto");
    assert_eq!(
        gcs.default_endpoint("auto", None).unwrap(),
        "https://storage.googleapis.com"
    );
}

#[test]
fn parse_rejects_invalid_uris_and_traversal() {
    for bad in [
        "",
        "http://bucket/prefix",
        "s3://",
        "s3://my-bucket//double-slash",
        "s3://my-bucket/a/../b",
        "s3://my-bucket/./a",
        "s3://my-bucket/a?query=1",
        "s3://my-bucket/a#frag",
        "s3://my-bucket/a\\b",
        "s3://my-bucket/a\x01b",
        "r2://bad bucket/prefix",
    ] {
        assert!(
            BucketUri::parse(bad).is_err(),
            "expected invalid URI {bad:?} to be rejected"
        );
    }
}

#[test]
fn into_grant_applies_provider_defaults_and_overrides() {
    let creds = S3Credentials::new("ak", "sk");

    let r2 = BucketUri::parse("r2://r2-bucket/models/").unwrap();
    let grant = r2
        .into_grant(7, 1, None, None, Some("abc123"), creds.clone(), true)
        .unwrap();
    assert_eq!(grant.tenant_id, 7);
    assert_eq!(grant.grant_id, 1);
    assert_eq!(grant.bucket, "r2-bucket");
    assert_eq!(grant.prefix, "models/");
    assert_eq!(grant.endpoint, "https://abc123.r2.cloudflarestorage.com");
    assert_eq!(grant.region, "auto");
    assert!(grant.read_only);

    let custom = r2
        .into_grant(
            7,
            2,
            Some("http://127.0.0.1:9000"),
            Some("us-east-1"),
            None,
            creds,
            false,
        )
        .unwrap();
    assert_eq!(custom.endpoint, "http://127.0.0.1:9000");
    assert_eq!(custom.region, "us-east-1");
    assert!(!custom.read_only);
}

#[test]
fn multipart_upload_config_validation() {
    assert_eq!(
        MultipartUploadConfig::default(),
        MultipartUploadConfig {
            part_size: DEFAULT_MULTIPART_PART_SIZE,
            multipart_threshold: DEFAULT_MULTIPART_THRESHOLD,
        }
    );
    assert!(MultipartUploadConfig::with_part_size(MIN_MULTIPART_PART_SIZE - 1).is_err());
    let cfg = MultipartUploadConfig::with_part_size(MIN_MULTIPART_PART_SIZE).unwrap();
    assert_eq!(cfg.part_size, MIN_MULTIPART_PART_SIZE);
    assert_eq!(cfg.multipart_threshold, MIN_MULTIPART_PART_SIZE as u64);

    assert!(MultipartUploadConfig::for_testing(0, 0).is_err());
    let test_cfg = MultipartUploadConfig::for_testing(1024, 2048).unwrap();
    assert_eq!(test_cfg.part_size, 1024);
    assert_eq!(test_cfg.multipart_threshold, 2048);
}
