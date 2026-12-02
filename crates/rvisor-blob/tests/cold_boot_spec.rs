#![forbid(unsafe_code)]

//! `ColdBootSpec`: the one payload layout, round trips, refused versions, strict validation,
//! boundary sizes, and truncation safety.

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, COLD_BOOT_SPEC_VERSION, ColdBootOptions, ColdBootSpec,
    ENVELOPE_MAGIC, ENVELOPE_VERSION, IndexEnvelope, IndexKind, MAX_SPEC_NET_POLICY_BYTES,
    MAX_SPEC_PATH_BYTES, MAX_SPEC_USER_BYTES, MAX_SPEC_VOLUME_MOUNTS, MemoryStore, VolumeMountSpec,
    hash_data, hash_index,
};

fn base_spec(tty: bool) -> ColdBootSpec {
    ColdBootSpec {
        image: hash_data(b"image"),
        argv: vec!["/bin/sh".into(), "-c".into(), "id".into()],
        env: vec!["PATH=/usr/bin".into(), "TERM=xterm".into()],
        tty,
        options: ColdBootOptions::default(),
    }
}

fn with(spec: &ColdBootSpec, options: &ColdBootOptions) -> ColdBootSpec {
    ColdBootSpec {
        options: options.clone(),
        ..spec.clone()
    }
}

fn full_options() -> ColdBootOptions {
    ColdBootOptions {
        cwd: Some("/workspace/app".into()),
        user: Some("1000:1000".into()),
        export_root: true,
        ready_from_guest: true,
        net_policy: Some(vec![0x01, 0x00, 0xff, 0xfe, 0x42]),
        volume_mounts: vec![
            VolumeMountSpec {
                volume_id: 99,
                path: "/mnt/z-second".into(),
                read_only: true,
            },
            VolumeMountSpec {
                volume_id: 7,
                path: "/mnt/a-first".into(),
                read_only: false,
            },
        ],
    }
}

fn string_list(out: &mut Vec<u8>, items: &[&str]) {
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items {
        out.extend_from_slice(&(item.len() as u32).to_le_bytes());
        out.extend_from_slice(item.as_bytes());
    }
}

/// Build a raw `IndexEnvelope` from explicit `flags` and `(tag, body)` sections.
fn raw_envelope(flags: u32, sections: &[(u16, &[u8])]) -> IndexEnvelope {
    let mut payload = Vec::new();
    payload.extend_from_slice(&COLD_BOOT_SPEC_VERSION.to_le_bytes());
    payload.extend_from_slice(&0u32.to_le_bytes());
    string_list(&mut payload, &["/bin/sh"]);
    string_list(&mut payload, &[]);
    payload.extend_from_slice(&flags.to_le_bytes());
    payload.extend_from_slice(&(sections.len() as u16).to_le_bytes());
    for &(tag, body) in sections {
        payload.extend_from_slice(&tag.to_le_bytes());
        payload.extend_from_slice(&(body.len() as u32).to_le_bytes());
        payload.extend_from_slice(body);
    }
    IndexEnvelope::new(IndexKind::Spec, vec![hash_data(b"image")], payload)
}

fn raw_mounts_body(mounts: &[(u64, u32, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(mounts.len() as u16).to_le_bytes());
    for &(volume_id, flags, path) in mounts {
        body.extend_from_slice(&volume_id.to_le_bytes());
        body.extend_from_slice(&flags.to_le_bytes());
        body.extend_from_slice(&(path.len() as u16).to_le_bytes());
        body.extend_from_slice(path);
    }
    body
}

#[test]
fn plain_and_tty_specs_have_the_documented_bytes() {
    for (tty, flags) in [(false, 0u32), (true, 1)] {
        let spec = base_spec(tty);
        assert!(spec.options.is_default());
        assert!(spec.options.set_names().is_empty());

        let mut expected = Vec::new();
        expected.extend_from_slice(&ENVELOPE_MAGIC);
        expected.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
        expected.extend_from_slice(&(IndexKind::Spec as u16).to_le_bytes());
        expected.extend_from_slice(&1u32.to_le_bytes());
        expected.extend_from_slice(&0u32.to_le_bytes());
        expected.extend_from_slice(&hash_data(b"image").to_bytes());
        expected.extend_from_slice(&3u16.to_le_bytes());
        expected.extend_from_slice(&0u32.to_le_bytes());
        string_list(&mut expected, &["/bin/sh", "-c", "id"]);
        string_list(&mut expected, &["PATH=/usr/bin", "TERM=xterm"]);
        expected.extend_from_slice(&flags.to_le_bytes());
        expected.extend_from_slice(&0u16.to_le_bytes());

        assert_eq!(spec.encode().unwrap(), expected);
        assert_eq!(ColdBootSpec::decode(&expected).unwrap(), spec);

        let (kind, refs) = IndexEnvelope::parse_refs(&expected).unwrap();
        assert_eq!(kind, IndexKind::Spec);
        assert_eq!(refs, vec![spec.image]);
    }
}

#[test]
fn round_trip_each_option_alone_and_all_together() {
    let cases: Vec<(&str, ColdBootOptions)> = vec![
        (
            "cwd",
            ColdBootOptions {
                cwd: Some("/app".into()),
                ..Default::default()
            },
        ),
        (
            "user",
            ColdBootOptions {
                user: Some("nobody:nogroup".into()),
                ..Default::default()
            },
        ),
        (
            "export_root",
            ColdBootOptions {
                export_root: true,
                ..Default::default()
            },
        ),
        (
            "ready_from_guest",
            ColdBootOptions {
                ready_from_guest: true,
                ..Default::default()
            },
        ),
        (
            "net_policy",
            ColdBootOptions {
                net_policy: Some(vec![0x00, 0xde, 0xad, 0xbe, 0xef]),
                ..Default::default()
            },
        ),
        (
            "volume_mounts",
            ColdBootOptions {
                volume_mounts: vec![
                    VolumeMountSpec {
                        volume_id: 42,
                        path: "/data/b".into(),
                        read_only: false,
                    },
                    VolumeMountSpec {
                        volume_id: 1,
                        path: "/data/a".into(),
                        read_only: true,
                    },
                ],
                ..Default::default()
            },
        ),
        ("all", full_options()),
    ];

    for (name, opts) in &cases {
        assert!(!opts.is_default(), "case {name}");
        if *name != "all" {
            assert_eq!(opts.set_names(), vec![*name]);
        }
        for tty in [false, true] {
            let spec = with(&base_spec(tty), opts);
            let encoded = spec.encode().unwrap();
            let (kind, refs) = IndexEnvelope::parse_refs(&encoded).unwrap();
            assert_eq!(kind, IndexKind::Spec);
            assert_eq!(refs, vec![spec.image]);

            let decoded = ColdBootSpec::decode(&encoded).unwrap();
            assert_eq!(decoded, spec, "case {name} tty={tty}");
            assert_eq!(decoded.encode().unwrap(), encoded, "case {name} tty={tty}");
        }
    }
    assert_eq!(
        full_options().set_names(),
        vec![
            "cwd",
            "user",
            "export_root",
            "ready_from_guest",
            "net_policy",
            "volume_mounts"
        ]
    );
}

#[test]
fn flag_bits_have_one_canonical_encoding() {
    let mut seen = std::collections::BTreeSet::new();
    for tty in [false, true] {
        for export_root in [false, true] {
            for ready_from_guest in [false, true] {
                let flags = u32::from(tty)
                    | (u32::from(export_root) << 1)
                    | (u32::from(ready_from_guest) << 2);
                let spec = ColdBootSpec {
                    image: hash_data(b"image"),
                    argv: vec!["/bin/sh".into()],
                    env: vec![],
                    tty,
                    options: ColdBootOptions {
                        export_root,
                        ready_from_guest,
                        ..Default::default()
                    },
                };
                let expected = raw_envelope(flags, &[]).encode().unwrap();
                let encoded = spec.encode().unwrap();
                assert_eq!(encoded, expected, "flags={flags:#x}");
                assert_eq!(ColdBootSpec::decode(&encoded).unwrap(), spec);
                assert!(
                    seen.insert(encoded),
                    "duplicate encoding for flags={flags:#x}"
                );
            }
        }
    }
    assert_eq!(seen.len(), 8);
}

#[test]
fn encode_rejects_invalid_options() {
    let spec = base_spec(false);
    let too_long_path = format!("/{}", "a".repeat(MAX_SPEC_PATH_BYTES));
    let too_long_user = "u".repeat(MAX_SPEC_USER_BYTES + 1);
    let too_many_mounts: Vec<VolumeMountSpec> = (0..=MAX_SPEC_VOLUME_MOUNTS)
        .map(|i| VolumeMountSpec {
            volume_id: i as u64,
            path: format!("/mnt/v{i}"),
            read_only: false,
        })
        .collect();

    let bad_cases: Vec<(&str, ColdBootOptions)> = vec![
        (
            "empty cwd",
            ColdBootOptions {
                cwd: Some(String::new()),
                ..Default::default()
            },
        ),
        (
            "relative cwd",
            ColdBootOptions {
                cwd: Some("app/work".into()),
                ..Default::default()
            },
        ),
        (
            "nul cwd",
            ColdBootOptions {
                cwd: Some("/app\0bad".into()),
                ..Default::default()
            },
        ),
        (
            "oversize cwd",
            ColdBootOptions {
                cwd: Some(too_long_path.clone()),
                ..Default::default()
            },
        ),
        (
            "empty user",
            ColdBootOptions {
                user: Some(String::new()),
                ..Default::default()
            },
        ),
        (
            "nul user",
            ColdBootOptions {
                user: Some("root\0".into()),
                ..Default::default()
            },
        ),
        (
            "oversize user",
            ColdBootOptions {
                user: Some(too_long_user),
                ..Default::default()
            },
        ),
        (
            "empty net_policy",
            ColdBootOptions {
                net_policy: Some(Vec::new()),
                ..Default::default()
            },
        ),
        (
            "oversize net_policy",
            ColdBootOptions {
                net_policy: Some(vec![0xab; MAX_SPEC_NET_POLICY_BYTES + 1]),
                ..Default::default()
            },
        ),
        (
            "17 mounts",
            ColdBootOptions {
                volume_mounts: too_many_mounts,
                ..Default::default()
            },
        ),
        (
            "duplicate mount path",
            ColdBootOptions {
                volume_mounts: vec![
                    VolumeMountSpec {
                        volume_id: 1,
                        path: "/data".into(),
                        read_only: false,
                    },
                    VolumeMountSpec {
                        volume_id: 2,
                        path: "/data".into(),
                        read_only: true,
                    },
                ],
                ..Default::default()
            },
        ),
        (
            "relative mount path",
            ColdBootOptions {
                volume_mounts: vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "data".into(),
                    read_only: false,
                }],
                ..Default::default()
            },
        ),
        (
            "empty mount path",
            ColdBootOptions {
                volume_mounts: vec![VolumeMountSpec {
                    volume_id: 1,
                    path: String::new(),
                    read_only: false,
                }],
                ..Default::default()
            },
        ),
        (
            "nul mount path",
            ColdBootOptions {
                volume_mounts: vec![VolumeMountSpec {
                    volume_id: 1,
                    path: "/data\0x".into(),
                    read_only: false,
                }],
                ..Default::default()
            },
        ),
        (
            "oversize mount path",
            ColdBootOptions {
                volume_mounts: vec![VolumeMountSpec {
                    volume_id: 1,
                    path: too_long_path,
                    read_only: false,
                }],
                ..Default::default()
            },
        ),
    ];

    for (name, opts) in &bad_cases {
        assert!(
            matches!(
                with(&spec, opts).to_envelope(),
                Err(BlobError::InvalidFormat(_))
            ),
            "encode should reject {name}"
        );
    }
}

#[test]
fn decode_rejects_malformed_wire_payloads() {
    // Unknown section tags (0 and 5).
    for tag in [0u16, 5, 99] {
        let env = raw_envelope(0, &[(tag, b"/ok")]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::InvalidFormat(_))
            ),
            "unknown tag {tag}"
        );
    }

    // Duplicate tag.
    let dup = raw_envelope(0, &[(1, b"/a"), (1, b"/b")]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&dup),
        Err(BlobError::InvalidFormat(_))
    ));

    // Descending tags.
    let desc = raw_envelope(0, &[(2, b"root"), (1, b"/a")]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&desc),
        Err(BlobError::InvalidFormat(_))
    ));

    // Zero-length section body for each tag.
    for tag in 1u16..=4 {
        let env = raw_envelope(0, &[(tag, b"")]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::InvalidFormat(_))
            ),
            "zero-length tag {tag}"
        );
    }

    // volume_mounts section present with count = 0.
    let empty_mounts = raw_envelope(0, &[(4, &0u16.to_le_bytes())]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&empty_mounts),
        Err(BlobError::InvalidFormat(_))
    ));

    // Unknown spec flag bits (bit 3 and above).
    for bad_flags in [1u32 << 3, 0x8000_0000, (1 << 3) | (1 << 2) | (1 << 1)] {
        let env = raw_envelope(bad_flags, &[(1, b"/app")]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::InvalidFormat(_))
            ),
            "bad spec flags {bad_flags:#x}"
        );
    }

    // Unknown mount flag bits.
    for bad_mflags in [1u32 << 1, 0x8000_0001] {
        let body = raw_mounts_body(&[(1, bad_mflags, b"/mnt")]);
        let env = raw_envelope(0, &[(4, &body)]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::InvalidFormat(_))
            ),
            "bad mount flags {bad_mflags:#x}"
        );
    }

    // Payload ending before `flags`, and before `section_count`.
    let no_sections = raw_envelope(0, &[]);
    for cut in [6, 2] {
        let mut short = no_sections.clone();
        short.payload.truncate(short.payload.len() - cut);
        assert!(matches!(
            ColdBootSpec::from_envelope(&short),
            Err(BlobError::BufferTooShort { .. })
        ));
    }

    // Trailing bytes after last section and after flag-only payloads.
    for mut env in [
        raw_envelope(0, &[(1, b"/app")]),
        raw_envelope(1 << 1, &[]),
        raw_envelope(1 << 2, &[]),
    ] {
        env.payload.push(0);
        assert!(matches!(
            ColdBootSpec::from_envelope(&env),
            Err(BlobError::InvalidFormat(_))
        ));
    }

    // Section length running past the payload (including u32::MAX).
    for bad_len in [10u32, u32::MAX] {
        let mut env = raw_envelope(0, &[(1, b"/a")]);
        let len_at = env.payload.len() - 6;
        env.payload[len_at..len_at + 4].copy_from_slice(&bad_len.to_le_bytes());
        assert!(
            ColdBootSpec::from_envelope(&env).is_err(),
            "section len past end ({bad_len})"
        );
    }

    // Relative cwd on wire.
    let rel_cwd = raw_envelope(0, &[(1, b"relative")]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&rel_cwd),
        Err(BlobError::InvalidFormat(_))
    ));

    // NUL in cwd and user on wire.
    let nul_cwd = raw_envelope(0, &[(1, b"/a\0b")]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&nul_cwd),
        Err(BlobError::InvalidFormat(_))
    ));
    let nul_user = raw_envelope(0, &[(2, b"root\0")]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&nul_user),
        Err(BlobError::InvalidFormat(_))
    ));

    // Oversize cwd, user, and net_policy on wire.
    let big_cwd = format!("/{}", "a".repeat(MAX_SPEC_PATH_BYTES));
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(1, big_cwd.as_bytes())])),
        Err(BlobError::InvalidFormat(_))
    ));
    let big_user = vec![b'u'; MAX_SPEC_USER_BYTES + 1];
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(2, &big_user)])),
        Err(BlobError::InvalidFormat(_))
    ));
    let big_policy = vec![0x55; MAX_SPEC_NET_POLICY_BYTES + 1];
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(3, &big_policy)])),
        Err(BlobError::InvalidFormat(_))
    ));

    // 17 mounts on wire.
    let paths: Vec<String> = (0..=MAX_SPEC_VOLUME_MOUNTS)
        .map(|i| format!("/v{i}"))
        .collect();
    let mount_specs: Vec<(u64, u32, &[u8])> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| (i as u64, 0, p.as_bytes()))
        .collect();
    let too_many = raw_mounts_body(&mount_specs);
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(4, &too_many)])),
        Err(BlobError::InvalidFormat(_))
    ));

    // Duplicate mount path on wire.
    let dup_mounts = raw_mounts_body(&[(1, 0, b"/mnt"), (2, 1, b"/mnt")]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(4, &dup_mounts)])),
        Err(BlobError::InvalidFormat(_))
    ));

    // Relative, empty, NUL, and oversize mount paths on wire.
    for bad_path in [
        b"rel".as_slice(),
        b"".as_slice(),
        b"/a\0b".as_slice(),
        big_cwd.as_bytes(),
    ] {
        let body = raw_mounts_body(&[(1, 0, bad_path)]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&raw_envelope(0, &[(4, &body)])),
                Err(BlobError::InvalidFormat(_))
            ),
            "bad mount path len={}",
            bad_path.len()
        );
    }

    // Mount body with trailing bytes.
    let mut mount_trailing = raw_mounts_body(&[(1, 0, b"/mnt")]);
    mount_trailing.push(0x99);
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(4, &mount_trailing)])),
        Err(BlobError::InvalidFormat(_))
    ));

    // Invalid UTF-8 in cwd, user, and volume mount path.
    let bad_utf8 = [b'/', 0xff, 0xfe];
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(1, &bad_utf8)])),
        Err(BlobError::InvalidFormat(_))
    ));
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(2, &bad_utf8)])),
        Err(BlobError::InvalidFormat(_))
    ));
    let bad_utf8_mount = raw_mounts_body(&[(1, 0, &bad_utf8)]);
    assert!(matches!(
        ColdBootSpec::from_envelope(&raw_envelope(0, &[(4, &bad_utf8_mount)])),
        Err(BlobError::InvalidFormat(_))
    ));

    // Huge section_count does not allocate or panic.
    let mut huge_sections = raw_envelope(1 << 1, &[]);
    let at = huge_sections.payload.len() - 2;
    huge_sections.payload[at..].copy_from_slice(&u16::MAX.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&huge_sections),
        Err(BlobError::BufferTooShort { .. })
    ));
}

#[test]
fn exact_bounds_are_accepted() {
    let exact_path = format!("/{}", "p".repeat(MAX_SPEC_PATH_BYTES - 1));
    assert_eq!(exact_path.len(), MAX_SPEC_PATH_BYTES);

    let exact_user = "u".repeat(MAX_SPEC_USER_BYTES);
    assert_eq!(exact_user.len(), MAX_SPEC_USER_BYTES);

    let exact_policy: Vec<u8> = (0..MAX_SPEC_NET_POLICY_BYTES)
        .map(|i| (i & 0xff) as u8)
        .collect();
    assert_eq!(exact_policy.len(), MAX_SPEC_NET_POLICY_BYTES);

    let exact_mounts: Vec<VolumeMountSpec> = (0..MAX_SPEC_VOLUME_MOUNTS)
        .map(|i| VolumeMountSpec {
            volume_id: 1000 + i as u64,
            path: if i == 0 {
                exact_path.clone()
            } else {
                format!("/mnt/vol-{i:02}")
            },
            read_only: i % 2 == 0,
        })
        .collect();
    assert_eq!(exact_mounts.len(), MAX_SPEC_VOLUME_MOUNTS);

    let opts = ColdBootOptions {
        cwd: Some(exact_path),
        user: Some(exact_user),
        export_root: true,
        ready_from_guest: true,
        net_policy: Some(exact_policy),
        volume_mounts: exact_mounts,
    };
    let spec = with(&base_spec(true), &opts);
    let encoded = spec.encode().unwrap();
    let decoded = ColdBootSpec::decode(&encoded).unwrap();
    assert_eq!(decoded, spec);
    assert_eq!(decoded.encode().unwrap(), encoded);
}

#[test]
fn every_strict_prefix_is_rejected_without_panicking() {
    for spec in [base_spec(false), with(&base_spec(true), &full_options())] {
        let encoded = spec.encode().unwrap();
        for len in 0..encoded.len() {
            assert!(
                ColdBootSpec::decode(&encoded[..len]).is_err(),
                "envelope prefix len {len} should fail"
            );
        }

        let env = spec.to_envelope().unwrap();
        for len in 0..env.payload.len() {
            let mut trunc = env.clone();
            trunc.payload.truncate(len);
            assert!(
                ColdBootSpec::from_envelope(&trunc).is_err(),
                "payload prefix len {len} should fail"
            );
        }
    }
}

#[test]
fn volume_mounts_body_truncation_and_oversize_path_len_are_rejected() {
    let mounts_body = raw_mounts_body(&[
        (0x0102_0304_0506_0708, 1, b"/mnt/a"),
        (0x1112_1314_1516_1718, 0, b"/mnt/bb"),
    ]);

    // Every strict prefix of a valid 2-mount body wrapped with matching outer section length
    // hits an inner read/slice bound inside `decode_volume_mounts` and returns `BufferTooShort`.
    for k in 1..mounts_body.len() {
        let env = raw_envelope(0, &[(4, &mounts_body[..k])]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::BufferTooShort { .. })
            ),
            "mounts body prefix len {k} should fail with BufferTooShort"
        );
    }

    // Well-framed tag-4 body whose inner `path_len` runs past the section body.
    for bad_path_len in [100u16, u16::MAX] {
        let mut body = Vec::new();
        body.extend_from_slice(&1u16.to_le_bytes()); // count = 1
        body.extend_from_slice(&1u64.to_le_bytes()); // volume_id = 1
        body.extend_from_slice(&0u32.to_le_bytes()); // flags = 0
        body.extend_from_slice(&bad_path_len.to_le_bytes());
        body.extend_from_slice(b"/a");

        let env = raw_envelope(0, &[(4, &body)]);
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::BufferTooShort { .. })
            ),
            "inner path_len={bad_path_len} running past tag-4 body should fail with BufferTooShort"
        );
    }
}

#[test]
fn every_other_version_is_refused() {
    for version in [0u16, 1, 2, 4, u16::MAX] {
        let mut env = raw_envelope(0, &[(1, b"/app")]);
        env.payload[0..2].copy_from_slice(&version.to_le_bytes());
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&env),
                Err(BlobError::UnsupportedVersion {
                    kind: "cold_boot_spec",
                    version: got,
                }) if got == version
            ),
            "from_envelope must refuse version {version}"
        );
        let encoded = env.encode().unwrap();
        assert!(
            matches!(
                ColdBootSpec::decode(&encoded),
                Err(BlobError::UnsupportedVersion {
                    kind: "cold_boot_spec",
                    version: got,
                }) if got == version
            ),
            "decode must refuse version {version}"
        );
    }
}

#[test]
fn payloads_shaped_like_the_removed_versions_are_refused() {
    let mut v1 = Vec::new();
    v1.extend_from_slice(&1u16.to_le_bytes());
    v1.extend_from_slice(&0u32.to_le_bytes());
    string_list(&mut v1, &["/bin/sh"]);
    string_list(&mut v1, &[]);
    let mut v2 = v1.clone();
    v2[0..2].copy_from_slice(&2u16.to_le_bytes());
    v2.extend_from_slice(&1u32.to_le_bytes());

    for (version, payload) in [(1u16, v1), (2, v2)] {
        let env = IndexEnvelope::new(IndexKind::Spec, vec![hash_data(b"image")], payload);
        assert!(matches!(
            ColdBootSpec::from_envelope(&env),
            Err(BlobError::UnsupportedVersion { version: got, .. }) if got == version
        ));
    }
}

#[test]
fn the_image_is_the_only_ref_and_its_index_is_zero() {
    let spec = base_spec(false);
    let canonical = spec.to_envelope().unwrap();
    let extra = hash_data(b"extra");

    let mut trailing_ref = canonical.clone();
    trailing_ref.refs.push(extra);
    assert!(matches!(
        ColdBootSpec::from_envelope(&trailing_ref),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut second_ref = canonical.clone();
    second_ref.refs = vec![extra, spec.image];
    second_ref.payload[2..6].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&second_ref),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut no_refs = canonical.clone();
    no_refs.refs.clear();
    assert!(matches!(
        ColdBootSpec::from_envelope(&no_refs),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut index_one = canonical;
    index_one.payload[2..6].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&index_one),
        Err(BlobError::InvalidFormat(_))
    ));
}

#[test]
fn store_helpers_round_trip() {
    let store = MemoryStore::new();
    for tty in [false, true] {
        let plain = base_spec(tty);
        let (plain_id, _) = store.put_cold_boot_spec(&plain).unwrap();
        assert_eq!(plain_id.tag.class(), BlobClass::Index);
        assert_eq!(plain_id, hash_index(&plain.encode().unwrap()));
        assert_eq!(store.get_cold_boot_spec(&plain_id).unwrap(), plain);

        let full = with(&plain, &full_options());
        let (full_id, _) = store.put_cold_boot_spec(&full).unwrap();
        assert_ne!(full_id, plain_id);
        assert_eq!(store.get_cold_boot_spec(&full_id).unwrap(), full);
    }
    assert_ne!(
        hash_index(&base_spec(false).encode().unwrap()),
        hash_index(&base_spec(true).encode().unwrap())
    );
}

#[test]
fn zero_image_ref_is_rejected() {
    let bad_spec = ColdBootSpec {
        image: BlobId::ZERO,
        argv: vec!["/bin/sh".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions::default(),
    };
    assert!(matches!(
        bad_spec.to_envelope(),
        Err(BlobError::InvalidFormat(_))
    ));
}

#[test]
fn sixteen_max_length_mounts_exceeding_64kib_round_trip() {
    let mounts: Vec<VolumeMountSpec> = (0..MAX_SPEC_VOLUME_MOUNTS)
        .map(|i| {
            let prefix = format!("/m{i:02}/");
            let path = format!("{prefix}{}", "x".repeat(MAX_SPEC_PATH_BYTES - prefix.len()));
            assert_eq!(path.len(), MAX_SPEC_PATH_BYTES);
            VolumeMountSpec {
                volume_id: 100 + i as u64,
                path,
                read_only: i % 2 == 1,
            }
        })
        .collect();
    assert_eq!(mounts.len(), MAX_SPEC_VOLUME_MOUNTS);

    let opts = ColdBootOptions {
        volume_mounts: mounts,
        ..Default::default()
    };
    let spec = with(&base_spec(false), &opts);
    let env = spec.to_envelope().unwrap();
    // Section 4 body is 2 + 16 * (8 + 4 + 2 + 4096) = 65_762 bytes (> u16::MAX).
    assert!(env.payload.len() > usize::from(u16::MAX));

    let encoded = spec.encode().unwrap();
    let decoded = ColdBootSpec::decode(&encoded).unwrap();
    assert_eq!(decoded, spec);
    assert_eq!(decoded.encode().unwrap(), encoded);
}
