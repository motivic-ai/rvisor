use super::*;

#[test]
fn bucket_mount_builders_and_json_round_trip() {
    let mount = CloudBucketMount::s3("datasets-prod", "/mnt/data")
        .with_prefix("v2/train")
        .with_mode(BucketMountMode::Ro)
        .with_endpoint("https://s3.us-east-1.amazonaws.com")
        .with_region("us-east-1")
        .with_credentials_secret("AWS_CREDS");
    let raw = mount.to_json_string().unwrap();
    assert!(raw.contains("\"provider\":\"s3\""));
    assert!(raw.contains("\"mode\":\"ro\""));
    assert_eq!(CloudBucketMount::from_json_str(&raw).unwrap(), mount);

    let r2 = CloudBucketMount::r2("artifacts", "/mnt/r2").with_mode(BucketMountMode::Rw);
    assert_eq!(r2.provider, BucketProvider::R2);
    assert!(r2.validate().is_ok());

    let gcs = CloudBucketMount::gcs("weights", "/mnt/gcs");
    assert_eq!(gcs.provider, BucketProvider::Gcs);
    assert!(gcs.validate().is_ok());
}

#[test]
fn bucket_mount_validation_rejects_bad_inputs() {
    assert!(CloudBucketMount::s3("", "/mnt/data").validate().is_err());
    assert!(
        CloudBucketMount::s3("bad bucket", "/mnt/data")
            .validate()
            .is_err()
    );
    assert!(
        CloudBucketMount::s3("b", "relative/path")
            .validate()
            .is_err()
    );
    assert!(CloudBucketMount::s3("b", "/mnt/../etc").validate().is_err());
    assert!(CloudBucketMount::s3("b", "/mnt/\0bad").validate().is_err());
    assert!(
        CloudBucketMount::s3("b", "/mnt/ok")
            .with_endpoint("   ")
            .validate()
            .is_err()
    );
    assert!(
        CloudBucketMount::s3("b", "/mnt/ok")
            .with_region("")
            .validate()
            .is_err()
    );
    assert!(
        CloudBucketMount::s3("b", "/mnt/ok")
            .with_credentials_secret("   ")
            .validate()
            .is_err()
    );
    assert!(
        CloudBucketMount::s3("b", "/mnt/ok")
            .with_credentials_secret("../evil")
            .validate()
            .is_err()
    );
}
