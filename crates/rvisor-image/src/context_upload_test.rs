use super::*;

#[test]
fn the_hybrid_layout_leaves_a_file_too_long_for_one_extent_to_the_chunker() {
    let big = || {
        BTreeMap::from([(
            "big".to_string(),
            PreparedEntry {
                mode: 0o644,
                mtime_sec: 0,
                kind: PreparedKind::File(FileContent::DataBlob {
                    size: u64::from(u32::MAX) + 1,
                    blob_id: hash_data(b""),
                }),
            },
        )])
    };
    let store = rvisor_blob::MemoryStore::new();
    let opts = IngestOptions::default();

    let mut entries = big();
    ContextLayout::HybridDirectory
        .prepare(&store, &mut entries, &opts, None)
        .unwrap();
    assert!(matches!(
        entries["big"].kind,
        PreparedKind::File(FileContent::DataBlob { .. })
    ));
    assert!(
        ContextLayout::Direct
            .prepare(&store, &mut big(), &opts, None)
            .is_err()
    );
}

#[test]
fn strict_pax_timestamp_edge_cases() {
    assert_eq!(parse_pax_timestamp_strict("0"), Some((0, 0)));
    assert_eq!(parse_pax_timestamp_strict("-0"), Some((0, 0)));
    assert_eq!(parse_pax_timestamp_strict("-0.0"), Some((0, 0)));
    assert_eq!(parse_pax_timestamp_strict("-0.25"), Some((-1, 750_000_000)));
    assert_eq!(
        parse_pax_timestamp_strict("-10.25"),
        Some((-11, 750_000_000))
    );
    assert_eq!(parse_pax_timestamp_strict("-10.000"), Some((-10, 0)));
    assert_eq!(
        parse_pax_timestamp_strict("-10.0000000001"),
        Some((-11, 999_999_999))
    );
    assert_eq!(
        parse_pax_timestamp_strict("-9223372036854775808"),
        Some((i64::MIN, 0))
    );
    assert_eq!(
        parse_pax_timestamp_strict("-9223372036854775808.000"),
        Some((i64::MIN, 0))
    );
    assert_eq!(
        parse_pax_timestamp_strict("-9223372036854775807.5"),
        Some((i64::MIN, 500_000_000))
    );
    assert_eq!(
        parse_pax_timestamp_strict("9223372036854775807"),
        Some((i64::MAX, 0))
    );
    assert_eq!(
        parse_pax_timestamp_strict("+1700000042.987654321"),
        Some((1_700_000_042, 987_654_321))
    );

    for bad in [
        "",
        " 10",
        "10 ",
        "not-a-timestamp",
        "10.",
        ".5",
        "--1",
        "-+1",
        "10.1.2",
        "9223372036854775808",
        "-9223372036854775808.1",
        "-9223372036854775809",
    ] {
        assert_eq!(
            parse_pax_timestamp_strict(bad),
            None,
            "expected None for {bad:?}"
        );
    }
}

#[test]
fn file_content_in_memory_clone_shares_allocation() {
    let content = FileContent::InMemory(Arc::new(vec![0x5a; 4096]));
    let cloned = content.clone();
    match (&content, &cloned) {
        (FileContent::InMemory(a), FileContent::InMemory(b)) => {
            assert!(Arc::ptr_eq(a, b));
        }
        _ => panic!("expected InMemory"),
    }
}
