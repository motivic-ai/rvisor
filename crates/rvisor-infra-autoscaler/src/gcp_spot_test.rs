use super::*;

#[test]
fn credentials_debug_redacts_access_token() {
    let creds = GcpCredentials::new("my-proj", "us-central1-a", "ya29.super-secret-token");
    let dbg = format!("{creds:?}");
    assert!(dbg.contains("my-proj"));
    assert!(dbg.contains("us-central1-a"));
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("super-secret-token"));
}

#[test]
fn derive_region_from_zone_strips_zone_letter() {
    assert_eq!(derive_region_from_zone("us-central1-a"), "us-central1");
    assert_eq!(derive_region_from_zone("europe-west4-b"), "europe-west4");
    assert_eq!(derive_region_from_zone("us-central1"), "us-central1");
}

#[test]
fn std_http_transport_rejects_https_cleanly() {
    let transport =
        StdHttpGcpTransport::new("https://compute.googleapis.com", Duration::from_secs(5));
    let err = transport
        .send_json(
            "GET",
            "/compute/v1/projects/p/zones/z/instances",
            "tok",
            None,
        )
        .unwrap_err();
    assert!(matches!(err, CloudError::ProviderUnavailable(_)));
}

#[test]
fn rfc1123_timestamp_parses_azure_not_before() {
    // 2016-09-19T18:29:47Z = 1474309787000 ms
    assert_eq!(
        parse_rfc1123_unix_ms("Mon, 19 Sep 2016 18:29:47 GMT"),
        Some(1_474_309_787_000)
    );
    assert_eq!(
        parse_rfc1123_unix_ms("19 Sep 2016 18:29:47 UTC"),
        Some(1_474_309_787_000)
    );
    assert_eq!(parse_rfc1123_unix_ms("not a date"), None);
}
