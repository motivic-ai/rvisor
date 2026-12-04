use http::header::{self, HeaderMap, HeaderName, HeaderValue};

use super::super::types::{AllowHostPattern, EgressSecretRule, SecretInjectionScope};
use super::*;

fn make_rule(placeholder: &str, value: &str, headers: bool, body: bool) -> EgressSecretRule {
    EgressSecretRule {
        name: "test-secret".into(),
        env_name: None,
        placeholder: placeholder.into(),
        value: value.into(),
        allow_hosts: vec![AllowHostPattern::parse("api.allowed.test").unwrap()],
        scope: SecretInjectionScope {
            headers,
            body,
            max_body_bytes: 1024,
        },
    }
}

#[test]
fn substitute_headers_replaces_allowed_headers_and_skips_protected_headers() {
    let ph = "rvsec_ph_0000111122223333";
    let rule = make_rule(ph, "real-token-xyz", true, false);

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {ph}")).unwrap(),
    );
    headers.insert(header::HOST, HeaderValue::from_str(ph).unwrap());
    headers.insert(
        header::PROXY_AUTHORIZATION,
        HeaderValue::from_str(ph).unwrap(),
    );
    headers.insert(
        HeaderName::from_static("proxy-connection"),
        HeaderValue::from_str(ph).unwrap(),
    );
    headers.insert(
        HeaderName::from_static("x-multi"),
        HeaderValue::from_str(&format!("{ph}:{ph}")).unwrap(),
    );

    let count = substitute_headers(&mut headers, &[rule]).unwrap();
    assert_eq!(count, 3);
    assert_eq!(
        headers.get(header::AUTHORIZATION).unwrap(),
        "Bearer real-token-xyz"
    );
    assert_eq!(
        headers.get("x-multi").unwrap(),
        "real-token-xyz:real-token-xyz"
    );
    // Protected headers MUST NOT be mutated.
    assert_eq!(headers.get(header::HOST).unwrap(), ph);
    assert_eq!(headers.get(header::PROXY_AUTHORIZATION).unwrap(), ph);
    assert_eq!(headers.get("proxy-connection").unwrap(), ph);
}

#[test]
fn substitute_headers_fails_closed_on_crlf_in_secret_value_without_leaking_secret() {
    let ph = "rvsec_ph_aaaabbbbccccdddd";
    let secret = "bad\r\nX-Injected: evil-secret-leak";
    let rule = make_rule(ph, secret, true, false);

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {ph}")).unwrap(),
    );

    let err = substitute_headers(&mut headers, &[rule]).unwrap_err();
    let msg = format!("{err}");
    assert!(!msg.contains("evil-secret-leak"));
    assert!(msg.contains("authorization"));
}

#[test]
fn substitute_body_respects_opt_in_and_prevents_chained_substitution() {
    let ph1 = "rvsec_ph_1111111111111111";
    let ph2 = "rvsec_ph_2222222222222222";

    // When body=false, body is completely untouched.
    let header_only = make_rule(ph1, "secret-one", true, false);
    let input = format!("{{\"key\":\"{ph1}\"}}");
    let (out, count) = substitute_body(input.as_bytes(), &[header_only]);
    assert_eq!(count, 0);
    assert_eq!(out, input.as_bytes());

    // When body=true, replacement is single-pass so value containing ph2 is NOT re-substituted.
    let r1 = make_rule(ph1, ph2, true, true);
    let r2 = make_rule(ph2, "secret-two", true, true);
    let body = format!("first={ph1}&second={ph2}");
    let (out, count) = substitute_body(body.as_bytes(), &[r1, r2]);
    assert_eq!(count, 2);
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!("first={ph2}&second=secret-two")
    );
}
