#![forbid(unsafe_code)]

//! Unit and `MockS3Server` integration tests for `VersionedGcLifecycleConfig`,
//! `build_versioned_gc_lifecycle_xml`, and `S3Store::install_versioned_gc_lifecycle`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_blob::{
    BlobError, DEFAULT_VERSIONED_GC_LIFECYCLE_RULE_ID, HttpRequest, HttpResponse, HttpTransport,
    MockS3Server, PlainHttpTransport, S3Api, S3Config, S3Store, VersionedGcLifecycleConfig,
    build_versioned_gc_lifecycle_xml,
};

struct RecordingTransport {
    inner: PlainHttpTransport,
    requests: Mutex<Vec<HttpRequest>>,
}

impl RecordingTransport {
    fn new() -> Self {
        Self {
            inner: PlainHttpTransport::default(),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn take_requests(&self) -> Vec<HttpRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl HttpTransport for RecordingTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        self.requests.lock().unwrap().push(req.clone());
        self.inner.send(req)
    }
}

struct FixedStatusTransport {
    status: u16,
    reason: &'static str,
    code: &'static str,
}

impl HttpTransport for FixedStatusTransport {
    fn send(&self, _req: HttpRequest) -> Result<HttpResponse, BlobError> {
        let body = format!(
            "<Error><Code>{}</Code><Message>injected</Message></Error>",
            self.code
        );
        Ok(HttpResponse {
            status: self.status,
            reason: self.reason.to_owned(),
            headers: vec![("content-type".into(), "application/xml".into())],
            body: body.into_bytes(),
        })
    }
}

fn s3_config_for(endpoint: &str, bucket: &str, prefix: Option<&str>) -> S3Config {
    let mut cfg = S3Config::new(
        endpoint,
        "us-east-1",
        bucket,
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    );
    cfg.prefix = prefix.map(str::to_owned);
    cfg.path_style = true;
    cfg.versioned = true;
    cfg.max_retries = 0;
    cfg.retry_base_delay = Duration::ZERO;
    cfg
}

#[test]
fn build_xml_default_and_custom_prefix() {
    let cfg = VersionedGcLifecycleConfig::default();
    assert_eq!(cfg.rule_id, DEFAULT_VERSIONED_GC_LIFECYCLE_RULE_ID);
    assert_eq!(cfg.noncurrent_days, 1);
    assert_eq!(cfg.newer_noncurrent_versions, None);
    assert!(cfg.expire_delete_markers);

    let xml_empty = build_versioned_gc_lifecycle_xml("", &cfg).expect("empty prefix xml");
    assert_eq!(
        xml_empty,
        "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
<Rule>\
<ID>rvisor-versioned-gc-cleanup</ID>\
<Filter><Prefix></Prefix></Filter>\
<Status>Enabled</Status>\
<Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>\
<NoncurrentVersionExpiration><NoncurrentDays>1</NoncurrentDays></NoncurrentVersionExpiration>\
</Rule>\
</LifecycleConfiguration>"
    );
    // S3 forbids combining <Days> with <ExpiredObjectDeleteMarker> in the same <Expiration>.
    assert!(!xml_empty.contains("<Days>"));

    let xml_prefixed =
        build_versioned_gc_lifecycle_xml("region-a/blobs/", &cfg).expect("custom prefix xml");
    assert!(xml_prefixed.contains("<Filter><Prefix>region-a/blobs/</Prefix></Filter>"));
}

#[test]
fn build_xml_escapes_special_characters() {
    let cfg = VersionedGcLifecycleConfig::new()
        .with_rule_id("gc&rule<\"1\">'ok'")
        .with_noncurrent_days(7);
    let xml = build_versioned_gc_lifecycle_xml("org&1/<blobs>\"'/", &cfg).expect("escaped xml");
    assert!(xml.contains("<ID>gc&amp;rule&lt;&quot;1&quot;&gt;&apos;ok&apos;</ID>"));
    assert!(xml.contains("<Prefix>org&amp;1/&lt;blobs&gt;&quot;&apos;/</Prefix>"));
    assert!(xml.contains("<NoncurrentDays>7</NoncurrentDays>"));
}

#[test]
fn build_xml_newer_noncurrent_versions_and_disable_delete_markers() {
    let with_cap = VersionedGcLifecycleConfig::new()
        .with_noncurrent_days(3)
        .with_newer_noncurrent_versions(Some(2))
        .with_expire_delete_markers(true);
    let xml_cap = build_versioned_gc_lifecycle_xml("p/", &with_cap).expect("xml with cap");
    assert!(xml_cap.contains(
        "<NoncurrentVersionExpiration><NoncurrentDays>3</NoncurrentDays><NewerNoncurrentVersions>2</NewerNoncurrentVersions></NoncurrentVersionExpiration>"
    ));
    assert!(xml_cap.contains(
        "<Expiration><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>"
    ));

    let without_dm = VersionedGcLifecycleConfig::new()
        .with_noncurrent_days(5)
        .with_expire_delete_markers(false);
    let xml_no_dm = build_versioned_gc_lifecycle_xml("p/", &without_dm).expect("xml without dm");
    assert!(!xml_no_dm.contains("<Expiration>"));
    assert!(!xml_no_dm.contains("ExpiredObjectDeleteMarker"));
    assert!(!xml_no_dm.contains("<NewerNoncurrentVersions>"));
    assert!(xml_no_dm.contains("<NoncurrentDays>5</NoncurrentDays>"));
}

#[test]
fn validation_rejects_invalid_configs() {
    // Empty rule_id
    let err = VersionedGcLifecycleConfig::new()
        .with_rule_id("")
        .validate()
        .unwrap_err();
    assert!(matches!(err, BlobError::InvalidConfig(_)));

    // 255-char rule_id is accepted; 256-char is rejected
    let ok_255 = VersionedGcLifecycleConfig::new().with_rule_id("a".repeat(255));
    assert!(ok_255.validate().is_ok());

    let err_256 = VersionedGcLifecycleConfig::new()
        .with_rule_id("a".repeat(256))
        .validate()
        .unwrap_err();
    assert!(matches!(err_256, BlobError::InvalidConfig(_)));

    // noncurrent_days == 0
    let err_days = VersionedGcLifecycleConfig::new()
        .with_noncurrent_days(0)
        .validate()
        .unwrap_err();
    assert!(matches!(err_days, BlobError::InvalidConfig(_)));

    // newer_noncurrent_versions == Some(0)
    let err_newer = VersionedGcLifecycleConfig::new()
        .with_newer_noncurrent_versions(Some(0))
        .validate()
        .unwrap_err();
    assert!(matches!(err_newer, BlobError::InvalidConfig(_)));

    // build_versioned_gc_lifecycle_xml enforces validation too
    assert!(matches!(
        build_versioned_gc_lifecycle_xml(
            "p/",
            &VersionedGcLifecycleConfig::new().with_noncurrent_days(0)
        ),
        Err(BlobError::InvalidConfig(_))
    ));
}

#[test]
fn install_versioned_gc_lifecycle_end_to_end_mock_s3() {
    let server =
        MockS3Server::start_with_bucket("versioned-gc-bucket", true).expect("start mock s3");
    let transport = Arc::new(RecordingTransport::new());
    let cfg = s3_config_for(
        &server.endpoint(),
        "versioned-gc-bucket",
        Some("tenant-a/blobs"),
    );
    let store = S3Store::with_transport(cfg, transport.clone()).expect("build S3Store");

    // Before installation, GET ?lifecycle returns None.
    assert_eq!(store.get_bucket_lifecycle().expect("get empty"), None);

    let lifecycle_cfg = VersionedGcLifecycleConfig::new()
        .with_rule_id("gc-cleanup-v1")
        .with_noncurrent_days(2)
        .with_newer_noncurrent_versions(Some(1))
        .with_expire_delete_markers(true);

    transport.take_requests();
    store
        .install_versioned_gc_lifecycle(&lifecycle_cfg)
        .expect("install versioned gc lifecycle");

    // Verify wire request: PUT /<bucket>?lifecycle with Content-MD5 and scoped prefix.
    let sent = transport.take_requests();
    assert_eq!(sent.len(), 1);
    let req = &sent[0];
    assert_eq!(req.method, "PUT");
    assert_eq!(req.target, "/versioned-gc-bucket?lifecycle=");
    let content_md5 = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-md5"))
        .map(|(_, v)| v.as_str())
        .expect("Content-MD5 header present");
    assert!(!content_md5.is_empty());

    assert_eq!(
        store
            .request_counter()
            .snapshot()
            .get(S3Api::PutBucketLifecycle),
        1
    );

    // Persisted rule round-trips via GET ?lifecycle and is strictly scoped to store prefix.
    let persisted = store
        .get_bucket_lifecycle()
        .expect("get installed lifecycle")
        .expect("lifecycle xml present");
    let expected = build_versioned_gc_lifecycle_xml("tenant-a/blobs/", &lifecycle_cfg).unwrap();
    assert_eq!(persisted, expected);
    assert!(persisted.contains("<Filter><Prefix>tenant-a/blobs/</Prefix></Filter>"));
    assert!(persisted.contains("<ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker>"));
    assert!(persisted.contains("<NoncurrentDays>2</NoncurrentDays>"));
    assert!(persisted.contains("<NewerNoncurrentVersions>1</NewerNoncurrentVersions>"));
}

#[test]
fn install_versioned_gc_lifecycle_propagates_403_and_500() {
    let cfg = s3_config_for("http://127.0.0.1:9", "bkt", Some("p"));
    let lifecycle_cfg = VersionedGcLifecycleConfig::default();

    let store_403 = S3Store::with_transport(
        cfg.clone(),
        Arc::new(FixedStatusTransport {
            status: 403,
            reason: "Forbidden",
            code: "AccessDenied",
        }),
    )
    .expect("store 403");
    let err_403 = store_403
        .install_versioned_gc_lifecycle(&lifecycle_cfg)
        .unwrap_err();
    match err_403 {
        BlobError::HttpStatus { status, message } => {
            assert_eq!(status, 403);
            assert!(message.contains("AccessDenied"), "got: {message}");
        }
        other => panic!("expected HttpStatus 403, got {other:?}"),
    }

    let store_500 = S3Store::with_transport(
        cfg,
        Arc::new(FixedStatusTransport {
            status: 500,
            reason: "Internal Server Error",
            code: "InternalError",
        }),
    )
    .expect("store 500");
    let err_500 = store_500
        .install_versioned_gc_lifecycle(&lifecycle_cfg)
        .unwrap_err();
    match err_500 {
        BlobError::HttpStatus { status, message } => {
            assert_eq!(status, 500);
            assert!(message.contains("InternalError"), "got: {message}");
        }
        other => panic!("expected HttpStatus 500, got {other:?}"),
    }
}

#[test]
fn mock_s3_rejects_invalid_combined_days_and_expired_delete_marker() {
    let server = MockS3Server::start_with_bucket("strict-lifecycle", true).expect("start mock s3");
    let store = S3Store::new(s3_config_for(&server.endpoint(), "strict-lifecycle", None))
        .expect("build store");

    let invalid_xml = "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
<Rule><ID>bad</ID><Filter><Prefix></Prefix></Filter><Status>Enabled</Status>\
<Expiration><Days>1</Days><ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration>\
</Rule></LifecycleConfiguration>";

    let err = store.put_bucket_lifecycle(invalid_xml).unwrap_err();
    assert!(
        matches!(err, BlobError::HttpStatus { status: 400, .. }),
        "expected 400 InvalidArgument, got {err:?}"
    );
}
