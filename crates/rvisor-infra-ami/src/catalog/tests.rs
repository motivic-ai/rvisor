use super::*;

/// Lock exact `cpu_caps::ARM64_*` bit positions so they remain aligned with
/// `rvisor-kernel-platform::arm64_ami_cpu_caps_mask` (#976).
#[test]
fn arm64_cpu_caps_bit_positions_locked() {
    assert_eq!(cpu_caps::ARM64_NEON, 1 << 32);
    assert_eq!(cpu_caps::ARM64_CRYPTO_AES, 1 << 33);
    assert_eq!(cpu_caps::ARM64_LSE, 1 << 34);
    assert_eq!(cpu_caps::ARM64_DOTPROD, 1 << 35);
    assert_eq!(cpu_caps::ARM64_BF16, 1 << 36);
    assert_eq!(cpu_caps::ARM64_SVE, 1 << 37);
    assert_eq!(cpu_caps::ARM64_SVE2, 1 << 38);

    assert_eq!(
        KNOWN_ARM64_CPU_CAPS_MASK,
        (1 << 32) | (1 << 33) | (1 << 34) | (1 << 35) | (1 << 36) | (1 << 37) | (1 << 38)
    );
    assert_eq!(KNOWN_X86_CPU_CAPS_MASK, 0x0000_0000_0000_00FF);
    assert_eq!(KNOWN_X86_CPU_CAPS_MASK & KNOWN_ARM64_CPU_CAPS_MASK, 0);
}

#[test]
fn signer_key_debug_redacts_private_material() {
    let signer = AmiSignerKey::generate_ephemeral("ami-release-key-1").expect("ephemeral key");
    let dbg = format!("{signer:?}");
    assert!(dbg.contains("ami-release-key-1"));
    assert!(dbg.contains("<redacted>"));
}

#[test]
fn json_parser_rejects_oversized_and_malformed_inputs() {
    let huge = " ".repeat(MAX_CATALOG_JSON_BYTES + 1);
    assert!(matches!(
        MachineCatalogSnapshot::from_json(&huge),
        Err(CatalogError::InputTooLarge { .. })
    ));

    assert!(matches!(
        MachineCatalogSnapshot::from_json("{"),
        Err(CatalogError::JsonParse { .. })
    ));
    assert!(matches!(
        MachineCatalogSnapshot::from_json(
            "{\"schema_version\":1,\"generated_at_unix_secs\":1,\"profiles\":[],\"schema_version\":1}"
        ),
        Err(CatalogError::JsonParse { detail, .. }) if detail.contains("duplicate JSON object key")
    ));
    assert!(matches!(
        MachineCatalogSnapshot::from_json(
            "{\"schema_version\":1,\"generated_at_unix_secs\":1,\"profiles\":[],\"\\u0073chema_version\":1}"
        ),
        Err(CatalogError::JsonParse { detail, .. }) if detail.contains("duplicate JSON object key")
    ));
    assert!(matches!(
        MachineCatalogSnapshot::from_json(
            "{\"schema_version\":1,\"generated_at_unix_secs\":1,\"profiles\":[],\"extra\":true}"
        ),
        Err(CatalogError::JsonParse { .. })
    ));
}
