use std::collections::BTreeMap;
use std::fs;
use std::sync::RwLock;

use rvisor_common::hex;

use super::*;
use crate::error::DataError;

fn key_bytes(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8).wrapping_mul(17);
    }
    out
}

#[test]
fn aad_is_unambiguous_across_boundaries() {
    let a = build_entry_aad("a", "bc", b"d");
    let b = build_entry_aad("ab", "c", b"d");
    let c = build_entry_aad("a", "b", b"cd");
    assert_ne!(a, b);
    assert_ne!(a, c);
    assert_ne!(b, c);
    assert!(a.starts_with(ENTRY_AAD_DOMAIN));
}

#[test]
fn seal_unseal_roundtrip_and_fresh_nonces() {
    let ring = KeyRing::single(7, key_bytes(1)).expect("single key ring");
    let aad = build_entry_aad("rvisor", "rvisor.secrets", b"tenant:1:OPENAI_API_KEY");
    let plaintext = b"sk-live-super-secret-token-value-12345";

    let env1 = seal(&ring, &aad, plaintext).expect("seal #1");
    let env2 = seal(&ring, &aad, plaintext).expect("seal #2");
    assert_eq!(env1.len(), plaintext.len() + ENVELOPE_OVERHEAD);
    assert_eq!(env2.len(), plaintext.len() + ENVELOPE_OVERHEAD);
    assert_ne!(env1, env2, "fresh random nonce must vary ciphertext");
    assert_eq!(envelope_key_id(&env1).unwrap(), 7);
    assert_eq!(envelope_key_id(&env2).unwrap(), 7);

    // Ciphertext must not contain plaintext substring.
    assert!(
        !env1.windows(plaintext.len()).any(|w| w == plaintext),
        "envelope leaked plaintext"
    );

    assert_eq!(unseal(&ring, &aad, &env1).unwrap(), plaintext);
    assert_eq!(unseal(&ring, &aad, &env2).unwrap(), plaintext);

    // Empty plaintext roundtrip.
    let empty_env = seal(&ring, &aad, b"").expect("seal empty");
    assert_eq!(empty_env.len(), ENVELOPE_OVERHEAD);
    assert_eq!(unseal(&ring, &aad, &empty_env).unwrap(), b"");
}

#[test]
fn unseal_fails_closed_on_tampering_and_wrong_aad() {
    let ring = KeyRing::single(1, key_bytes(2)).expect("ring");
    let aad = build_entry_aad("rvisor", "secrets", b"k1");
    let env = seal(&ring, &aad, b"top-secret").expect("seal");

    // Wrong namespace / object / key AAD prevents ciphertext transplantation.
    assert!(unseal(&ring, &build_entry_aad("other", "secrets", b"k1"), &env).is_err());
    assert!(unseal(&ring, &build_entry_aad("rvisor", "other", b"k1"), &env).is_err());
    assert!(unseal(&ring, &build_entry_aad("rvisor", "secrets", b"k2"), &env).is_err());

    // Bad magic.
    let mut bad_magic = env.clone();
    bad_magic[0] ^= 0x01;
    assert!(matches!(
        unseal(&ring, &aad, &bad_magic),
        Err(DataError::InvalidFrame(_))
    ));

    // Unsupported version.
    let mut bad_ver = env.clone();
    bad_ver[4] = 2;
    assert!(matches!(
        unseal(&ring, &aad, &bad_ver),
        Err(DataError::InvalidFrame(_))
    ));

    // Zero key_id.
    let mut zero_kid = env.clone();
    zero_kid[6..10].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        unseal(&ring, &aad, &zero_kid),
        Err(DataError::InvalidFrame(_))
    ));

    // Unknown key_id.
    let mut unknown_kid = env.clone();
    unknown_kid[6..10].copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        unseal(&ring, &aad, &unknown_kid),
        Err(DataError::InvalidArgument(_))
    ));

    // Truncated envelope.
    assert!(matches!(
        unseal(&ring, &aad, &env[..ENVELOPE_OVERHEAD - 1]),
        Err(DataError::InvalidFrame(_))
    ));

    // Bit flip in nonce, ciphertext, and auth tag all fail GCM verification.
    for pos in [10usize, ENVELOPE_HEADER_LEN, env.len() - 1] {
        let mut flipped = env.clone();
        flipped[pos] ^= 0x80;
        assert!(
            matches!(
                unseal(&ring, &aad, &flipped),
                Err(DataError::InvalidFrame(_))
            ),
            "bit flip at {pos} should fail auth"
        );
    }
}

#[test]
fn key_rotation_and_rewrap() {
    let k1 = key_bytes(10);
    let k2 = key_bytes(20);
    let aad = build_entry_aad("rvisor", "secrets", b"api-key");
    let plaintext = b"rotated-secret-payload";

    let ring_v1 = KeyRing::single(1, k1).unwrap();
    let env_v1 = seal(&ring_v1, &aad, plaintext).unwrap();
    assert_eq!(envelope_key_id(&env_v1).unwrap(), 1);

    // Rewrap on same primary validates auth and returns unchanged (false).
    let (same_env, changed) = rewrap(&ring_v1, &aad, &env_v1).unwrap();
    assert!(!changed);
    assert_eq!(same_env, env_v1);
    // Rewrap with wrong AAD must still fail even when key_id matches primary!
    assert!(rewrap(&ring_v1, b"wrong-aad", &env_v1).is_err());

    // Rotate primary to key 2 while keeping key 1 for decryption.
    let mut map = BTreeMap::new();
    map.insert(1, MasterKey::new(k1));
    map.insert(2, MasterKey::new(k2));
    let ring_v2 = KeyRing::new(2, map).unwrap();
    assert_eq!(unseal(&ring_v2, &aad, &env_v1).unwrap(), plaintext);

    let (env_v2, changed) = rewrap(&ring_v2, &aad, &env_v1).unwrap();
    assert!(changed);
    assert_eq!(envelope_key_id(&env_v2).unwrap(), 2);
    assert_eq!(unseal(&ring_v2, &aad, &env_v2).unwrap(), plaintext);

    // After retiring key 1, env_v2 still unseals while env_v1 is rejected.
    let ring_only_v2 = KeyRing::single(2, k2).unwrap();
    assert_eq!(unseal(&ring_only_v2, &aad, &env_v2).unwrap(), plaintext);
    assert!(matches!(
        unseal(&ring_only_v2, &aad, &env_v1),
        Err(DataError::InvalidArgument(_))
    ));
}

#[test]
fn keyring_parse_validation() {
    let hex1 = hex::encode_lower(&key_bytes(1));
    let hex2 = hex::encode_upper(&key_bytes(2));

    // Default primary is first key line.
    let text = format!("# comment\n\n10:{hex1}\n20:{hex2}\n");
    let ring = KeyRing::parse(&text).expect("parse default primary");
    assert_eq!(ring.primary_key_id(), 10);
    assert_eq!(ring.key_ids(), vec![10, 20]);
    assert_eq!(ring.len(), 2);
    assert!(!ring.is_empty());
    assert!(ring.contains_key(10));
    assert!(ring.contains_key(20));

    // Explicit primary directive.
    let text_explicit = format!("primary:20\n10:{hex1}\n20:{hex2}\n");
    let ring2 = KeyRing::parse(&text_explicit).expect("parse explicit primary");
    assert_eq!(ring2.primary_key_id(), 20);

    // Reject empty / comment-only.
    assert!(KeyRing::parse("").is_err());
    assert!(KeyRing::parse("# only comments\n\n").is_err());
    // Reject zero key_id / primary.
    assert!(KeyRing::parse(&format!("0:{hex1}\n")).is_err());
    assert!(KeyRing::parse(&format!("primary:0\n1:{hex1}\n")).is_err());
    // Reject duplicate key_id and duplicate primary directive.
    assert!(KeyRing::parse(&format!("1:{hex1}\n1:{hex2}\n")).is_err());
    assert!(KeyRing::parse(&format!("primary:1\nprimary:1\n1:{hex1}\n")).is_err());
    // Reject primary missing from keys.
    assert!(KeyRing::parse(&format!("primary:99\n1:{hex1}\n")).is_err());
    // Reject short/invalid hex.
    assert!(KeyRing::parse("1:abcd\n").is_err());
    assert!(KeyRing::parse(&format!("1:zz{}", &hex1[2..])).is_err());
    // Reject missing colon.
    assert!(KeyRing::parse("not-a-valid-line\n").is_err());
}

#[test]
fn keyring_file_permissions_and_atomic_reload() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("master.keys");
    let hex1 = hex::encode_lower(&key_bytes(3));
    let hex2 = hex::encode_lower(&key_bytes(4));
    fs::write(&path, format!("1:{hex1}\n")).expect("write key file");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 0644 (group/world readable) MUST be rejected.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        assert!(
            matches!(
                KeyRing::load_from_file(&path),
                Err(DataError::InvalidArgument(_))
            ),
            "0644 key file must be rejected"
        );
        // 0600 MUST be accepted.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }

    let ring = KeyRing::load_from_file(&path).expect("load 0600 key file");
    assert_eq!(ring.primary_key_id(), 1);
    let lock = RwLock::new(ring);

    // Invalid replacement file must NOT disturb active ring.
    fs::write(&path, "invalid-contents\n").expect("write invalid replacement");
    assert!(KeyRing::reload_into(&lock, &path).is_err());
    assert_eq!(lock.read().unwrap().primary_key_id(), 1);
    assert!(lock.read().unwrap().contains_key(1));

    // Valid rotated replacement atomically updates active ring.
    fs::write(&path, format!("primary:2\n1:{hex1}\n2:{hex2}\n")).expect("write rotated file");
    assert_eq!(KeyRing::reload_into(&lock, &path).unwrap(), 2);
    let guard = lock.read().unwrap();
    assert_eq!(guard.primary_key_id(), 2);
    assert_eq!(guard.key_ids(), vec![1, 2]);
}

#[test]
fn debug_redaction_never_leaks_key_or_secret_bytes() {
    let raw_key = key_bytes(0x5a);
    let key_hex = hex::encode_lower(&raw_key);
    let master = MasterKey::new(raw_key);
    let master_dbg = format!("{master:?}");
    assert_eq!(master_dbg, "MasterKey([REDACTED])");
    assert!(!master_dbg.contains(&key_hex));

    let ring = KeyRing::single(42, raw_key).unwrap();
    let ring_dbg = format!("{ring:?}");
    assert!(ring_dbg.contains("primary_key_id: 42"));
    assert!(!ring_dbg.contains(&key_hex));
    assert!(!ring_dbg.contains(&format!("{raw_key:?}")));

    let secret_str = "super-sensitive-api-token-9999";
    let record = SecretRecord {
        secret_id: "sec_01".into(),
        tenant_id: 100,
        name: "OPENAI_API_KEY".into(),
        mode: SecretMountMode::Egress,
        allow_hosts: vec!["api.openai.com".into()],
        substitute_headers: true,
        substitute_body: false,
        value: secret_str.as_bytes().to_vec(),
        version: 1,
        created_at_unix_ms: 1_700_000_000_000,
        updated_at_unix_ms: 1_700_000_000_500,
    };
    let rec_dbg = format!("{record:?}");
    assert!(rec_dbg.contains("<REDACTED 30 bytes>"), "{rec_dbg}");
    assert!(!rec_dbg.contains(secret_str), "{rec_dbg}");
}

#[test]
fn secret_record_roundtrip_and_rejection_cases() {
    let egress = SecretRecord {
        secret_id: "sec_egress_1".into(),
        tenant_id: 7,
        name: "ANTHROPIC_API_KEY".into(),
        mode: SecretMountMode::Egress,
        allow_hosts: vec!["api.anthropic.com".into(), "*.example.com".into()],
        substitute_headers: true,
        substitute_body: true,
        value: b"sk-ant-1234567890".to_vec(),
        version: 3,
        created_at_unix_ms: 1000,
        updated_at_unix_ms: 2000,
    };
    let encoded = egress.encode().expect("encode egress");
    assert_eq!(&encoded[..4], &SECRET_RECORD_MAGIC);
    let decoded = SecretRecord::decode(&encoded).expect("decode egress");
    assert_eq!(decoded, egress);
    assert_eq!(
        decoded.substitution_scope(),
        SecretSubstitutionScope {
            headers: true,
            body: true
        }
    );

    let env = SecretRecord {
        secret_id: "sec_env_1".into(),
        tenant_id: 8,
        name: "DATABASE_URL".into(),
        mode: SecretMountMode::Env,
        allow_hosts: Vec::new(),
        substitute_headers: false,
        substitute_body: false,
        value: b"postgres://user:pass@db/app".to_vec(),
        version: 1,
        created_at_unix_ms: 500,
        updated_at_unix_ms: 500,
    };
    let encoded_env = env.encode().expect("encode env");
    assert_eq!(SecretRecord::decode(&encoded_env).unwrap(), env);

    // Reject Egress with empty allow_hosts.
    let mut bad_egress = egress.clone();
    bad_egress.allow_hosts.clear();
    assert!(bad_egress.encode().is_err());

    // Reject Env with non-empty allow_hosts.
    let mut bad_env = env.clone();
    bad_env.allow_hosts.push("api.example.com".into());
    assert!(bad_env.encode().is_err());

    // Reject bad magic, unsupported version, trailing bytes, unknown mode, unknown scope bits.
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(SecretRecord::decode(&bad_magic).is_err());

    let mut bad_ver = encoded.clone();
    bad_ver[4] = 99;
    assert!(SecretRecord::decode(&bad_ver).is_err());

    let mut trailing = encoded.clone();
    trailing.push(0x00);
    assert!(SecretRecord::decode(&trailing).is_err());

    // Locate mode & scope bytes right after magic(4) + ver(2) + secret_id(4+12) + tenant_id(8) + name(4+17) = 51.
    let mode_offset = 4 + 2 + 4 + egress.secret_id.len() + 8 + 4 + egress.name.len();
    let mut bad_mode = encoded.clone();
    bad_mode[mode_offset] = 9;
    assert!(SecretRecord::decode(&bad_mode).is_err());

    let mut bad_scope = encoded.clone();
    bad_scope[mode_offset + 1] = 0x80;
    assert!(SecretRecord::decode(&bad_scope).is_err());
}
