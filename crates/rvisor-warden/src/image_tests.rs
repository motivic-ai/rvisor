use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{ColdBootOptions, ColdBootSpec, LocalDirStore, VolumeMountSpec};
use rvisor_image::{ImageConfig, IngestOptions, ingest_single_binary};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-warden-img-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn resolves_raw_elf_data_blob_spec() {
    let tmp = TempDir::new("raw");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    let elf_payload = b"\x7fELF-raw-payload";
    let (elf_id, _) = store.put_data(elf_payload).unwrap();
    let spec = ColdBootSpec {
        image: elf_id,
        argv: vec!["/bin/spinloop".into(), "--flag".into()],
        env: vec!["A=1".into()],
        tty: true,
        options: Default::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();

    let (resolved, _) = resolve_cold_boot_from_store(&store, &spec_id, false).unwrap();
    assert_eq!(resolved.elf_bytes, elf_payload);
    assert_eq!(
        resolved.argv,
        vec![b"/bin/spinloop".to_vec(), b"--flag".to_vec()]
    );
    assert_eq!(resolved.envp, vec![b"A=1".to_vec()]);
    assert_eq!(resolved.execfn, b"/bin/spinloop".to_vec());
    assert!(resolved.tty);
}

#[test]
fn refuses_a_spec_that_sets_options() {
    let tmp = TempDir::new("options");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    let (elf_id, _) = store.put_data(b"\x7fELF-raw-payload").unwrap();
    let spec = ColdBootSpec {
        image: elf_id,
        argv: vec!["/bin/spinloop".into()],
        env: Vec::new(),
        tty: false,
        options: ColdBootOptions {
            cwd: Some("/work".into()),
            user: Some("1000".into()),
            net_policy: Some(vec![1]),
            volume_mounts: vec![VolumeMountSpec {
                volume_id: 7,
                path: "/data".into(),
                read_only: false,
            }],
            ..Default::default()
        },
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();

    let Err(WardenError::ImageResolve(message)) =
        resolve_cold_boot_from_store(&store, &spec_id, false)
    else {
        panic!("a spec with options must be refused");
    };
    assert!(message.ends_with("cannot apply: net_policy"), "{message}");
}

#[test]
fn refuses_net_policy_unless_enforced() {
    let tmp = TempDir::new("net-policy");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    let (elf_id, _) = store.put_data(b"\x7fELF-raw-payload").unwrap();
    let spec = ColdBootSpec {
        image: elf_id,
        argv: vec!["/bin/spinloop".into()],
        env: Vec::new(),
        tty: false,
        options: ColdBootOptions {
            net_policy: Some(vec![1, 2, 3]),
            ..Default::default()
        },
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();

    let Err(WardenError::ImageResolve(message)) =
        resolve_cold_boot_from_store(&store, &spec_id, false)
    else {
        panic!("net_policy must be refused without --net-policy-enforced");
    };
    assert!(message.ends_with("cannot apply: net_policy"), "{message}");

    let (resolved, _) = resolve_cold_boot_from_store(&store, &spec_id, true)
        .expect("net_policy must resolve when --net-policy-enforced is set");
    assert_eq!(resolved.argv, vec![b"/bin/spinloop".to_vec()]);
}

#[test]
fn accepts_and_validates_spec_volume_mounts() {
    let tmp = TempDir::new("vol-mounts");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    let (elf_id, _) = store.put_data(b"\x7fELF-raw-payload").unwrap();
    let mounts = vec![
        VolumeMountSpec {
            volume_id: 7,
            path: "/mnt/rw".into(),
            read_only: false,
        },
        VolumeMountSpec {
            volume_id: 8,
            path: "/mnt/ro".into(),
            read_only: true,
        },
    ];
    let spec = ColdBootSpec {
        image: elf_id,
        argv: vec!["/bin/spinloop".into()],
        env: Vec::new(),
        tty: false,
        options: ColdBootOptions {
            volume_mounts: mounts.clone(),
            ..Default::default()
        },
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (_, options) = resolve_cold_boot_from_store(&store, &spec_id, false).unwrap();
    assert_eq!(options.volume_mounts, mounts);

    let invalid_cases: [(&str, Vec<VolumeMountSpec>, &str); 9] = [
        (
            "root",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/".into(),
                read_only: false,
            }],
            "must not be `/`",
        ),
        (
            "trailing-slash",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/mnt/data/".into(),
                read_only: false,
            }],
            "trailing `/`",
        ),
        (
            "double-slash",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/mnt//data".into(),
                read_only: false,
            }],
            "normalized",
        ),
        (
            "dot-segment",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/mnt/./data".into(),
                read_only: false,
            }],
            "normalized",
        ),
        (
            "dotdot-segment",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/mnt/../data".into(),
                read_only: false,
            }],
            "normalized",
        ),
        (
            "reserved-proc",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/proc/foo".into(),
                read_only: false,
            }],
            "reserved path `/proc`",
        ),
        (
            "reserved-run-rvisor",
            vec![VolumeMountSpec {
                volume_id: 1,
                path: "/run/rvisor/x".into(),
                read_only: false,
            }],
            "reserved path `/run/rvisor`",
        ),
        (
            "overlap-parent-child",
            vec![
                VolumeMountSpec {
                    volume_id: 1,
                    path: "/mnt/a".into(),
                    read_only: false,
                },
                VolumeMountSpec {
                    volume_id: 2,
                    path: "/mnt/a/b".into(),
                    read_only: false,
                },
            ],
            "overlapping",
        ),
        (
            "overlap-child-parent",
            vec![
                VolumeMountSpec {
                    volume_id: 1,
                    path: "/mnt/a/b".into(),
                    read_only: false,
                },
                VolumeMountSpec {
                    volume_id: 2,
                    path: "/mnt/a".into(),
                    read_only: false,
                },
            ],
            "overlapping",
        ),
    ];

    for (label, bad_mounts, expected_substr) in invalid_cases {
        let bad_spec = ColdBootSpec {
            image: elf_id,
            argv: vec!["/bin/spinloop".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                volume_mounts: bad_mounts,
                ..Default::default()
            },
        };
        let (bad_id, _) = store.put_cold_boot_spec(&bad_spec).unwrap();
        let Err(WardenError::ImageResolve(msg)) =
            resolve_cold_boot_from_store(&store, &bad_id, false)
        else {
            panic!("case {label}: expected ImageResolve error");
        };
        assert!(
            msg.contains(expected_substr),
            "case {label}: expected {expected_substr:?} in {msg:?}"
        );
    }
}

#[test]
fn resolves_rvim_image_index_entrypoint_and_path_lookup() {
    let tmp = TempDir::new("rvim");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.0).unwrap());

    let elf_payload = b"\x7fELF-rvim-payload";
    let cfg = ImageConfig {
        entrypoint: vec!["/usr/bin/app".into()],
        cmd: vec!["--default".into()],
        env: vec!["PATH=/usr/bin:/bin".into(), "FOO=from_image".into()],
        working_dir: "/".into(),
        user: "0:0".into(),
    };
    let ingested = ingest_single_binary(
        store.as_ref(),
        "/usr/bin/app",
        elf_payload,
        cfg,
        &IngestOptions::default(),
    )
    .unwrap();

    // 1. Empty spec.argv uses image entrypoint + cmd and merges env overrides.
    let spec_default = ColdBootSpec {
        image: ingested.image_id,
        argv: vec![],
        env: vec!["FOO=from_spec".into(), "BAR=2".into()],
        tty: true,
        options: Default::default(),
    };
    let (spec_default_id, _) = store.put_cold_boot_spec(&spec_default).unwrap();
    let (resolved_default, _) =
        resolve_cold_boot_from_store(&store, &spec_default_id, false).unwrap();
    assert!(resolved_default.elf_bytes.is_empty());
    assert!(resolved_default.rootfs.is_some());
    assert!(resolved_default.tty);
    assert_eq!(
        resolved_default.argv,
        vec![b"/usr/bin/app".to_vec(), b"--default".to_vec()]
    );
    assert_eq!(
        resolved_default.envp,
        vec![
            b"PATH=/usr/bin:/bin".to_vec(),
            b"FOO=from_spec".to_vec(),
            b"BAR=2".to_vec()
        ]
    );
    assert_eq!(resolved_default.execfn, b"/usr/bin/app".to_vec());

    // 2. Bare binary name in spec.argv resolves via PATH inside the image.
    let spec_bare = ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["app".into(), "arg1".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (spec_bare_id, _) = store.put_cold_boot_spec(&spec_bare).unwrap();
    let (resolved_bare, _) = resolve_cold_boot_from_store(&store, &spec_bare_id, false).unwrap();
    assert!(resolved_bare.rootfs.is_some());
    assert_eq!(resolved_bare.argv, vec![b"app".to_vec(), b"arg1".to_vec()]);
    assert_eq!(resolved_bare.execfn, b"/usr/bin/app".to_vec());

    // 2b. `cwd` and `export_root` are applied: a relative argv[0] resolves against `cwd`.
    let spec_cwd = |cwd: Option<&str>| ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["./app".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            cwd: cwd.map(str::to_owned),
            export_root: true,
            ..Default::default()
        },
    };
    let (spec_cwd_id, _) = store
        .put_cold_boot_spec(&spec_cwd(Some("/usr/bin")))
        .unwrap();
    let (resolved_cwd, options) =
        resolve_cold_boot_from_store(&store, &spec_cwd_id, false).unwrap();
    assert!(resolved_cwd.execfn.ends_with(b"app"));
    assert_eq!(
        options,
        SpecOptions {
            cwd: Some("/usr/bin".into()),
            user: Some("0:0".into()),
            export_root: true,
            volume_mounts: Vec::new(),
        }
    );
    let (spec_no_cwd_id, _) = store.put_cold_boot_spec(&spec_cwd(None)).unwrap();
    assert!(resolve_cold_boot_from_store(&store, &spec_no_cwd_id, false).is_err());

    // 3. Nonexistent path inside image returns ImageResolve error.
    let spec_missing = ColdBootSpec {
        image: ingested.image_id,
        argv: vec!["/bin/does-not-exist".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (spec_missing_id, _) = store.put_cold_boot_spec(&spec_missing).unwrap();
    let err = resolve_cold_boot_from_store(&store, &spec_missing_id, false).unwrap_err();
    assert!(matches!(err, WardenError::ImageResolve(_)));

    // 4. PATH scan skips non-directory entries (regular file in PATH), resolves
    //    relative PATH entries against working_dir, and deduplicates duplicate keys.
    let cfg_rel = ImageConfig {
        entrypoint: vec![],
        cmd: vec![],
        env: vec![
            "PATH=/usr/bin/app:/nonexistent".into(),
            "PATH=/stale".into(),
            "DUP=one".into(),
            "DUP=two".into(),
        ],
        working_dir: "/usr".into(),
        user: "0:0".into(),
    };
    let ingested_rel = ingest_single_binary(
        store.as_ref(),
        "/usr/bin/app",
        elf_payload,
        cfg_rel,
        &IngestOptions::default(),
    )
    .unwrap();
    let spec_rel = ColdBootSpec {
        image: ingested_rel.image_id,
        argv: vec!["app".into()],
        env: vec!["PATH=/usr/bin/app:bin".into(), "DUP=override".into()],
        tty: false,
        options: Default::default(),
    };
    let (spec_rel_id, _) = store.put_cold_boot_spec(&spec_rel).unwrap();
    let (resolved_rel, opts_rel) =
        resolve_cold_boot_from_store(&store, &spec_rel_id, false).unwrap();
    assert_eq!(resolved_rel.execfn, b"/usr/bin/app".to_vec());
    assert_eq!(
        resolved_rel.envp,
        vec![b"PATH=/usr/bin/app:bin".to_vec(), b"DUP=override".to_vec()]
    );
    // ImageConfig::user fallback is carried into SpecOptions::user.
    assert_eq!(opts_rel.user.as_deref(), Some("0:0"));
}

#[test]
fn resolve_guest_user_matrix() {
    let passwd = "\
# comment line
malformed_line_without_colons
root:x:0:0:root:/root:/bin/sh
alice:x:1000:1000:Alice:/home/alice:/bin/sh\r
bob:x:1001:2000:Bob:/home/bob:/bin/sh
";
    let group = "\
# groups
malformed_group
root:x:0:
wheel:x:10:alice,bob
staff:x:50:alice
dup:x:10:alice
empty:x:99:
";

    // 1. Numeric UID matching /etc/passwd gets primary gid + supplementary groups.
    assert_eq!(
        resolve_guest_user_from_files("1000", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 1000,
            groups: vec![10, 50],
        }
    );

    // 2. Numeric UID:GID clears supplementary groups.
    assert_eq!(
        resolve_guest_user_from_files("1000:2000", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 2000,
            groups: vec![],
        }
    );

    // 3. Named user gets primary gid + supplementary groups.
    assert_eq!(
        resolve_guest_user_from_files("alice", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 1000,
            groups: vec![10, 50],
        }
    );

    // 4. Named user with explicit named group clears supplementary groups.
    assert_eq!(
        resolve_guest_user_from_files("alice:staff", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 50,
            groups: vec![],
        }
    );

    // 5. Named user with explicit numeric gid clears supplementary groups.
    assert_eq!(
        resolve_guest_user_from_files("alice:2000", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 2000,
            groups: vec![],
        }
    );

    // 6. Numeric uid with explicit named group.
    assert_eq!(
        resolve_guest_user_from_files("1000:staff", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 50,
            groups: vec![],
        }
    );

    // 7. Numeric UID not in /etc/passwd defaults to gid=0, groups=[].
    assert_eq!(
        resolve_guest_user_from_files("4242", Some(passwd), Some(group)).unwrap(),
        ResolvedGuestUser {
            uid: 4242,
            gid: 0,
            groups: vec![],
        }
    );

    // 8. Numeric UID works even when /etc/passwd and /etc/group are absent.
    assert_eq!(
        resolve_guest_user_from_files("1000", None, None).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 0,
            groups: vec![],
        }
    );
    assert_eq!(
        resolve_guest_user_from_files("1000:2000", None, None).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 2000,
            groups: vec![],
        }
    );

    // 9. Named user with missing /etc/group still succeeds using primary gid from /etc/passwd.
    assert_eq!(
        resolve_guest_user_from_files("alice", Some(passwd), None).unwrap(),
        ResolvedGuestUser {
            uid: 1000,
            gid: 1000,
            groups: vec![],
        }
    );

    // 10. Error cases: unknown user, unknown group, missing /etc/passwd or /etc/group, malformed syntax, overflow/u32::MAX.
    for bad in [
        "",
        "   ",
        "alice\0",
        ":1000",
        "alice:",
        "alice:staff:extra",
        "nosuchuser",
        "alice:nosuchgroup",
        "1000:nosuchgroup",
        "4294967295",
        "1000:4294967295",
        "99999999999",
        "1000:99999999999",
    ] {
        assert!(
            resolve_guest_user_from_files(bad, Some(passwd), Some(group)).is_err(),
            "expected error for `{bad}`"
        );
    }
    assert!(resolve_guest_user_from_files("alice", None, Some(group)).is_err());
    assert!(resolve_guest_user_from_files("1000:staff", Some(passwd), None).is_err());
}
