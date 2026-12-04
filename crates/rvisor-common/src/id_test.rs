use super::*;

#[test]
fn crockford_alphabet_is_32_sorted_lowercase_ascii_and_bijective() {
    assert_eq!(CROCKFORD_ALPHABET.len(), 32);
    for window in CROCKFORD_ALPHABET.windows(2) {
        assert!(
            window[0] < window[1],
            "alphabet must be strictly ASCII-sorted for lexicographic ordering"
        );
    }
    for excluded in *b"ilouILOU" {
        assert_eq!(CROCKFORD_DECODE[excluded as usize], CROCKFORD_INVALID);
    }
    let mut valid_count = 0usize;
    for byte in 0u8..=u8::MAX {
        let decoded = CROCKFORD_DECODE[byte as usize];
        if decoded != CROCKFORD_INVALID {
            assert_eq!(CROCKFORD_ALPHABET[decoded as usize], byte);
            assert!(byte.is_ascii_digit() || byte.is_ascii_lowercase());
            valid_count += 1;
        }
    }
    assert_eq!(valid_count, 32);
}

#[test]
fn all_id_prefixes_are_unique_canonical_and_hyphen_terminated() {
    assert_eq!(ALL_ID_PREFIXES.len(), 21);
    for (i, &prefix) in ALL_ID_PREFIXES.iter().enumerate() {
        assert!(prefix.ends_with('-'), "prefix {prefix:?} must end with '-'");
        assert!(prefix.len() >= 3, "prefix {prefix:?} is too short");
        for &other in &ALL_ID_PREFIXES[i + 1..] {
            assert_ne!(prefix, other, "duplicate prefix {prefix:?}");
        }
    }
    assert_eq!(CRED_PREFIX_API_KEY, "rvk_");
    assert_eq!(CRED_PREFIX_SERVICE_TOKEN, "rvst_");
    assert_eq!(CRED_PREFIX_ROUTER_TOKEN, "rvrt_");
}

#[test]
fn roundtrip_values_across_all_21_prefixes() {
    let values = [
        0u128,
        1u128,
        400u128,
        u128::from(u64::MAX),
        u128::from(u64::MAX) + 1,
        0x0000_000f_fedc_ba98_7654_3210_fedc_ba98u128,
        OPAQUE_ID_MASK,
    ];
    let byte_samples: [[u8; 16]; 3] = [
        [0u8; 16],
        [0xffu8; 16],
        [
            0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22,
            0x33, 0x44,
        ],
    ];

    for &prefix in ALL_ID_PREFIXES {
        for &val in &values {
            let formatted = format_opaque_id(prefix, val);
            assert_eq!(formatted.len(), prefix.len() + OPAQUE_ID_BODY_LEN);
            assert!(formatted.starts_with(prefix));
            assert_eq!(parse_opaque_id(prefix, &formatted), Ok(val));
            assert_eq!(validate_opaque_id(prefix, &formatted), Ok(()));
        }

        for u64_val in [0u64, 1, 42, u64::MAX] {
            let formatted = format_opaque_id_u64(prefix, u64_val);
            assert_eq!(parse_opaque_id_u64(prefix, &formatted), Ok(u64_val));
        }

        for bytes in &byte_samples {
            let formatted = format_opaque_id_from_bytes(prefix, bytes);
            let expected = u128::from_be_bytes(*bytes) & OPAQUE_ID_MASK;
            assert_eq!(parse_opaque_id(prefix, &formatted), Ok(expected));
        }
    }
}

#[test]
fn crockford_20_vectors_masking_and_ordering() {
    assert_eq!(&encode_crockford_20(0), b"00000000000000000000");
    assert_eq!(&encode_crockford_20(1), b"00000000000000000001");
    assert_eq!(
        &encode_crockford_20(OPAQUE_ID_MASK),
        b"zzzzzzzzzzzzzzzzzzzz"
    );
    // Bits above 100 are masked off.
    assert_eq!(
        encode_crockford_20(u128::MAX),
        encode_crockford_20(OPAQUE_ID_MASK)
    );
    assert_eq!(encode_crockford_20(1u128 << 100), encode_crockford_20(0));

    // Lexicographic order matches numeric order.
    let ordered = [0u128, 1, 31, 32, u128::from(u64::MAX), OPAQUE_ID_MASK];
    for pair in ordered.windows(2) {
        let a = format_opaque_id(ID_PREFIX_JOB, pair[0]);
        let b = format_opaque_id(ID_PREFIX_JOB, pair[1]);
        assert!(a < b, "{a} should sort before {b}");
    }
}

#[test]
fn const_codec_helpers_evaluate_at_compile_time() {
    const ENCODED: [u8; OPAQUE_ID_BODY_LEN] = encode_crockford_20(400);
    const DECODED: Result<u128, IdError> = decode_crockford_20("000000000000000000cg");
    assert_eq!(&ENCODED, b"000000000000000000cg");
    assert_eq!(DECODED, Ok(400));
}

#[test]
fn wrong_kind_detection_including_overlapping_prefixes() {
    let wf_id = format_opaque_id_u64(ID_PREFIX_WF, 7);
    let wf_run_id = format_opaque_id_u64(ID_PREFIX_WF_RUN, 7);
    let build_id = format_opaque_id_u64(ID_PREFIX_BUILD, 9);
    let build_ctx_id = format_opaque_id_u64(ID_PREFIX_BUILD_CTX, 9);
    let job_id = format_opaque_id_u64(ID_PREFIX_JOB, 1);
    let snap_id = format_opaque_id_u64(ID_PREFIX_SNAP, 2);

    assert_eq!(
        parse_opaque_id(ID_PREFIX_WF, &wf_run_id),
        Err(IdError::WrongKind {
            expected: ID_PREFIX_WF,
            found: ID_PREFIX_WF_RUN,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_WF_RUN, &wf_id),
        Err(IdError::WrongKind {
            expected: ID_PREFIX_WF_RUN,
            found: ID_PREFIX_WF,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_BUILD, &build_ctx_id),
        Err(IdError::WrongKind {
            expected: ID_PREFIX_BUILD,
            found: ID_PREFIX_BUILD_CTX,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_BUILD_CTX, &build_id),
        Err(IdError::WrongKind {
            expected: ID_PREFIX_BUILD_CTX,
            found: ID_PREFIX_BUILD,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, &snap_id),
        Err(IdError::WrongKind {
            expected: ID_PREFIX_JOB,
            found: ID_PREFIX_SNAP,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_SNAP, &job_id),
        Err(IdError::WrongKind {
            expected: ID_PREFIX_SNAP,
            found: ID_PREFIX_JOB,
        })
    );
}

#[test]
fn rejects_missing_prefix_and_bad_lengths() {
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, ""),
        Err(IdError::MissingPrefix {
            expected: ID_PREFIX_JOB,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, "unknown-00000000000000000000"),
        Err(IdError::MissingPrefix {
            expected: ID_PREFIX_JOB,
        })
    );
    assert_eq!(
        decode_crockford_20("0000000000000000000"),
        Err(IdError::Length {
            expected: 20,
            found: 19,
        })
    );
    assert_eq!(
        decode_crockford_20("000000000000000000000"),
        Err(IdError::Length {
            expected: 20,
            found: 21,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, "job-0000000000000000000"),
        Err(IdError::Length {
            expected: 24,
            found: 23,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, "job-000000000000000000000"),
        Err(IdError::Length {
            expected: 24,
            found: 25,
        })
    );
}

#[test]
fn rejects_uppercase_excluded_letters_whitespace_and_non_ascii() {
    // Uppercase
    assert_eq!(
        decode_crockford_20("A0000000000000000000"),
        Err(IdError::Character { index: 0 })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, "job-0000000000000000000Z"),
        Err(IdError::Character { index: 23 })
    );

    // Excluded Crockford letters: i, l, o, u
    for ch in ['i', 'l', 'o', 'u'] {
        let mut body = "0000000000000000000".to_owned();
        body.push(ch);
        assert_eq!(
            decode_crockford_20(&body),
            Err(IdError::Character { index: 19 })
        );
    }

    // Whitespace
    assert_eq!(
        decode_crockford_20(" 0000000000000000000"),
        Err(IdError::Character { index: 0 })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, " job-00000000000000000000"),
        Err(IdError::MissingPrefix {
            expected: ID_PREFIX_JOB,
        })
    );
    assert_eq!(
        parse_opaque_id(ID_PREFIX_JOB, "job-00000000000000000000\n"),
        Err(IdError::Length {
            expected: 24,
            found: 25,
        })
    );

    // Non-ASCII (2-byte UTF-8 char padded to 20 bytes total)
    let non_ascii = "000000000000000000é";
    assert_eq!(non_ascii.len(), 20);
    assert_eq!(
        decode_crockford_20(non_ascii),
        Err(IdError::Character { index: 18 })
    );
}

#[test]
fn parse_opaque_id_u64_rejects_overflow() {
    let max_u64_id = format_opaque_id(ID_PREFIX_JOB, u128::from(u64::MAX));
    assert_eq!(
        parse_opaque_id_u64(ID_PREFIX_JOB, &max_u64_id),
        Ok(u64::MAX)
    );

    let overflow_id = format_opaque_id(ID_PREFIX_JOB, u128::from(u64::MAX) + 1);
    assert_eq!(
        parse_opaque_id_u64(ID_PREFIX_JOB, &overflow_id),
        Err(IdError::Overflow)
    );

    let max_100_id = format_opaque_id(ID_PREFIX_JOB, OPAQUE_ID_MASK);
    assert_eq!(
        parse_opaque_id_u64(ID_PREFIX_JOB, &max_100_id),
        Err(IdError::Overflow)
    );
}

#[test]
fn validate_idempotency_key_boundaries_and_character_classes() {
    // Empty
    assert_eq!(
        validate_idempotency_key(""),
        Err(IdempotencyKeyError::Empty)
    );

    // Length 1 (visible ASCII bounds)
    assert_eq!(validate_idempotency_key("!"), Ok("!"));
    assert_eq!(validate_idempotency_key("~"), Ok("~"));

    // Length 128 accepted, 129 rejected
    let len_128 = "a".repeat(MAX_IDEMPOTENCY_KEY_LEN);
    assert_eq!(validate_idempotency_key(&len_128), Ok(len_128.as_str()));
    let len_129 = "a".repeat(MAX_IDEMPOTENCY_KEY_LEN + 1);
    assert_eq!(
        validate_idempotency_key(&len_129),
        Err(IdempotencyKeyError::TooLong {
            len: 129,
            max: MAX_IDEMPOTENCY_KEY_LEN,
        })
    );

    // UUID and 32-hex accepted
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    assert_eq!(validate_idempotency_key(uuid), Ok(uuid));
    let hex32 = "0123456789abcdef0123456789abcdef";
    assert_eq!(validate_idempotency_key(hex32), Ok(hex32));

    // Whitespace, control characters, DEL (0x7f), and UTF-8 rejected
    for (input, expected_index) in [
        ("abc def", 3),
        ("abc\rdef", 3),
        ("abc\ndef", 3),
        ("abc\tdef", 3),
        ("abc\x00def", 3),
        ("abc\x7fdef", 3),
        ("abcédef", 3),
    ] {
        assert_eq!(
            validate_idempotency_key(input),
            Err(IdempotencyKeyError::InvalidByte {
                index: expected_index,
            }),
            "input {input:?} should fail at byte {expected_index}"
        );
    }
}

#[test]
fn error_display_never_echoes_untrusted_input() {
    let secret_marker = "SECRET_USER_PAYLOAD_12345";
    let id_err = parse_opaque_id(ID_PREFIX_JOB, secret_marker).unwrap_err();
    assert!(!id_err.to_string().contains(secret_marker));

    let key_input = format!("{secret_marker}\n");
    let key_err = validate_idempotency_key(&key_input).unwrap_err();
    assert!(!key_err.to_string().contains(secret_marker));
}
