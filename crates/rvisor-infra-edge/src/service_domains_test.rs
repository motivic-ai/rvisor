use super::*;

#[test]
fn generated_label_short_with_and_without_env() {
    let without_env = ServiceUrlSpec::new("Acme", None, "Billing_API", "Web-1");
    let label = format_service_label(&without_env).expect("format without env");
    assert_eq!(label, "acme--billing-api--web-1");
    assert!(is_valid_rfc1123_label(&label));
    assert!(label.len() <= MAX_DNS_LABEL_LEN);

    let with_env = ServiceUrlSpec::new("acme", Some("Prod-US"), "billing", "api");
    let label_env = format_service_label(&with_env).expect("format with env");
    assert_eq!(label_env, "acme--prod-us--billing--api");
    assert!(is_valid_rfc1123_label(&label_env));

    let fqdn = format_service_fqdn(&with_env, "SVC.RVISOR.LOCAL.").expect("format fqdn");
    assert_eq!(fqdn, "acme--prod-us--billing--api.svc.rvisor.local");
    assert!(matches_wildcard_service_domain(&fqdn, "svc.rvisor.local"));
}

#[test]
fn generated_label_truncation_over_63_bytes_is_deterministic_and_rfc1123_valid() {
    // Exact 63-byte boundary: NOT truncated.
    // "t" (1) + "--" (2) + "a"*55 (55) + "--" (2) + "mem" (3) = 63 bytes.
    let app55 = "a".repeat(55);
    let exact63 = ServiceUrlSpec::new("t", None, &app55, "mem");
    let label63 = format_service_label(&exact63).expect("exact 63");
    assert_eq!(label63.len(), 63);
    assert_eq!(label63, format!("t--{app55}--mem"));
    assert!(is_valid_rfc1123_label(&label63));

    // 64 bytes: triggers truncation to <=56 prefix + "-<6-hex>".
    let app56 = "a".repeat(56);
    let over63 = ServiceUrlSpec::new("t", None, &app56, "mem");
    let label_trunc = format_service_label(&over63).expect("truncated 64");
    assert!(label_trunc.len() <= MAX_DNS_LABEL_LEN);
    assert!(is_valid_rfc1123_label(&label_trunc));

    // Verify exact SHA-256("tenant\0env\0app\0member") 6-hex suffix match.
    let expected_canonical = format!("t\0\0{app56}\0mem");
    let expected_hash = hex_lower(&digest(&SHA256, expected_canonical.as_bytes()).as_ref()[..3]);
    assert!(
        label_trunc.ends_with(&format!("-{expected_hash}")),
        "label `{label_trunc}` must end with `-{expected_hash}`"
    );
    assert!(
        !label_trunc.ends_with(&format!("--{expected_hash}")),
        "must never produce `--` immediately before hash suffix"
    );

    // Two long specs differing only after byte 56 must produce distinct labels!
    let long_a = ServiceUrlSpec::new(
        "enterprise-tenant-alpha",
        Some("production-us-east-1"),
        "distributed-inference-gateway",
        "worker-pool-a",
    );
    let long_b = ServiceUrlSpec::new(
        "enterprise-tenant-alpha",
        Some("production-us-east-1"),
        "distributed-inference-gateway",
        "worker-pool-b",
    );
    let la = format_service_label(&long_a).unwrap();
    let lb = format_service_label(&long_b).unwrap();
    assert!(la.len() <= MAX_DNS_LABEL_LEN && is_valid_rfc1123_label(&la));
    assert!(lb.len() <= MAX_DNS_LABEL_LEN && is_valid_rfc1123_label(&lb));
    assert_ne!(la, lb, "distinct tuples past byte 56 must not collide");
    assert_eq!(la, format_service_label(&long_a).unwrap(), "deterministic");

    // Boundary where byte 55..56 lands on `--` separator: trailing hyphens must be trimmed!
    // "tenant" (6) + "--" (2) + "e"*46 (46) + "--" (2) = 56 bytes ending in "--"!
    let env46 = "e".repeat(46);
    let hyphen_boundary = ServiceUrlSpec::new("tenant", Some(&env46), "myapp", "member");
    let hb_label = format_service_label(&hyphen_boundary).unwrap();
    assert!(hb_label.len() <= MAX_DNS_LABEL_LEN);
    assert!(is_valid_rfc1123_label(&hb_label));
    let hb_canonical = format!("tenant\0{env46}\0myapp\0member");
    let hb_hash = hex_lower(&digest(&SHA256, hb_canonical.as_bytes()).as_ref()[..3]);
    assert_eq!(hb_label, format!("tenant--{env46}-{hb_hash}"));
    assert!(!hb_label.contains(&format!("--{hb_hash}")));
}

#[test]
fn generated_label_rejects_invalid_components() {
    let invalid_cases = [
        ServiceUrlSpec::new("", None, "app", "mem"),
        ServiceUrlSpec::new("tenant", None, "", "mem"),
        ServiceUrlSpec::new("tenant", None, "app", ""),
        ServiceUrlSpec::new("tenant", Some(""), "app", "mem"),
        ServiceUrlSpec::new("---", None, "app", "mem"),
        ServiceUrlSpec::new("tenant", Some("___"), "app", "mem"),
        ServiceUrlSpec::new("tenant", None, "!!!", "mem"),
        ServiceUrlSpec::new("tenant", None, "app", "   "),
        ServiceUrlSpec::new("bad\0nul", None, "app", "mem"),
        ServiceUrlSpec::new("tenant", Some("env\nline"), "app", "mem"),
    ];
    for spec in invalid_cases {
        assert!(
            format_service_label(&spec).is_err(),
            "expected invalid spec to fail: {spec:?}"
        );
    }

    // Leading/trailing hyphens sanitize cleanly without failing.
    let padded = ServiceUrlSpec::new("--acme--", Some("-prod-"), "_app_", ".web.");
    assert_eq!(
        format_service_label(&padded).unwrap(),
        "acme--prod--app--web"
    );
}

#[test]
fn wildcard_matching_single_label_and_case_handling() {
    assert!(matches_wildcard_service_domain(
        "acme--app--web.svc.rvisor.local",
        "svc.rvisor.local"
    ));
    assert!(matches_wildcard_service_domain(
        "ACME--APP--WEB.SVC.RVISOR.LOCAL.",
        "Svc.Rvisor.Local."
    ));
    assert!(matches_wildcard_service_domain(
        &format!("{}.apps.example.org", "a".repeat(63)),
        "apps.example.org"
    ));

    // Multi-label subdomains MUST NOT match a single-label wildcard!
    assert!(!matches_wildcard_service_domain(
        "a.b.svc.rvisor.local",
        "svc.rvisor.local"
    ));
    // Bare apex, empty label, leading/trailing hyphen, >63-byte label, wrong suffix, double dot.
    assert!(!matches_wildcard_service_domain(
        "svc.rvisor.local",
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        ".svc.rvisor.local",
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        "-bad.svc.rvisor.local",
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        "bad-.svc.rvisor.local",
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        &format!("{}.svc.rvisor.local", "a".repeat(64)),
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        "foosvc.rvisor.local",
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        "foo.svc.rvisor.local..",
        "svc.rvisor.local"
    ));
    assert!(!matches_wildcard_service_domain(
        "foo.svc.rvisor.local",
        "invalid-single-label"
    ));
}
