#![forbid(unsafe_code)]

use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use rvisor_infra_svid::{
    AttachTicketClaims, AttachTicketIssuer, AttachTicketKeyPair, AttachTicketKind,
    AttachTicketVerifier, AttachTicketVerifyOptions, DataGrantError, DataGrantIssuer,
    DataGrantKeyPair, DataGrantPublicKey, DataGrantVerifier, Ed25519KeyMaterial, SvidId, SvidRole,
    TicketError, base64url, parse_data_grant_key_file,
};
use rvisor_protocol::{
    Attempt, DATA_GRANT_DOMAIN, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DATA_GRANT_SIGNATURE_LEN,
    DataGrant, DataGrantEntry, JobId, MAX_DATA_GRANT_HOLDER_LEN, MAX_DATA_GRANT_LEN,
    PlacementEpoch, WireError,
};

const TICKET_DOMAIN: &[u8] = b"rvisor.attach-ticket.v1";

fn sample_grant(not_after_unix_ms: u64) -> DataGrant {
    DataGrant {
        kid: 0,
        job_id: JobId::new(3, 987_654),
        incarnation: 2,
        attempt: Attempt(1),
        epoch: PlacementEpoch(5),
        worker_id: 77,
        not_after_unix_ms,
        ephemeral_kinds: (1 << 1) | (1 << 3),
        audience: "rvisor.test/data".into(),
        namespace: "tenant.alpha".into(),
        holder: worker_identity("i-0abc1234def567890").to_spiffe_uri(),
        entries: vec![
            DataGrantEntry::new(11, 1, DATA_GRANT_OP_READ),
            DataGrantEntry::new(22, 3, DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE),
        ],
    }
}

fn worker_identity(id: &str) -> SvidId {
    SvidId::from_role("rvisor.test", &SvidRole::worker("us-west-2", id)).unwrap()
}

/// The holder is the worker's identity as its certificate states it, trust domain included:
/// what the data service compares, byte for byte, with the peer that presents the grant.
#[test]
fn a_grant_names_the_whole_identity_of_the_worker_it_was_issued_to() {
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let verifier = DataGrantVerifier::new([issuer.active_public_key()]);
    let a = worker_identity("i-0abc1234def567890");
    let b = worker_identity("i-0abc1234def567891");
    let other_domain = SvidId::from_role(
        "rvisor.other",
        &SvidRole::worker("us-west-2", "i-0abc1234def567890"),
    )
    .unwrap();

    let bytes = issuer.issue(&sample_grant(1_760_000_060_000)).unwrap();
    let grant = verifier.verify(&bytes, 1_760_000_000_000).unwrap();
    assert_eq!(
        grant.holder,
        "spiffe://rvisor.test/region/us-west-2/worker/i-0abc1234def567890"
    );
    assert_eq!(grant.holder, a.to_spiffe_uri());
    assert_ne!(grant.holder, b.to_spiffe_uri());
    assert_ne!(grant.holder, other_domain.to_spiffe_uri());
    assert_eq!(SvidId::parse_spiffe_uri(&grant.holder).unwrap(), a);

    // Changing the holder of an issued grant breaks its signature.
    let at = bytes.len() - DATA_GRANT_SIGNATURE_LEN - 1 - 2 * 10 - 1;
    assert_eq!(bytes[at], b'0');
    let mut reheld = bytes.clone();
    reheld[at] = b'1';
    assert_eq!(
        verifier.verify(&reheld, 1_760_000_000_000),
        Err(DataGrantError::InvalidSignature)
    );
}

/// The authority issues identities longer than a grant can carry; the issuer refuses to
/// sign for one, and for a path without its trust domain.
#[test]
fn issuer_refuses_a_holder_that_does_not_fit_or_is_not_a_whole_identity() {
    let issuer = DataGrantIssuer::new(DataGrantKeyPair::generate(1).unwrap());
    let refused = Err(DataGrantError::Malformed(WireError::InvalidField(
        "data_grant.holder",
    )));

    let prefix_len = worker_identity("w").to_spiffe_uri().len() - 1;
    let longest = worker_identity(&"w".repeat(MAX_DATA_GRANT_HOLDER_LEN - prefix_len));
    assert_eq!(longest.to_spiffe_uri().len(), MAX_DATA_GRANT_HOLDER_LEN);
    let mut grant = sample_grant(1_760_000_060_000);
    grant.holder = longest.to_spiffe_uri();
    assert!(issuer.issue(&grant).is_ok());

    let too_long = worker_identity(&"w".repeat(MAX_DATA_GRANT_HOLDER_LEN + 1 - prefix_len));
    grant.holder = too_long.to_spiffe_uri();
    assert_eq!(issuer.issue(&grant), refused);

    grant.holder = worker_identity("i-0abc1234def567890").path;
    assert_eq!(issuer.issue(&grant), refused);
    grant.holder = String::new();
    assert_eq!(issuer.issue(&grant), refused);
}

#[test]
fn issue_verify_and_active_kid_assignment() {
    let key = DataGrantKeyPair::generate(42).unwrap();
    let issuer = DataGrantIssuer::new(key.clone());
    let verifier = DataGrantVerifier::new([issuer.active_public_key()]);

    // Input grant carries a stale/zero kid; issuer replaces it with the active key's kid.
    let mut grant = sample_grant(1_760_000_060_000);
    grant.kid = 999;

    let bytes = issuer.issue(&grant).expect("issue grant");
    let verified = verifier
        .verify(&bytes, 1_760_000_000_000)
        .expect("verify grant");

    let mut expected = grant;
    expected.kid = 42;
    assert_eq!(verified, expected);
}

#[test]
fn single_bit_flip_anywhere_in_signed_bytes_or_signature_fails() {
    let key = DataGrantKeyPair::generate(7).unwrap();
    let issuer = DataGrantIssuer::new(key.clone());
    let verifier = DataGrantVerifier::new([key.public_key()]);

    let grant = sample_grant(1_760_000_060_000);
    let bytes = issuer.issue(&grant).unwrap();
    let signed_len = bytes.len() - DATA_GRANT_SIGNATURE_LEN;

    // Every single bit flip anywhere in the encoded grant must fail verification.
    for byte_idx in 0..bytes.len() {
        for bit in 0..8u8 {
            let mut mutated = bytes.clone();
            mutated[byte_idx] ^= 1u8 << bit;
            let err = verifier
                .verify(&mutated, 1_760_000_000_000)
                .expect_err(&format!("flip at byte {byte_idx} bit {bit} must fail"));
            if byte_idx >= signed_len {
                assert_eq!(
                    err,
                    DataGrantError::InvalidSignature,
                    "signature flip at byte {byte_idx} bit {bit} must fail with InvalidSignature"
                );
            }
        }
    }

    // Flips in non-framing signed fields (worker_id, audience bytes, namespace bytes) decode
    // cleanly and specifically fail signature verification.
    let mut flipped_worker = bytes.clone();
    flipped_worker[40] ^= 0x01;
    assert_eq!(
        verifier.verify(&flipped_worker, 1_760_000_000_000),
        Err(DataGrantError::InvalidSignature)
    );
    let mut flipped_aud = bytes.clone();
    flipped_aud[60] ^= 0x01;
    assert_eq!(
        verifier.verify(&flipped_aud, 1_760_000_000_000),
        Err(DataGrantError::InvalidSignature)
    );
}

#[test]
fn unknown_kid_and_key_rotation_lifecycle() {
    let key1 = DataGrantKeyPair::generate(1).unwrap();
    let key2 = DataGrantKeyPair::generate(2).unwrap();
    let key3 = DataGrantKeyPair::generate(3).unwrap();

    let issuer = DataGrantIssuer::new(key1.clone());
    let verifier = DataGrantVerifier::new([key1.public_key()]);

    let grant = sample_grant(1_760_000_060_000);
    let g1 = issuer.issue(&grant).unwrap();

    // Unknown kid refused before signature check.
    let empty_verifier = DataGrantVerifier::new([]);
    assert_eq!(
        empty_verifier.verify(&g1, 1_760_000_000_000),
        Err(DataGrantError::UnknownKeyId(1))
    );

    // Rotation: add key2 to verifier, rotate issuer to key2 -> both g1 and g2 verify.
    verifier.add_key(key2.public_key());
    issuer.rotate_key(key2.clone());
    let g2 = issuer.issue(&grant).unwrap();

    let v1 = verifier.verify(&g1, 1_760_000_000_000).unwrap();
    let v2 = verifier.verify(&g2, 1_760_000_000_000).unwrap();
    assert_eq!(v1.kid, 1);
    assert_eq!(v2.kid, 2);

    // Removing key1 invalidates g1 while g2 stays valid.
    assert!(verifier.remove_key(1));
    assert!(!verifier.remove_key(1));
    assert_eq!(
        verifier.verify(&g1, 1_760_000_000_000),
        Err(DataGrantError::UnknownKeyId(1))
    );
    assert_eq!(verifier.verify(&g2, 1_760_000_000_000).unwrap().kid, 2);

    // replace_keys swaps the entire key set atomically.
    issuer.rotate_key(key3.clone());
    let g3 = issuer.issue(&grant).unwrap();
    verifier.replace_keys([key3.public_key()]);
    assert_eq!(
        verifier.verify(&g2, 1_760_000_000_000),
        Err(DataGrantError::UnknownKeyId(2))
    );
    assert_eq!(verifier.verify(&g3, 1_760_000_000_000).unwrap().kid, 3);
}

#[test]
fn expiry_exact_boundary_and_verification_order() {
    let key = DataGrantKeyPair::generate(10).unwrap();
    let issuer = DataGrantIssuer::new(key.clone());
    let verifier = DataGrantVerifier::new([key.public_key()]);

    let not_after = 1_760_000_060_000u64;
    let grant = sample_grant(not_after);
    let bytes = issuer.issue(&grant).unwrap();

    // Allowed at not_after - 1 and at exactly not_after; refused at not_after + 1.
    assert!(verifier.verify(&bytes, not_after - 1).is_ok());
    assert!(verifier.verify(&bytes, not_after).is_ok());
    assert_eq!(
        verifier.verify(&bytes, not_after + 1),
        Err(DataGrantError::Expired)
    );

    // Check precedence:
    // 1. Length bound before decode.
    let oversized = vec![0u8; MAX_DATA_GRANT_LEN + 1];
    assert_eq!(
        verifier.verify(&oversized, 0),
        Err(DataGrantError::TooLarge)
    );

    // 2. Decode before kid lookup.
    assert!(matches!(
        verifier.verify(b"bad", not_after + 1),
        Err(DataGrantError::Malformed(_))
    ));

    // 3. Unknown kid before signature and expiry.
    let empty_verifier = DataGrantVerifier::new([]);
    assert_eq!(
        empty_verifier.verify(&bytes, not_after + 1),
        Err(DataGrantError::UnknownKeyId(10))
    );

    // 4. Signature before expiry.
    let mut bad_sig = bytes.clone();
    *bad_sig.last_mut().unwrap() ^= 0xFF;
    assert_eq!(
        verifier.verify(&bad_sig, not_after + 1),
        Err(DataGrantError::InvalidSignature)
    );
}

#[test]
fn cross_domain_isolation_with_attach_ticket() {
    assert_ne!(DATA_GRANT_DOMAIN, TICKET_DOMAIN);

    // Load the exact same Ed25519 keypair into both issuers and verifiers under the same kid.
    let material = Ed25519KeyMaterial::generate().unwrap();
    let pkcs8 = material.pkcs8_der().to_vec();
    let raw_pubkey = *material.public_key();
    let ring_kp = Ed25519KeyPair::from_pkcs8(&pkcs8).unwrap();
    assert_eq!(ring_kp.public_key().as_ref(), &raw_pubkey);

    let kid = 7;
    let grant_kp = DataGrantKeyPair::from_pkcs8_der(kid, pkcs8.clone()).unwrap();
    let ticket_kp = AttachTicketKeyPair::from_pkcs8_der(kid, pkcs8).unwrap();
    let grant_verifier = DataGrantVerifier::new([grant_kp.public_key()]);
    let ticket_issuer = AttachTicketIssuer::new(ticket_kp.clone());
    let ticket_verifier = AttachTicketVerifier::new([ticket_kp.public_key()]);

    // Direction 1: grant signed bytes signed under the attach-ticket domain do NOT verify as a grant.
    let mut grant = sample_grant(1_760_000_060_000);
    grant.kid = kid;
    let signed_grant_bytes = grant.encode_signed_bytes().unwrap();

    let mut ticket_domain_input =
        Vec::with_capacity(TICKET_DOMAIN.len() + signed_grant_bytes.len());
    ticket_domain_input.extend_from_slice(TICKET_DOMAIN);
    ticket_domain_input.extend_from_slice(&signed_grant_bytes);
    let ticket_domain_sig = ring_kp.sign(&ticket_domain_input);
    UnparsedPublicKey::new(&ED25519, &raw_pubkey)
        .verify(&ticket_domain_input, ticket_domain_sig.as_ref())
        .expect("signature is valid under attach-ticket domain");

    let mut forged_grant = Vec::with_capacity(signed_grant_bytes.len() + DATA_GRANT_SIGNATURE_LEN);
    forged_grant.extend_from_slice(&signed_grant_bytes);
    forged_grant.extend_from_slice(ticket_domain_sig.as_ref());
    assert_eq!(
        grant_verifier.verify(&forged_grant, 1_760_000_000_000),
        Err(DataGrantError::InvalidSignature)
    );

    // Direction 2: attach-ticket payload bytes signed under the data-grant domain do NOT verify as
    // an attach ticket.
    let issued_at = 1_760_000_000_000u64;
    let claims = AttachTicketClaims::with_default_ttl(
        grant.job_id,
        42,
        grant.epoch,
        AttachTicketKind::Pty,
        0x1234_5678,
        "10.0.0.1:9443",
        issued_at,
    );
    let valid_token = ticket_issuer.issue(&claims).unwrap();
    let raw_ticket = base64url::decode(&valid_token).unwrap();
    let ticket_payload = &raw_ticket[..raw_ticket.len() - DATA_GRANT_SIGNATURE_LEN];

    let mut grant_domain_input = Vec::with_capacity(DATA_GRANT_DOMAIN.len() + ticket_payload.len());
    grant_domain_input.extend_from_slice(DATA_GRANT_DOMAIN);
    grant_domain_input.extend_from_slice(ticket_payload);
    let grant_domain_sig = ring_kp.sign(&grant_domain_input);
    UnparsedPublicKey::new(&ED25519, &raw_pubkey)
        .verify(&grant_domain_input, grant_domain_sig.as_ref())
        .expect("signature is valid under data-grant domain");

    let mut forged_ticket_raw = Vec::with_capacity(ticket_payload.len() + DATA_GRANT_SIGNATURE_LEN);
    forged_ticket_raw.extend_from_slice(ticket_payload);
    forged_ticket_raw.extend_from_slice(grant_domain_sig.as_ref());
    let forged_ticket = base64url::encode(&forged_ticket_raw);
    assert_eq!(
        ticket_verifier.verify(&forged_ticket, &AttachTicketVerifyOptions::at(issued_at)),
        Err(TicketError::InvalidSignature)
    );
}

#[test]
fn issuer_signature_verifies_externally_over_domain_and_not_bare_bytes() {
    let key = DataGrantKeyPair::generate(17).unwrap();
    let issuer = DataGrantIssuer::new(key);
    let pub_key = issuer.active_public_key();

    let grant = sample_grant(1_760_000_060_000);
    let bytes = issuer.issue(&grant).expect("issue grant");
    let (decoded, signed_bytes, signature) = DataGrant::decode(&bytes).expect("decode grant");
    assert_eq!(decoded.kid, 17);

    let mut domain_input = Vec::with_capacity(DATA_GRANT_DOMAIN.len() + signed_bytes.len());
    domain_input.extend_from_slice(DATA_GRANT_DOMAIN);
    domain_input.extend_from_slice(signed_bytes);

    let ring_pubkey = UnparsedPublicKey::new(&ED25519, &pub_key.public_key);
    ring_pubkey
        .verify(&domain_input, signature)
        .expect("issuer signature must verify over DATA_GRANT_DOMAIN || signed_bytes");
    assert!(
        ring_pubkey.verify(signed_bytes, signature).is_err(),
        "issuer signature must not verify over bare signed_bytes without domain prefix"
    );
}

#[test]
fn verifier_accepts_hand_signed_domain_prefixed_grant() {
    let material = Ed25519KeyMaterial::generate().unwrap();
    let ring_kp = Ed25519KeyPair::from_pkcs8(material.pkcs8_der()).unwrap();
    let pub_key = DataGrantPublicKey {
        kid: 23,
        public_key: *material.public_key(),
    };
    let verifier = DataGrantVerifier::new([pub_key]);

    let mut grant = sample_grant(1_760_000_060_000);
    grant.kid = 23;
    let signed_bytes = grant.encode_signed_bytes().unwrap();

    let mut domain_input = Vec::with_capacity(DATA_GRANT_DOMAIN.len() + signed_bytes.len());
    domain_input.extend_from_slice(DATA_GRANT_DOMAIN);
    domain_input.extend_from_slice(&signed_bytes);
    let sig = ring_kp.sign(&domain_input);

    let mut raw = Vec::with_capacity(signed_bytes.len() + DATA_GRANT_SIGNATURE_LEN);
    raw.extend_from_slice(&signed_bytes);
    raw.extend_from_slice(sig.as_ref());

    assert_eq!(verifier.verify(&raw, 1_760_000_000_000), Ok(grant));
}

#[test]
fn verifier_rejects_hand_signed_bare_grant_without_domain() {
    let material = Ed25519KeyMaterial::generate().unwrap();
    let ring_kp = Ed25519KeyPair::from_pkcs8(material.pkcs8_der()).unwrap();
    let pub_key = DataGrantPublicKey {
        kid: 29,
        public_key: *material.public_key(),
    };
    let verifier = DataGrantVerifier::new([pub_key]);

    let mut grant = sample_grant(1_760_000_060_000);
    grant.kid = 29;
    let signed_bytes = grant.encode_signed_bytes().unwrap();

    let bare_sig = ring_kp.sign(&signed_bytes);
    UnparsedPublicKey::new(&ED25519, &pub_key.public_key)
        .verify(&signed_bytes, bare_sig.as_ref())
        .expect("bare signature must be valid over bare signed_bytes");

    let mut raw = Vec::with_capacity(signed_bytes.len() + DATA_GRANT_SIGNATURE_LEN);
    raw.extend_from_slice(&signed_bytes);
    raw.extend_from_slice(bare_sig.as_ref());

    assert_eq!(
        verifier.verify(&raw, 1_760_000_000_000),
        Err(DataGrantError::InvalidSignature)
    );
}

#[test]
fn key_file_parser_accepts_valid_files_and_refuses_errors_with_line_numbers() {
    let kp1 = DataGrantKeyPair::generate(1).unwrap();
    let kp2 = DataGrantKeyPair::generate(42).unwrap();
    let k1 = kp1.public_key();
    let k2 = kp2.public_key();
    let k2_upper = {
        let line = k2.to_key_file_line();
        let (kid, hex) = line.split_once(':').unwrap();
        format!("{kid}:{}", hex.to_ascii_uppercase())
    };

    let valid = format!(
        "# Data grant verification keys\n\n  # indented comment\r\n  {}  \n\n{}\r\n",
        k1.to_key_file_line(),
        k2_upper,
    );
    let parsed = parse_data_grant_key_file(&valid).expect("parse valid key file");
    assert_eq!(parsed, vec![k1, k2]);

    // Loaded keys verify grants issued by the corresponding keypairs.
    let verifier = DataGrantVerifier::new(parsed);
    let issuer = DataGrantIssuer::new(kp1);
    let g1 = issuer.issue(&sample_grant(1_760_000_060_000)).unwrap();
    assert_eq!(verifier.verify(&g1, 1_760_000_000_000).unwrap().kid, 1);
    issuer.rotate_key(kp2);
    let g2 = issuer.issue(&sample_grant(1_760_000_060_000)).unwrap();
    assert_eq!(verifier.verify(&g2, 1_760_000_000_000).unwrap().kid, 42);

    // Empty / comment-only file parses to empty list.
    assert_eq!(
        parse_data_grant_key_file("\n  \n# only comments\n").unwrap(),
        Vec::<DataGrantPublicKey>::new()
    );

    let hex64 = "a".repeat(64);
    let bad_cases: &[(&str, String, usize)] = &[
        ("missing colon on line 1", "123456".into(), 1),
        ("empty kid on line 2", format!("# ok\n:{hex64}\n"), 2),
        (
            "non-numeric kid on line 3",
            format!("# c\n\nabc:{hex64}\n"),
            3,
        ),
        ("plus-signed kid", format!("+1:{hex64}"), 1),
        ("negative kid", format!("-1:{hex64}"), 1),
        ("kid overflow u32", format!("4294967296:{hex64}"), 1),
        (
            "kid longer than 10 digits",
            format!("00000000001:{hex64}"),
            1,
        ),
        ("space before colon", format!("1 :{hex64}"), 1),
        ("space after colon", format!("1: {hex64}"), 1),
        (
            "hex too short (62 chars)",
            format!("1:{}", "a".repeat(62)),
            1,
        ),
        (
            "hex too long (66 chars)",
            format!("1:{}", "a".repeat(66)),
            1,
        ),
        (
            "hex odd length (63 chars)",
            format!("1:{}", "a".repeat(63)),
            1,
        ),
        ("0x prefix in hex", format!("1:0x{}", "a".repeat(62)), 1),
        ("non-hex char 'g'", format!("1:{}g", "a".repeat(63)), 1),
        ("inline comment after hex", format!("1:{hex64} # tail"), 1),
        (
            "duplicate kid on line 4",
            format!("# header\n7:{hex64}\n\n7:{}\n", "b".repeat(64)),
            4,
        ),
    ];

    for (name, input, expected_line) in bad_cases {
        let err = parse_data_grant_key_file(input).expect_err(&format!("case '{name}' must fail"));
        match err {
            DataGrantError::InvalidKeyFile { line, ref message } => {
                assert_eq!(
                    line, *expected_line,
                    "case '{name}': wrong line number (msg={message})"
                );
                assert!(
                    err.to_string().contains(&format!("line {expected_line}")),
                    "case '{name}': Display must name line {expected_line}: {err}"
                );
            }
            other => panic!("case '{name}': expected InvalidKeyFile, got {other:?}"),
        }
    }
}

#[test]
fn key_file_parser_bounds_error_messages_on_oversized_fields() {
    const ONE_MIB: usize = 1024 * 1024;
    let hex64 = "a".repeat(64);

    let cases: &[(&str, String, usize, bool)] = &[
        (
            "1 MiB numeric kid on line 2",
            format!("# header\n{}:{hex64}\n", "9".repeat(ONE_MIB)),
            2,
            true,
        ),
        (
            "1 MiB non-numeric kid on line 3",
            format!("# header\n\n{}:{hex64}\n", "x".repeat(ONE_MIB)),
            3,
            true,
        ),
        (
            "1 MiB hex field on line 4",
            format!("# header\n7:{hex64}\n\n8:{}\n", "a".repeat(ONE_MIB)),
            4,
            true,
        ),
        (
            "1 MiB line without colon on line 2",
            format!("# header\n{}\n", "z".repeat(ONE_MIB)),
            2,
            false,
        ),
    ];

    let one_mib_str = ONE_MIB.to_string();
    for (name, input, expected_line, expect_len_in_msg) in cases {
        let err = parse_data_grant_key_file(input).expect_err(&format!("case '{name}' must fail"));
        match err {
            DataGrantError::InvalidKeyFile { line, message } => {
                assert_eq!(line, *expected_line, "case '{name}': wrong line number");
                assert!(
                    message.len() < 200,
                    "case '{name}': message too long ({} bytes)",
                    message.len()
                );
                if *expect_len_in_msg {
                    assert!(
                        message.contains(&one_mib_str),
                        "case '{name}': expected length {ONE_MIB} in message: {message}"
                    );
                }
            }
            other => panic!("case '{name}': expected InvalidKeyFile, got {other:?}"),
        }
    }

    // Short non-numeric kid also reports length rather than echoing contents.
    let err = parse_data_grant_key_file(&format!("secret!:{hex64}")).unwrap_err();
    match err {
        DataGrantError::InvalidKeyFile { line, message } => {
            assert_eq!(line, 1);
            assert!(message.len() < 200);
            assert!(
                !message.contains("secret!"),
                "message must not echo raw kid contents: {message}"
            );
            assert!(
                message.contains('7'),
                "message must report kid length: {message}"
            );
        }
        other => panic!("expected InvalidKeyFile, got {other:?}"),
    }
}
