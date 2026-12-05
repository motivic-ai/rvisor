use super::*;

#[test]
fn revocation_event_codec_roundtrip_and_rejects_bad_version() {
    let events = [
        RevocationEvent::TenantApiKey {
            project_id: 42,
            key_id: "key-abc".to_owned(),
            revoked_at_unix_ms: 1_700_000_000_000,
        },
        RevocationEvent::RouterToken {
            project_id: 42,
            service_id: "svc-web".to_owned(),
            token_id: "rtok-123".to_owned(),
            revoked_at_unix_ms: 1_700_000_000_001,
        },
        RevocationEvent::ServiceToken {
            project_id: 42,
            service_id: None,
            token_id: "tok-ws".to_owned(),
            revoked_at_unix_ms: 1_700_000_000_002,
        },
        RevocationEvent::ServiceToken {
            project_id: 42,
            service_id: Some("svc-api".to_owned()),
            token_id: "tok-svc".to_owned(),
            revoked_at_unix_ms: 1_700_000_000_003,
        },
        RevocationEvent::TenantDisabled {
            project_id: 99,
            revoked_at_unix_ms: 1_700_000_000_004,
        },
        RevocationEvent::RouteInvalidated {
            project_id: 99,
            hostname: "app.example.com".to_owned(),
            updated_at_unix_ms: 1_700_000_000_005,
        },
    ];

    for ev in &events {
        let encoded = encode_revocation_event(ev).expect("encode");
        let decoded = decode_revocation_event(&encoded).expect("decode");
        assert_eq!(&decoded, ev);
    }

    let mut bad_ver = encode_revocation_event(&events[0]).expect("encode");
    bad_ver[4] = 99;
    bad_ver[5] = 0;
    assert!(decode_revocation_event(&bad_ver).is_err());

    let mut trailing = encode_revocation_event(&events[0]).expect("encode");
    trailing.push(0xFF);
    assert!(decode_revocation_event(&trailing).is_err());
}
