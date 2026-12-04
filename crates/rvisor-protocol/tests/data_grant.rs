#![forbid(unsafe_code)]

use rvisor_protocol::{
    Attempt, DATA_GRANT_DOMAIN, DATA_GRANT_ENTRY_WIRE_LEN, DATA_GRANT_EPHEMERAL_KINDS_MASK,
    DATA_GRANT_FIXED_HEADER_LEN, DATA_GRANT_HOLDER_SCHEME, DATA_GRANT_KIND_RANGE, DATA_GRANT_MAGIC,
    DATA_GRANT_OP_DELETE, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DATA_GRANT_OPS_MASK,
    DATA_GRANT_SIGNATURE_LEN, DATA_GRANT_VERSION, DataGrant, DataGrantEntry, JobId,
    MAX_DATA_GRANT_AUDIENCE_LEN, MAX_DATA_GRANT_ENTRIES, MAX_DATA_GRANT_HOLDER_LEN,
    MAX_DATA_GRANT_LEN, MAX_DATA_GRANT_NAMESPACE_LEN, MAX_DATA_GRANT_SIGNED_LEN,
    MAX_DATA_OBJECT_KIND, MIN_DATA_OBJECT_KIND, PlacementEpoch, WireError,
    is_valid_data_object_kind,
};

fn sample_grant() -> DataGrant {
    DataGrant {
        kid: 0x0403_0201,
        job_id: JobId::new(0x0201, 0x0807_0605_0403_0201),
        incarnation: 0x1122_3344_5566_7788,
        attempt: Attempt(3),
        epoch: PlacementEpoch(7),
        worker_id: 42,
        not_after_unix_ms: 1_760_000_000_000, // 0x0000_0199_C82C_C000
        ephemeral_kinds: (1 << 1) | (1 << 3) | (1 << 8), // Ring, Dict, Future = 0x010A
        audience: "rvisor.prod/data".into(),
        namespace: "tenant-42".into(),
        holder: "spiffe://rvisor.prod/region/r1/worker/w-42".into(),
        entries: vec![
            DataGrantEntry::new(10, 1, DATA_GRANT_OP_READ),
            DataGrantEntry::new(10, 3, DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE),
            DataGrantEntry::new(256, 8, DATA_GRANT_OP_WRITE | DATA_GRANT_OP_DELETE),
        ],
    }
}

fn with_dummy_sig(signed: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(signed.len() + DATA_GRANT_SIGNATURE_LEN);
    out.extend_from_slice(signed);
    out.extend_from_slice(&[0xA5; DATA_GRANT_SIGNATURE_LEN]);
    out
}

#[test]
fn golden_signed_bytes_and_roundtrip() {
    let grant = sample_grant();
    let signed = grant.encode_signed_bytes().expect("encode sample grant");

    #[rustfmt::skip]
    let expected: &[u8] = &[
        // 0..4: magic "RVDG"
        b'R', b'V', b'D', b'G',
        // 4..6: version = 2 (u16 LE)
        0x02, 0x00,
        // 6..10: kid = 0x0403_0201 (u32 LE)
        0x01, 0x02, 0x03, 0x04,
        // 10..20: job_id = (shard 0x0201, sequence 0x0807_0605_0403_0201) LE
        0x01, 0x02, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08,
        // 20..28: incarnation = 0x1122_3344_5566_7788 (u64 LE)
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
        // 28..32: attempt = 3 (u32 LE)
        0x03, 0x00, 0x00, 0x00,
        // 32..40: epoch = 7 (u64 LE)
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 40..48: worker_id = 42 (u64 LE)
        0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 48..56: not_after_unix_ms = 1_760_000_000_000 = 0x0000_0199_C82C_C000 (u64 LE)
        0x00, 0xc0, 0x2c, 0xc8, 0x99, 0x01, 0x00, 0x00,
        // 56..58: ephemeral_kinds = 0x010A (u16 LE)
        0x0a, 0x01,
        // 58..75: audience = len 16 + "rvisor.prod/data"
        16,
        b'r', b'v', b'i', b's', b'o', b'r', b'.', b'p', b'r', b'o', b'd', b'/', b'd', b'a', b't', b'a',
        // 75..85: namespace = len 9 + "tenant-42"
        9,
        b't', b'e', b'n', b'a', b'n', b't', b'-', b'4', b'2',
        // 85..128: holder = len 42 + "spiffe://rvisor.prod/region/r1/worker/w-42"
        42,
        b's', b'p', b'i', b'f', b'f', b'e', b':', b'/', b'/', b'r', b'v', b'i', b's', b'o',
        b'r', b'.', b'p', b'r', b'o', b'd', b'/', b'r', b'e', b'g', b'i', b'o', b'n', b'/',
        b'r', b'1', b'/', b'w', b'o', b'r', b'k', b'e', b'r', b'/', b'w', b'-', b'4', b'2',
        // 128: entry_count = 3
        3,
        // 129..139: entry 0 = (object_id 10, kind 1 Ring, ops 0x01 BIT0)
        0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01,
        // 139..149: entry 1 = (object_id 10, kind 3 Dict, ops 0x03 BIT0|BIT1)
        0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x03,
        // 149..159: entry 2 = (object_id 256, kind 8 Future, ops 0x06 BIT1|DELETE)
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x06,
    ];
    assert_eq!(expected.len(), 159);

    assert_eq!(DATA_GRANT_FIXED_HEADER_LEN, 58);
    assert_eq!(DATA_GRANT_DOMAIN, b"rvisor.data-grant.v1");
    assert_eq!(signed.as_slice(), expected);
    assert_eq!(DataGrant::decode_signed_bytes(&signed).unwrap(), grant);

    let full = with_dummy_sig(&signed);
    let (decoded, signed_slice, sig) = DataGrant::decode(&full).expect("decode full grant");
    assert_eq!(decoded, grant);
    assert_eq!(signed_slice, expected);
    assert_eq!(sig, &[0xA5; DATA_GRANT_SIGNATURE_LEN]);

    // Zero entries and zero ephemeral_kinds is valid.
    let mut empty = sample_grant();
    empty.ephemeral_kinds = 0;
    empty.entries.clear();
    let empty_signed = empty.encode_signed_bytes().unwrap();
    let empty_full = with_dummy_sig(&empty_signed);
    let (decoded_empty, _, _) = DataGrant::decode(&empty_full).unwrap();
    assert_eq!(decoded_empty, empty);
}

#[test]
fn length_constants_match_maximal_grant() {
    assert_eq!(DATA_GRANT_FIXED_HEADER_LEN, 58);
    assert_eq!(MAX_DATA_GRANT_SIGNED_LEN, 1340);
    assert_eq!(MAX_DATA_GRANT_LEN, 1404);
    assert_eq!(
        MAX_DATA_GRANT_LEN,
        DATA_GRANT_FIXED_HEADER_LEN
            + 1
            + MAX_DATA_GRANT_AUDIENCE_LEN
            + 1
            + MAX_DATA_GRANT_NAMESPACE_LEN
            + 1
            + MAX_DATA_GRANT_HOLDER_LEN
            + 1
            + MAX_DATA_GRANT_ENTRIES * DATA_GRANT_ENTRY_WIRE_LEN
            + DATA_GRANT_SIGNATURE_LEN
    );

    let mut max_grant = sample_grant();
    max_grant.ephemeral_kinds = DATA_GRANT_EPHEMERAL_KINDS_MASK;
    max_grant.audience = "a".repeat(MAX_DATA_GRANT_AUDIENCE_LEN);
    max_grant.namespace = "n".repeat(MAX_DATA_GRANT_NAMESPACE_LEN);
    max_grant.holder = format!(
        "{DATA_GRANT_HOLDER_SCHEME}{}",
        "h".repeat(MAX_DATA_GRANT_HOLDER_LEN - DATA_GRANT_HOLDER_SCHEME.len())
    );
    max_grant.entries = (1..=MAX_DATA_GRANT_ENTRIES as u64)
        .map(|id| {
            DataGrantEntry::new(
                id,
                MIN_DATA_OBJECT_KIND + ((id - 1) as u8 % MAX_DATA_OBJECT_KIND),
                DATA_GRANT_OPS_MASK,
            )
        })
        .collect();

    let signed = max_grant.encode_signed_bytes().expect("encode max grant");
    assert_eq!(signed.len(), MAX_DATA_GRANT_SIGNED_LEN);

    let full = with_dummy_sig(&signed);
    assert_eq!(full.len(), MAX_DATA_GRANT_LEN);
    let (decoded, signed_slice, _) = DataGrant::decode(&full).expect("decode max grant");
    assert_eq!(decoded, max_grant);
    assert_eq!(signed_slice.len(), MAX_DATA_GRANT_SIGNED_LEN);
}

#[test]
fn truncation_at_every_byte_and_trailing_bytes_refused() {
    let signed = sample_grant().encode_signed_bytes().unwrap();
    let full = with_dummy_sig(&signed);

    for len in 0..full.len() {
        let err = DataGrant::decode(&full[..len]).expect_err(&format!("len {len} must fail"));
        assert!(
            matches!(err, WireError::BufferTooShort { .. }),
            "len {len}: expected BufferTooShort, got {err:?}"
        );
    }

    for len in 0..signed.len() {
        let err = DataGrant::decode_signed_bytes(&signed[..len])
            .expect_err(&format!("signed len {len} must fail"));
        assert!(
            matches!(err, WireError::BufferTooShort { .. }),
            "signed len {len}: expected BufferTooShort, got {err:?}"
        );
    }

    for extra in [1usize, 2, 64] {
        let mut extended = full.clone();
        extended.extend(std::iter::repeat_n(0u8, extra));
        assert_eq!(
            DataGrant::decode(&extended),
            Err(WireError::TrailingBytes(extra))
        );

        let mut extended_signed = signed.clone();
        extended_signed.extend(std::iter::repeat_n(0u8, extra));
        assert_eq!(
            DataGrant::decode_signed_bytes(&extended_signed),
            Err(WireError::TrailingBytes(extra))
        );
    }
}

#[test]
fn decode_refuses_wrong_magic_and_unknown_version() {
    let full = with_dummy_sig(&sample_grant().encode_signed_bytes().unwrap());

    let mut bad_magic = full.clone();
    bad_magic[0..4].copy_from_slice(b"RVSP");
    assert_eq!(
        DataGrant::decode(&bad_magic),
        Err(WireError::InvalidMagic(*b"RVSP"))
    );
    assert_eq!(DATA_GRANT_MAGIC, *b"RVDG");

    for version in [0u16, 1, 3, u16::MAX] {
        assert_ne!(version, DATA_GRANT_VERSION);
        let mut bad_ver = full.clone();
        bad_ver[4..6].copy_from_slice(&version.to_le_bytes());
        assert_eq!(
            DataGrant::decode(&bad_ver),
            Err(WireError::UnsupportedVersion(version))
        );
    }

    // Even a short buffer with an unknown version refuses by version name.
    let mut short_v1 = Vec::from(*b"RVDG");
    short_v1.extend_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        DataGrant::decode(&short_v1),
        Err(WireError::UnsupportedVersion(1))
    );
}

#[test]
fn validate_and_decode_refuse_every_invalid_field_and_bound() {
    let base_signed = sample_grant().encode_signed_bytes().unwrap();
    let base_full = with_dummy_sig(&base_signed);

    // Zero incarnation (validate + decode).
    let mut g = sample_grant();
    g.incarnation = 0;
    assert_eq!(
        g.validate(),
        Err(WireError::InvalidField("data_grant.incarnation"))
    );
    assert_eq!(
        g.encode_signed_bytes(),
        Err(WireError::InvalidField("data_grant.incarnation"))
    );
    let mut raw = base_full.clone();
    raw[20..28].fill(0);
    assert_eq!(
        DataGrant::decode(&raw),
        Err(WireError::InvalidField("data_grant.incarnation"))
    );

    // Zero not_after_unix_ms (validate + decode).
    let mut g = sample_grant();
    g.not_after_unix_ms = 0;
    assert_eq!(
        g.validate(),
        Err(WireError::InvalidField("data_grant.not_after_unix_ms"))
    );
    let mut raw = base_full.clone();
    raw[48..56].fill(0);
    assert_eq!(
        DataGrant::decode(&raw),
        Err(WireError::InvalidField("data_grant.not_after_unix_ms"))
    );

    // ephemeral_kinds: bit 0 and bits above MAX_DATA_OBJECT_KIND refused.
    for bad_bit in [0u8, MAX_DATA_OBJECT_KIND + 1, 10, 15] {
        let bad_mask = 1u16 << bad_bit;
        let mut g = sample_grant();
        g.ephemeral_kinds |= bad_mask;
        assert_eq!(
            g.validate(),
            Err(WireError::NonZeroReserved("data_grant.ephemeral_kinds")),
            "bit {bad_bit}"
        );
        let mut raw = base_full.clone();
        raw[56..58].copy_from_slice(&g.ephemeral_kinds.to_le_bytes());
        assert_eq!(
            DataGrant::decode(&raw),
            Err(WireError::NonZeroReserved("data_grant.ephemeral_kinds")),
            "raw bit {bad_bit}"
        );
    }

    // Audience bounds: empty and > 128 bytes (validate + decode).
    for bad_aud in [String::new(), "x".repeat(MAX_DATA_GRANT_AUDIENCE_LEN + 1)] {
        let mut g = sample_grant();
        g.audience = bad_aud;
        assert_eq!(
            g.validate(),
            Err(WireError::InvalidField("data_grant.audience"))
        );
    }
    for bad_len in [0u8, (MAX_DATA_GRANT_AUDIENCE_LEN + 1) as u8, 255] {
        let mut raw = Vec::new();
        raw.extend_from_slice(&base_signed[..DATA_GRANT_FIXED_HEADER_LEN]);
        raw.push(bad_len);
        raw.extend(std::iter::repeat_n(b'a', bad_len as usize));
        raw.push(1);
        raw.push(b'n');
        raw.push(0);
        raw.extend_from_slice(&[0u8; DATA_GRANT_SIGNATURE_LEN]);
        assert_eq!(
            DataGrant::decode(&raw),
            Err(WireError::InvalidField("data_grant.audience")),
            "raw audience len {bad_len}"
        );
    }

    // Bad UTF-8 in audience.
    let mut bad_utf8_aud = base_full.clone();
    bad_utf8_aud[DATA_GRANT_FIXED_HEADER_LEN + 1] = 0xFF;
    assert_eq!(
        DataGrant::decode(&bad_utf8_aud),
        Err(WireError::InvalidField("data_grant.audience"))
    );

    // Namespace bounds: empty and > 255 bytes (validate) + empty on wire (decode).
    for bad_ns in [String::new(), "n".repeat(MAX_DATA_GRANT_NAMESPACE_LEN + 1)] {
        let mut g = sample_grant();
        g.namespace = bad_ns;
        assert_eq!(
            g.validate(),
            Err(WireError::InvalidField("data_grant.namespace"))
        );
    }
    let mut raw_empty_ns = Vec::new();
    raw_empty_ns.extend_from_slice(&base_signed[..DATA_GRANT_FIXED_HEADER_LEN]);
    raw_empty_ns.push(1);
    raw_empty_ns.push(b'a');
    raw_empty_ns.push(0); // namespace len = 0
    raw_empty_ns.push(0); // entry_count = 0
    raw_empty_ns.extend_from_slice(&[0u8; DATA_GRANT_SIGNATURE_LEN]);
    assert_eq!(
        DataGrant::decode(&raw_empty_ns),
        Err(WireError::InvalidField("data_grant.namespace"))
    );

    // Bad UTF-8 in namespace.
    let ns_first_byte = DATA_GRANT_FIXED_HEADER_LEN + 1 + sample_grant().audience.len() + 1;
    let mut bad_utf8_ns = base_full.clone();
    bad_utf8_ns[ns_first_byte] = 0xFE;
    assert_eq!(
        DataGrant::decode(&bad_utf8_ns),
        Err(WireError::InvalidField("data_grant.namespace"))
    );

    // Holder: 1..=255 bytes, a whole SPIFFE URI (validate + decode).
    let too_long = format!(
        "{DATA_GRANT_HOLDER_SCHEME}{}",
        "h".repeat(MAX_DATA_GRANT_HOLDER_LEN + 1 - DATA_GRANT_HOLDER_SCHEME.len())
    );
    assert_eq!(too_long.len(), MAX_DATA_GRANT_HOLDER_LEN + 1);
    for bad_holder in [
        String::new(),
        too_long,
        DATA_GRANT_HOLDER_SCHEME.to_owned(),
        "region/r1/worker/w-42".to_owned(),
        "/region/r1/worker/w-42".to_owned(),
        "SPIFFE://rvisor.prod/region/r1/worker/w-42".to_owned(),
        "42".to_owned(),
    ] {
        let mut g = sample_grant();
        g.holder = bad_holder.clone();
        assert_eq!(
            g.validate(),
            Err(WireError::InvalidField("data_grant.holder")),
            "{bad_holder:?}"
        );
        assert_eq!(
            g.encode_signed_bytes(),
            Err(WireError::InvalidField("data_grant.holder")),
            "{bad_holder:?}"
        );
    }
    let holder_len_at = ns_first_byte + sample_grant().namespace.len();
    assert_eq!(base_full[holder_len_at], 42);
    for bad in [
        &b""[..],
        b"region/r1/worker/w-42",
        b"spiffe://",
        b"spiffe:/x",
    ] {
        let mut raw = base_full[..holder_len_at].to_vec();
        raw.push(bad.len() as u8);
        raw.extend_from_slice(bad);
        raw.push(0); // entry_count = 0
        raw.extend_from_slice(&[0u8; DATA_GRANT_SIGNATURE_LEN]);
        assert_eq!(
            DataGrant::decode(&raw),
            Err(WireError::InvalidField("data_grant.holder")),
            "raw holder {:?}",
            String::from_utf8_lossy(bad)
        );
    }
    let mut bad_utf8_holder = base_full.clone();
    bad_utf8_holder[holder_len_at + 1 + DATA_GRANT_HOLDER_SCHEME.len()] = 0xFF;
    assert_eq!(
        DataGrant::decode(&bad_utf8_holder),
        Err(WireError::InvalidField("data_grant.holder"))
    );
    // The longest holder crosses the wire.
    let mut g = sample_grant();
    g.holder = format!(
        "{DATA_GRANT_HOLDER_SCHEME}{}",
        "h".repeat(MAX_DATA_GRANT_HOLDER_LEN - DATA_GRANT_HOLDER_SCHEME.len())
    );
    let longest = g.encode_signed_bytes().unwrap();
    assert_eq!(longest[holder_len_at], 255);
    assert_eq!(DataGrant::decode_signed_bytes(&longest).unwrap(), g);

    // Too many entries (> MAX_DATA_GRANT_ENTRIES) in validate + decode.
    let mut g = sample_grant();
    g.entries = (1..=(MAX_DATA_GRANT_ENTRIES + 1) as u64)
        .map(|id| DataGrantEntry::new(id, 1, DATA_GRANT_OP_READ))
        .collect();
    assert_eq!(
        g.validate(),
        Err(WireError::InvalidField("data_grant.entries"))
    );
    let mut raw_too_many = Vec::new();
    raw_too_many.extend_from_slice(&base_signed[..DATA_GRANT_FIXED_HEADER_LEN]);
    raw_too_many.push(1);
    raw_too_many.push(b'a');
    raw_too_many.push(1);
    raw_too_many.push(b'n');
    raw_too_many.push(10);
    raw_too_many.extend_from_slice(b"spiffe://w");
    raw_too_many.push((MAX_DATA_GRANT_ENTRIES + 1) as u8);
    for id in 1..=(MAX_DATA_GRANT_ENTRIES + 1) as u64 {
        raw_too_many.extend_from_slice(&id.to_le_bytes());
        raw_too_many.push(1);
        raw_too_many.push(DATA_GRANT_OP_READ);
    }
    raw_too_many.extend_from_slice(&[0u8; DATA_GRANT_SIGNATURE_LEN]);
    assert_eq!(
        DataGrant::decode(&raw_too_many),
        Err(WireError::InvalidField("data_grant.entries"))
    );
}

#[test]
fn validate_and_decode_refuse_non_canonical_entries() {
    let build_raw_with_entries = |entries: &[DataGrantEntry]| -> Vec<u8> {
        let mut g = sample_grant();
        g.entries.clear();
        let mut raw = g.encode_signed_bytes().unwrap();
        // Replace entry_count byte at end of signed prefix.
        *raw.last_mut().unwrap() = entries.len() as u8;
        for e in entries {
            raw.extend_from_slice(&e.object_id.to_le_bytes());
            raw.push(e.kind);
            raw.push(e.ops);
        }
        raw.extend_from_slice(&[0u8; DATA_GRANT_SIGNATURE_LEN]);
        raw
    };

    let cases: &[(&str, Vec<DataGrantEntry>, WireError)] = &[
        (
            "zero object_id",
            vec![DataGrantEntry::new(0, 1, DATA_GRANT_OP_READ)],
            WireError::InvalidField("data_grant.entry.object_id"),
        ),
        (
            "kind zero",
            vec![DataGrantEntry::new(1, 0, DATA_GRANT_OP_READ)],
            WireError::InvalidDiscriminant {
                field: "data_grant.entry.kind",
                value: 0,
            },
        ),
        (
            "kind above max",
            vec![DataGrantEntry::new(
                1,
                MAX_DATA_OBJECT_KIND + 1,
                DATA_GRANT_OP_READ,
            )],
            WireError::InvalidDiscriminant {
                field: "data_grant.entry.kind",
                value: (MAX_DATA_OBJECT_KIND + 1) as u64,
            },
        ),
        (
            "kind 255",
            vec![DataGrantEntry::new(1, 255, DATA_GRANT_OP_READ)],
            WireError::InvalidDiscriminant {
                field: "data_grant.entry.kind",
                value: 255,
            },
        ),
        (
            "zero ops",
            vec![DataGrantEntry::new(1, 1, 0)],
            WireError::InvalidField("data_grant.entry.ops"),
        ),
        (
            "unknown ops bit 3",
            vec![DataGrantEntry::new(1, 1, 1 << 3)],
            WireError::NonZeroReserved("data_grant.entry.ops"),
        ),
        (
            "known plus unknown ops bits",
            vec![DataGrantEntry::new(1, 1, DATA_GRANT_OP_READ | 0x80)],
            WireError::NonZeroReserved("data_grant.entry.ops"),
        ),
        (
            "unsorted by object_id",
            vec![
                DataGrantEntry::new(20, 1, DATA_GRANT_OP_READ),
                DataGrantEntry::new(10, 1, DATA_GRANT_OP_READ),
            ],
            WireError::InvalidField(
                "data_grant.entries must be strictly ascending by (object_id, kind)",
            ),
        ),
        (
            "unsorted by kind for same object_id",
            vec![
                DataGrantEntry::new(10, 4, DATA_GRANT_OP_READ),
                DataGrantEntry::new(10, 2, DATA_GRANT_OP_READ),
            ],
            WireError::InvalidField(
                "data_grant.entries must be strictly ascending by (object_id, kind)",
            ),
        ),
        (
            "duplicate (object_id, kind) with identical ops",
            vec![
                DataGrantEntry::new(10, 3, DATA_GRANT_OP_READ),
                DataGrantEntry::new(10, 3, DATA_GRANT_OP_READ),
            ],
            WireError::InvalidField(
                "data_grant.entries must be strictly ascending by (object_id, kind)",
            ),
        ),
        (
            "duplicate (object_id, kind) with different ops",
            vec![
                DataGrantEntry::new(10, 3, DATA_GRANT_OP_READ),
                DataGrantEntry::new(10, 3, DATA_GRANT_OP_WRITE),
            ],
            WireError::InvalidField(
                "data_grant.entries must be strictly ascending by (object_id, kind)",
            ),
        ),
    ];

    for (name, entries, expected_err) in cases {
        let mut g = sample_grant();
        g.entries = entries.clone();
        assert_eq!(
            g.validate().as_ref(),
            Err(expected_err),
            "validate case '{name}'"
        );
        let raw = build_raw_with_entries(entries);
        assert_eq!(
            DataGrant::decode(&raw).as_ref(),
            Err(expected_err),
            "decode case '{name}'"
        );
    }
}

#[test]
fn allows_and_allows_ephemeral_check_exact_entries_and_neighbours() {
    let grant = sample_grant();

    // Exact entries present in sample_grant:
    //   (10, 1 Ring, BIT0)
    //   (10, 3 Dict, BIT0 | BIT1)
    //   (256, 8 Future, BIT1 | DELETE)
    assert!(grant.allows(1, 10, DATA_GRANT_OP_READ));
    assert!(!grant.allows(1, 10, DATA_GRANT_OP_WRITE));
    assert!(!grant.allows(1, 10, DATA_GRANT_OP_DELETE));
    assert!(!grant.allows(1, 10, DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE));

    // Same id, other kinds (neighbours around kind 1 and 3).
    assert!(!grant.allows(2, 10, DATA_GRANT_OP_READ));
    assert!(!grant.allows(4, 10, DATA_GRANT_OP_READ));
    assert!(!grant.allows(8, 10, DATA_GRANT_OP_WRITE));

    // Same kind, neighbouring object ids.
    assert!(!grant.allows(1, 9, DATA_GRANT_OP_READ));
    assert!(!grant.allows(1, 11, DATA_GRANT_OP_READ));
    assert!(!grant.allows(3, 9, DATA_GRANT_OP_READ));
    assert!(!grant.allows(3, 11, DATA_GRANT_OP_READ));
    assert!(!grant.allows(8, 255, DATA_GRANT_OP_WRITE));
    assert!(!grant.allows(8, 257, DATA_GRANT_OP_WRITE));

    // Second and third entries with multiple bits.
    assert!(grant.allows(3, 10, DATA_GRANT_OP_READ));
    assert!(grant.allows(3, 10, DATA_GRANT_OP_WRITE));
    assert!(grant.allows(3, 10, DATA_GRANT_OP_READ | DATA_GRANT_OP_WRITE));
    assert!(!grant.allows(3, 10, DATA_GRANT_OP_DELETE));

    assert!(!grant.allows(8, 256, DATA_GRANT_OP_READ));
    assert!(grant.allows(8, 256, DATA_GRANT_OP_WRITE));
    assert!(grant.allows(8, 256, DATA_GRANT_OP_DELETE));
    assert!(grant.allows(8, 256, DATA_GRANT_OP_WRITE | DATA_GRANT_OP_DELETE));

    // Invalid inputs always return false.
    assert!(!grant.allows(0, 10, DATA_GRANT_OP_READ));
    assert!(!grant.allows(9, 10, DATA_GRANT_OP_READ));
    assert!(!grant.allows(1, 0, DATA_GRANT_OP_READ));
    assert!(!grant.allows(1, 10, 0));
    assert!(!grant.allows(1, 10, 1 << 3));
    assert!(!grant.allows(1, 10, DATA_GRANT_OP_READ | (1 << 3)));

    // Ephemeral kinds: bits 1, 3, 8 set.
    for kind in 0u8..=u8::MAX {
        let expected = matches!(kind, 1 | 3 | 8);
        assert_eq!(
            grant.allows_ephemeral(kind),
            expected,
            "allows_ephemeral({kind})"
        );
        assert_eq!(
            is_valid_data_object_kind(kind),
            DATA_GRANT_KIND_RANGE.contains(&kind),
            "is_valid_data_object_kind({kind})"
        );
    }
}
