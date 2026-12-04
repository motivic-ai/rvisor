use super::*;

#[test]
fn parses_and_normalizes_image_refs() {
    let r1 = ImageRef::parse("ubuntu:24.04").unwrap();
    assert_eq!(r1.registry, "registry-1.docker.io");
    assert_eq!(r1.repository, "library/ubuntu");
    assert_eq!(r1.reference, ImageReference::Tag("24.04".into()));
    assert_eq!(r1.manifest_reference(), "24.04");
    assert_eq!(r1.expected_digest(), None);

    let r2 = ImageRef::parse("alpine").unwrap();
    assert_eq!(r2.registry, "registry-1.docker.io");
    assert_eq!(r2.repository, "library/alpine");
    assert_eq!(r2.reference, ImageReference::Tag("latest".into()));

    let digest = format!("sha256:{}", "a".repeat(64));
    let r3 = ImageRef::parse(&format!("ubuntu@{digest}")).unwrap();
    assert_eq!(r3.registry, "registry-1.docker.io");
    assert_eq!(r3.repository, "library/ubuntu");
    assert_eq!(r3.reference, ImageReference::Digest(digest.clone()));
    assert_eq!(r3.expected_digest(), Some(digest.as_str()));

    let r4 = ImageRef::parse(&format!("ghcr.io/org/app:v1@{digest}")).unwrap();
    assert_eq!(r4.registry, "ghcr.io");
    assert_eq!(r4.repository, "org/app");
    assert_eq!(
        r4.reference,
        ImageReference::TagAndDigest {
            tag: "v1".into(),
            digest: digest.clone(),
        }
    );
    assert_eq!(r4.manifest_reference(), digest);

    let r5 = ImageRef::parse("localhost:5000/myrepo:dev").unwrap();
    assert_eq!(r5.registry, "localhost:5000");
    assert_eq!(r5.repository, "myrepo");
    assert_eq!(r5.reference, ImageReference::Tag("dev".into()));

    let r6 = ImageRef::parse("localhost:5000/myrepo").unwrap();
    assert_eq!(r6.registry, "localhost:5000");
    assert_eq!(r6.repository, "myrepo");
    assert_eq!(r6.reference, ImageReference::Tag("latest".into()));

    let r7 = ImageRef::parse("docker.io/busybox:1.36").unwrap();
    assert_eq!(r7.registry, "registry-1.docker.io");
    assert_eq!(r7.repository, "library/busybox");

    // Nit #5: case-insensitive localhost authority.
    let r8 = ImageRef::parse("LOCALHOST/myrepo:dev").unwrap();
    assert_eq!(r8.registry, "localhost");
    assert_eq!(r8.repository, "myrepo");

    // Reject invalid refs (including Minor #5 host/authority validation)
    assert!(ImageRef::parse("").is_err());
    assert!(ImageRef::parse("ubuntu:24.04 extra").is_err());
    assert!(ImageRef::parse("UPPERCASE/repo:v1").is_err());
    assert!(ImageRef::parse("ubuntu:").is_err());
    assert!(ImageRef::parse("ubuntu@sha256:short").is_err());
    assert!(ImageRef::parse("ubuntu@md5:0123456789abcdef").is_err());
    assert!(ImageRef::parse("localhost:0/repo").is_err());
    assert!(ImageRef::parse("ghcr.io/org//app").is_err());
    assert!(ImageRef::parse("example.com?q=1/repo").is_err());
    assert!(ImageRef::parse("example.com#frag/repo").is_err());
    assert!(ImageRef::parse("user@example.com/repo").is_err());
}

#[test]
fn parses_www_authenticate_bearer_challenges() {
    let hdr = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/ubuntu:pull""#;
    let parsed = parse_www_authenticate(hdr).expect("parse bearer");
    assert_eq!(
        parsed,
        AuthChallenge::Bearer(BearerChallenge {
            realm: "https://auth.docker.io/token".into(),
            service: Some("registry.docker.io".into()),
            scope: Some("repository:library/ubuntu:pull".into()),
        })
    );

    let basic = parse_www_authenticate(r#"Basic realm="private""#).expect("parse basic");
    assert_eq!(basic, AuthChallenge::Basic);

    // Blocking #2: non-ASCII WWW-Authenticate headers MUST NOT panic on UTF-8 char boundaries!
    assert_eq!(parse_www_authenticate("a€€"), None);
    assert_eq!(parse_www_authenticate("€Bearer realm=\"https://x\""), None);
    assert_eq!(parse_www_authenticate("éééé"), None);
}

#[test]
fn platform_matching_handles_arm64_variant_normalization() {
    let arm64 = TargetPlatform::parse("linux/arm64").unwrap();
    assert_eq!(arm64.match_score("linux", "arm64", None), Some(2));
    assert_eq!(arm64.match_score("linux", "arm64", Some("v8")), Some(1));
    assert_eq!(arm64.match_score("linux", "amd64", None), None);

    let arm64v8 = TargetPlatform::parse("linux/arm64/v8").unwrap();
    assert_eq!(arm64v8.match_score("linux", "arm64", Some("v8")), Some(2));
    assert_eq!(arm64v8.match_score("linux", "arm64", None), Some(1));

    // Minor #6: TargetPlatform::new normalizes arch aliases and empty variant.
    let norm = TargetPlatform::new("Linux", "x86_64", Some(String::new()));
    assert_eq!(norm.os, "linux");
    assert_eq!(norm.arch, "amd64");
    assert_eq!(norm.variant, None);
}

#[test]
fn base64_and_url_origin_helpers() {
    assert_eq!(
        rvisor_common::base64::encode_std(b"user:pass"),
        "dXNlcjpwYXNz"
    );
    assert_eq!(rvisor_common::base64::encode_std(b"a"), "YQ==");
    assert_eq!(rvisor_common::base64::encode_std(b"ab"), "YWI=");
    assert_eq!(rvisor_common::base64::encode_std(b"abc"), "YWJj");

    let u1 =
        ParsedUrl::parse("https://registry-1.docker.io/v2/library/ubuntu/blobs/sha256:x").unwrap();
    let u2 = ParsedUrl::parse("https://production.cloudflare.docker.com/blob?sig=1").unwrap();
    assert_ne!(u1.origin(), u2.origin());

    let rel = u1.resolve_location("/v2/other/path").unwrap();
    assert_eq!(rel, "https://registry-1.docker.io/v2/other/path");
    let parsed_rel = ParsedUrl::parse(&rel).unwrap();
    assert_eq!(u1.origin(), parsed_rel.origin());

    // Minor #5: uppercase scheme in Location, port 0, `#`/`@` in authority, conflicting CL.
    assert_eq!(
        u1.resolve_location("HTTPS://cdn.example/blob").unwrap(),
        "HTTPS://cdn.example/blob"
    );
    assert!(ParsedUrl::parse("https://example.com:0/v2/").is_err());
    assert!(ParsedUrl::parse("https://user@example.com/v2/").is_err());
    assert!(ParsedUrl::parse("https://example.com#evil/v2/").is_err());
    assert!(ParsedUrl::parse("https://example.com#evil").is_err());
    assert!(validate_http_token("method", "GET /").is_err());
    assert!(validate_http_token("header name", "Bad:Name").is_err());
    assert!(
        parse_content_length(
            &[
                ("content-length".into(), "5".into()),
                ("content-length".into(), "10".into()),
            ],
            200
        )
        .is_err()
    );
    assert_eq!(
        parse_content_length(
            &[
                ("content-length".into(), "5".into()),
                ("content-length".into(), "5".into()),
            ],
            200
        )
        .unwrap(),
        Some(5)
    );
}

#[test]
fn effective_layer_limit_honors_single_side_raise_and_dual_override_min() {
    let def = DEFAULT_MAX_LAYER_UNCOMPRESSED_BYTES;
    // Unchanged defaults stay at default.
    assert_eq!(effective_layer_limit(def, def, def), def);
    // Raising via PullOptions alone is not clamped by untouched IngestOptions default.
    assert_eq!(effective_layer_limit(def * 2, def, def), def * 2);
    // Raising via IngestOptions alone is not clamped by untouched PullOptions default.
    assert_eq!(effective_layer_limit(def, def * 3, def), def * 3);
    // Lowering via either side alone applies that limit.
    assert_eq!(effective_layer_limit(1024, def, def), 1024);
    assert_eq!(effective_layer_limit(def, 2048, def), 2048);
    // Customizing both sides takes the stricter (min) value.
    assert_eq!(effective_layer_limit(def * 2, def * 4, def), def * 2);
    assert_eq!(effective_layer_limit(4096, 1024, def), 1024);
}

#[test]
fn pull_image_rejects_zero_pull_layer_limits() {
    struct PanicTransport;
    impl RegistryHttpTransport for PanicTransport {
        fn send(&self, _req: RegistryRequest) -> Result<RegistryResponse, ImageError> {
            panic!("zero-limit validation must fail before network I/O")
        }
    }

    let client = OciRegistryClient::with_transport(Arc::new(PanicTransport));
    let store = rvisor_blob::MemoryStore::new();
    let img_ref = ImageRef::parse("registry.example/app:v1").unwrap();

    let err = client
        .pull_image(
            &store,
            &img_ref,
            &PullOptions::default().with_max_layer_uncompressed_bytes(0),
        )
        .unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidArchive(ref msg) if msg.contains("max_layer_uncompressed_bytes")),
        "expected InvalidArchive for zero max_layer_uncompressed_bytes, got {err:?}"
    );

    let err = client
        .pull_image(
            &store,
            &img_ref,
            &PullOptions::default().with_max_layer_entries(0),
        )
        .unwrap_err();
    assert!(
        matches!(err, ImageError::InvalidArchive(ref msg) if msg.contains("max_layer_entries")),
        "expected InvalidArchive for zero max_layer_entries, got {err:?}"
    );
}
