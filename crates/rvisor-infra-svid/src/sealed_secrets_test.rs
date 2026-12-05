use super::*;

fn sample_aad() -> SpawnSecretsAad {
    SpawnSecretsAad {
        job_id: JobId {
            shard: 3,
            sequence: 42,
        },
        tenant_id: 99,
        attempt: Attempt(1),
        epoch: PlacementEpoch(7),
    }
}

fn sample_key() -> [u8; SEALED_SECRETS_KEY_LEN] {
    [0x5au8; SEALED_SECRETS_KEY_LEN]
}

fn sample_bundle() -> SpawnSecretsBundle {
    SpawnSecretsBundle {
        env_secrets: vec![
            (
                "DATABASE_URL".to_owned(),
                "postgres://user:supersecret@db.internal/app".to_owned(),
            ),
            ("APP_MODE".to_owned(), "prod".to_owned()),
        ],
        egress_secrets: vec![SealedEgressSecret {
            env_name: "OPENAI_API_KEY".to_owned(),
            value: "sk-live-very-secret-openai-token-12345".to_owned(),
            allow_hosts: vec!["api.openai.com".to_owned(), "*.openai.com".to_owned()],
            scope: SEALED_SCOPE_HEADERS,
        }],
    }
}

#[test]
fn seal_unseal_roundtrip_and_nonce_randomness() {
    let key = sample_key();
    let aad = sample_aad();
    let bundle = sample_bundle();

    let sealed1 = seal_spawn_secrets(&key, &aad, &bundle).expect("seal 1");
    let sealed2 = seal_spawn_secrets(&key, &aad, &bundle).expect("seal 2");
    assert_ne!(sealed1, sealed2, "fresh random nonces must differ");

    let unsealed = unseal_spawn_secrets(&key, &aad, &sealed1).expect("unseal 1");
    assert_eq!(unsealed, bundle);

    // Ciphertext must not contain plaintext secret values.
    let raw_str = String::from_utf8_lossy(&sealed1);
    assert!(!raw_str.contains("supersecret"));
    assert!(!raw_str.contains("sk-live-very-secret-openai-token-12345"));
}

#[test]
fn debug_redacts_all_secret_values() {
    let bundle = sample_bundle();
    let dbg = format!("{bundle:?}");
    assert!(dbg.contains("DATABASE_URL"));
    assert!(dbg.contains("OPENAI_API_KEY"));
    assert!(dbg.contains("<REDACTED"));
    assert!(!dbg.contains("supersecret"));
    assert!(!dbg.contains("sk-live-very-secret-openai-token-12345"));
}

#[test]
fn aad_mismatch_fails_closed_for_every_dimension() {
    let key = sample_key();
    let aad = sample_aad();
    let sealed = seal_spawn_secrets(&key, &aad, &sample_bundle()).expect("seal");

    let bad_job = SpawnSecretsAad {
        job_id: JobId {
            shard: 3,
            sequence: 43,
        },
        ..aad
    };
    let bad_tenant = SpawnSecretsAad {
        tenant_id: 100,
        ..aad
    };
    let bad_attempt = SpawnSecretsAad {
        attempt: Attempt(2),
        ..aad
    };
    let bad_epoch = SpawnSecretsAad {
        epoch: PlacementEpoch(8),
        ..aad
    };

    for wrong_aad in [bad_job, bad_tenant, bad_attempt, bad_epoch] {
        let err = unseal_spawn_secrets(&key, &wrong_aad, &sealed)
            .expect_err("wrong AAD must fail closed");
        assert!(matches!(err, SealedSecretsError::AuthenticationFailed(_)));
    }

    let mut wrong_key = key;
    wrong_key[0] ^= 0x01;
    let err =
        unseal_spawn_secrets(&wrong_key, &aad, &sealed).expect_err("wrong key must fail closed");
    assert!(matches!(err, SealedSecretsError::AuthenticationFailed(_)));
}

#[test]
fn tampered_ciphertext_and_bad_version_fail_closed() {
    let key = sample_key();
    let aad = sample_aad();
    let mut sealed = seal_spawn_secrets(&key, &aad, &sample_bundle()).expect("seal");

    // Flip a byte in the ciphertext/tag.
    let last = sealed.len() - 1;
    sealed[last] ^= 0x80;
    assert!(matches!(
        unseal_spawn_secrets(&key, &aad, &sealed),
        Err(SealedSecretsError::AuthenticationFailed(_))
    ));

    // Flip back and corrupt version byte.
    sealed[last] ^= 0x80;
    sealed[0] = 99;
    assert!(matches!(
        unseal_spawn_secrets(&key, &aad, &sealed),
        Err(SealedSecretsError::UnsupportedVersion(99))
    ));

    // Truncated blob.
    assert!(matches!(
        unseal_spawn_secrets(&key, &aad, &[SEALED_SECRETS_VERSION, 1, 2, 3]),
        Err(SealedSecretsError::AuthenticationFailed(_))
    ));
}

#[test]
fn rejects_oversized_bundle() {
    let key = sample_key();
    let aad = sample_aad();
    let huge = SpawnSecretsBundle {
        env_secrets: vec![("HUGE".to_owned(), "x".repeat(MAX_SEALED_SECRETS_BYTES))],
        egress_secrets: Vec::new(),
    };
    let err = seal_spawn_secrets(&key, &aad, &huge).expect_err("oversized bundle must fail");
    assert!(matches!(err, SealedSecretsError::TooLarge { .. }));
}

#[test]
fn key_file_roundtrip_and_redacted_errors() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let key_path = tmp.path().join("seal.key");
    let key = sample_key();
    std::fs::write(&key_path, format!("{}\n", hex::encode_lower(&key))).expect("write key");

    let loaded = read_secrets_seal_key_file(&key_path).expect("read key file");
    assert_eq!(loaded, key);

    let bad_path = tmp.path().join("bad.key");
    let sensitive_bad = "not-a-valid-key-super-secret-leak-check";
    std::fs::write(&bad_path, sensitive_bad).expect("write bad key");
    let err = read_secrets_seal_key_file(&bad_path).expect_err("bad key must fail");
    let msg = err.to_string();
    assert!(!msg.contains(sensitive_bad));
}
