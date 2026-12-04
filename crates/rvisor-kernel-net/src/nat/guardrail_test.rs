use super::*;

#[test]
fn guardrail_handles_1_byte_split_pq_sni_and_http_host() {
    let mut g = DomainGuardrail::new(DomainPolicy::allowlist_only(&[
        "allowed.example.com",
        "*.trusted.io",
    ]));

    // 1-byte split TLS ClientHello with 2048-byte PQ padding before SNI!
    let hello_ok = build_test_tls_client_hello("api.trusted.io", 2048);
    let h1 = ConnHandle::new(0, 1, 1);
    let mut final_v = GuardrailVerdict::Pending;
    for b in &hello_ok {
        final_v = g.inspect_outbound_bytes(h1, core::slice::from_ref(b));
        if final_v != GuardrailVerdict::Pending {
            break;
        }
    }
    assert_eq!(
        final_v,
        GuardrailVerdict::Allowed(Some("api.trusted.io".into()))
    );

    let hello_bad = build_test_tls_client_hello("evil.example.com", 1024);
    let h2 = ConnHandle::new(0, 2, 1);
    let mut bad_v = GuardrailVerdict::Pending;
    for b in &hello_bad {
        bad_v = g.inspect_outbound_bytes(h2, core::slice::from_ref(b));
        if bad_v != GuardrailVerdict::Pending {
            break;
        }
    }
    assert_eq!(
        bad_v,
        GuardrailVerdict::Denied(Some("evil.example.com".into()))
    );

    // 1-byte split HTTP Host header!
    let http_ok = b"GET /pkg HTTP/1.1\r\nUser-Agent: curl\r\nHost: allowed.example.com:80\r\n\r\n";
    let h3 = ConnHandle::new(0, 3, 1);
    let mut hv = GuardrailVerdict::Pending;
    for b in http_ok {
        hv = g.inspect_outbound_bytes(h3, core::slice::from_ref(b));
        if hv != GuardrailVerdict::Pending {
            break;
        }
    }
    assert_eq!(
        hv,
        GuardrailVerdict::Allowed(Some("allowed.example.com".into()))
    );
}

#[test]
fn denylist_fails_closed_when_8k_budget_exhausted_before_sni_or_host() {
    let mut g = DomainGuardrail::new(DomainPolicy::denylist_only(&["evil.example.com"]));

    // TLS ClientHello with >8 KiB padding extension pushing SNI past MAX_GUARDRAIL_BUFFER_BYTES.
    let padded_tls = build_test_tls_client_hello("evil.example.com", 9000);
    let h_tls = ConnHandle::new(0, 10, 1);
    assert_eq!(
        g.inspect_outbound_bytes(h_tls, &padded_tls),
        GuardrailVerdict::Denied(None),
        "denylist mode must fail closed when TLS SNI is pushed past 8 KiB budget"
    );

    // HTTP request with >8 KiB padding header before Host:.
    let mut padded_http = b"GET / HTTP/1.1\r\nX-Pad: ".to_vec();
    padded_http.resize(padded_http.len() + MAX_GUARDRAIL_BUFFER_BYTES, b'A');
    padded_http.extend_from_slice(b"\r\nHost: evil.example.com\r\n\r\n");
    let h_http = ConnHandle::new(0, 11, 1);
    assert_eq!(
        g.inspect_outbound_bytes(h_http, &padded_http),
        GuardrailVerdict::Denied(None),
        "denylist mode must fail closed when HTTP Host is pushed past 8 KiB budget"
    );

    // When enabled with default_deny=false and NO denylist rules, >8 KiB remains allowed.
    let mut permissive = DomainGuardrail::new(DomainPolicy {
        enabled: true,
        default_deny: false,
        allowlist: Vec::new(),
        denylist: Vec::new(),
    });
    let h_perm = ConnHandle::new(0, 12, 1);
    assert_eq!(
        permissive.inspect_outbound_bytes(h_perm, &padded_tls),
        GuardrailVerdict::Allowed(None)
    );
}

#[test]
fn connect_authority_and_duplicate_conflicting_host_headers() {
    let mut g = DomainGuardrail::new(DomainPolicy::denylist_only(&["evil.example.com"]));

    // CONNECT target without Host: header is parsed and enforced.
    let h_conn_bad = ConnHandle::new(0, 20, 1);
    assert_eq!(
        g.inspect_outbound_bytes(h_conn_bad, b"CONNECT evil.example.com:443 HTTP/1.1\r\n\r\n"),
        GuardrailVerdict::Denied(Some("evil.example.com".into()))
    );

    let h_conn_ok = ConnHandle::new(0, 21, 1);
    assert_eq!(
        g.inspect_outbound_bytes(h_conn_ok, b"CONNECT ok.example.com:443 HTTP/1.1\r\n\r\n"),
        GuardrailVerdict::Allowed(Some("ok.example.com".into()))
    );

    // Duplicate conflicting Host: headers must be rejected even in denylist mode.
    let h_dup = ConnHandle::new(0, 22, 1);
    assert_eq!(
        g.inspect_outbound_bytes(
            h_dup,
            b"GET / HTTP/1.1\r\nHost: ok.example.com\r\nHost: evil.example.com\r\n\r\n",
        ),
        GuardrailVerdict::Denied(None)
    );

    // Conflicting CONNECT authority vs Host: header must be rejected.
    let h_conn_conflict = ConnHandle::new(0, 23, 1);
    assert_eq!(
        g.inspect_outbound_bytes(
            h_conn_conflict,
            b"CONNECT ok.example.com:443 HTTP/1.1\r\nHost: evil.example.com:443\r\n\r\n",
        ),
        GuardrailVerdict::Denied(None)
    );

    // Matching CONNECT authority and Host: header is allowed.
    let h_conn_match = ConnHandle::new(0, 24, 1);
    assert_eq!(
        g.inspect_outbound_bytes(
            h_conn_match,
            b"CONNECT ok.example.com:443 HTTP/1.1\r\nHost: ok.example.com:443\r\n\r\n",
        ),
        GuardrailVerdict::Allowed(Some("ok.example.com".into()))
    );
}
