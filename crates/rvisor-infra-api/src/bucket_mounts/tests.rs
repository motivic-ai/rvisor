use rvisor_blob::BucketProvider;
use rvisor_protocol::JobRuntime;

use crate::json::parse_json;

use super::parse::parse_bucket_mounts_from_create;
use super::{MAX_BUCKET_MOUNTS_PER_SANDBOX, validate_bucket_mounts};

fn parse_body(json: &str) -> Result<Vec<super::ApiCloudBucketMount>, String> {
    let val = parse_json(json).expect("valid test JSON");
    let obj = val.as_object().expect("JSON object");
    parse_bucket_mounts_from_create(obj)
}

#[test]
fn parses_mounts_map_shape_for_s3_r2_and_gcs() {
    let mounts = parse_body(
        r#"{
            "mounts": {
                "/data": {
                    "type": "cloud_bucket",
                    "uri": "s3://ml-weights/llama",
                    "secret": "aws-ro",
                    "read_only": true,
                    "region": "us-west-2"
                },
                "/r2-out": {
                    "type": "cloud_bucket",
                    "uri": "r2://artifacts/runs",
                    "secret_name": "r2-rw",
                    "read_only": false,
                    "endpoint": "https://acct123.r2.cloudflarestorage.com"
                },
                "/gcs-pub": {
                    "uri": "gs://public-corpus/v1"
                }
            }
        }"#,
    )
    .expect("valid mounts map");

    assert_eq!(mounts.len(), 3);
    let data = mounts.iter().find(|m| m.mount_path == "/data").unwrap();
    assert_eq!(data.provider, BucketProvider::S3);
    assert_eq!(data.bucket, "ml-weights");
    assert_eq!(data.prefix, "llama");
    assert!(data.read_only);
    assert_eq!(data.secret_name.as_deref(), Some("aws-ro"));
    assert_eq!(data.region.as_deref(), Some("us-west-2"));

    let r2 = mounts.iter().find(|m| m.mount_path == "/r2-out").unwrap();
    assert_eq!(r2.provider, BucketProvider::R2);
    assert!(!r2.read_only);
    assert_eq!(r2.secret_name.as_deref(), Some("r2-rw"));
    assert_eq!(
        r2.endpoint.as_deref(),
        Some("https://acct123.r2.cloudflarestorage.com")
    );

    let gcs = mounts.iter().find(|m| m.mount_path == "/gcs-pub").unwrap();
    assert_eq!(gcs.provider, BucketProvider::Gcs);
    assert!(gcs.read_only);
    assert_eq!(gcs.secret_name, None);
}

#[test]
fn parses_bucket_mounts_array_shape() {
    let mounts = parse_body(
        r#"{
            "bucket_mounts": [
                {
                    "mount_path": "/datasets/",
                    "uri": "s3://corp-data/v2/",
                    "secret_name": "s3-creds",
                    "read_only": true
                },
                {
                    "mount_path": "/checkpoints",
                    "uri": "gs://corp-ckpts/exp1",
                    "read_only": false
                }
            ]
        }"#,
    )
    .expect("valid bucket_mounts list");

    assert_eq!(mounts.len(), 2);
    assert_eq!(mounts[0].mount_path, "/datasets");
    assert_eq!(mounts[0].uri, "s3://corp-data/v2/");
    assert!(mounts[0].read_only);
    assert_eq!(mounts[1].mount_path, "/checkpoints");
    assert!(!mounts[1].read_only);
}

#[test]
fn rejects_duplicate_mount_paths_and_traversal() {
    let dup = parse_body(
        r#"{
            "bucket_mounts": [
                {"mount_path": "/data", "uri": "s3://bucket-a/p1"},
                {"mount_path": "/data/", "uri": "s3://bucket-b/p2"}
            ]
        }"#,
    );
    assert!(dup.is_err(), "duplicate normalized mount path must fail");

    for bad_path in ["/", "relative", "/../etc", "/data/../etc", "/data//sub"] {
        let body = format!(
            r#"{{"mounts": {{"{bad_path}": {{"type": "cloud_bucket", "uri": "s3://bucket/p"}}}}}}"#
        );
        assert!(
            parse_body(&body).is_err(),
            "path {bad_path:?} must be rejected"
        );
    }
}

#[test]
fn rejects_invalid_schemes_both_keys_and_excessive_mounts() {
    assert!(
        parse_body(r#"{"mounts": {"/data": {"type": "cloud_bucket", "uri": "ftp://bucket/p"}}}"#)
            .is_err()
    );

    assert!(
        parse_body(
            r#"{
                "mounts": {"/a": {"uri": "s3://b/a"}},
                "bucket_mounts": [{"mount_path": "/b", "uri": "s3://b/b"}]
            }"#
        )
        .is_err()
    );

    // Exactly MAX_BUCKET_MOUNTS_PER_SANDBOX succeeds; +1 fails.
    let ok_items: Vec<String> = (0..MAX_BUCKET_MOUNTS_PER_SANDBOX)
        .map(|i| format!(r#"{{"mount_path": "/m{i}", "uri": "s3://bucket/p{i}"}}"#))
        .collect();
    let ok_body = format!(r#"{{"bucket_mounts": [{}]}}"#, ok_items.join(","));
    let parsed_ok = parse_body(&ok_body).expect("max mounts allowed");
    assert_eq!(parsed_ok.len(), MAX_BUCKET_MOUNTS_PER_SANDBOX);
    assert!(validate_bucket_mounts(&parsed_ok, JobRuntime::Rvisor).is_ok());
    assert!(validate_bucket_mounts(&parsed_ok, JobRuntime::Bare).is_err());
    assert!(validate_bucket_mounts(&parsed_ok, JobRuntime::Vivid).is_err());

    let too_many_items: Vec<String> = (0..=MAX_BUCKET_MOUNTS_PER_SANDBOX)
        .map(|i| format!(r#"{{"mount_path": "/m{i}", "uri": "s3://bucket/p{i}"}}"#))
        .collect();
    let too_many_body = format!(r#"{{"bucket_mounts": [{}]}}"#, too_many_items.join(","));
    assert!(parse_body(&too_many_body).is_err());
}
