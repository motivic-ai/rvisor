use super::*;

#[test]
fn parse_cache_mount_defaults_and_all_options() {
    let m = parse_run_mount("type=cache,target=/root//.cache/uv/").unwrap();
    assert_eq!(
        m,
        RunMount::Cache(CacheMountSpec {
            id: "/root/.cache/uv".into(),
            target: "/root/.cache/uv".into(),
            sharing: CacheSharing::Shared,
            read_only: false,
            uid: None,
            gid: None,
            mode: None,
            from: None,
            source: None,
        })
    );
    assert_eq!(
        canonical_mount_string(&m),
        "type=cache,id=/root/.cache/uv,target=/root/.cache/uv"
    );
    assert_eq!(parse_run_mount(&canonical_mount_string(&m)).unwrap(), m);

    let full = parse_run_mount(
        "type=cache,id=cargo-reg,dst=/usr/local/cargo/registry,sharing=locked,ro,uid=1000,gid=1000,mode=0755,from=seed,src=/pre",
    )
    .unwrap();
    let expected = CacheMountSpec::new("cargo-reg", "/usr/local/cargo/registry")
        .with_sharing(CacheSharing::Locked)
        .with_read_only(true)
        .with_uid(1000)
        .with_gid(1000)
        .with_mode(0o755)
        .with_from("seed")
        .with_source("/pre");
    assert_eq!(full, RunMount::Cache(expected.clone()));
    assert_eq!(
        expected.to_mount_flag(),
        "--mount=type=cache,id=cargo-reg,target=/usr/local/cargo/registry,sharing=locked,ro,uid=1000,gid=1000,mode=0755,from=seed,source=/pre"
    );
    assert_eq!(
        parse_run_mount(&canonical_mount_string(&full)).unwrap(),
        full
    );
}

#[test]
fn parse_bind_mount_defaults_and_options() {
    // Omitted `type` defaults to `bind`; omitted `source` defaults to `/`.
    let m = parse_run_mount("destination=/mnt/src").unwrap();
    assert_eq!(
        m,
        RunMount::Bind(BindMountSpec {
            target: "/mnt/src".into(),
            source: "/".into(),
            from: None,
            read_write: false,
        })
    );
    assert_eq!(parse_run_mount(&canonical_mount_string(&m)).unwrap(), m);

    let stage_bind =
        parse_run_mount("type=bind,from=builder,source=/out/./bin,target=/mnt/bin,rw").unwrap();
    assert_eq!(
        stage_bind,
        RunMount::Bind(
            BindMountSpec::new("/out/bin", "/mnt/bin")
                .with_from("builder")
                .with_read_write(true)
        )
    );
    assert_eq!(
        stage_bind.to_mount_flag(),
        "--mount=type=bind,target=/mnt/bin,source=/out/bin,from=builder,rw"
    );
    assert_eq!(
        parse_run_mount(&canonical_mount_string(&stage_bind)).unwrap(),
        stage_bind
    );
}

#[test]
fn parse_tmpfs_mount_and_size_suffixes() {
    let m = parse_run_mount("type=tmpfs,target=/tmp/work,size=64m").unwrap();
    assert_eq!(
        m,
        RunMount::Tmpfs(TmpfsMountSpec::new("/tmp/work").with_size(64 * 1024 * 1024))
    );
    assert_eq!(
        canonical_mount_string(&m),
        format!("type=tmpfs,target=/tmp/work,size={}", 64 * 1024 * 1024)
    );
    assert_eq!(parse_run_mount(&canonical_mount_string(&m)).unwrap(), m);

    assert_eq!(
        parse_run_mount("type=tmpfs,target=/run,size=512K").unwrap(),
        RunMount::Tmpfs(TmpfsMountSpec::new("/run").with_size(512 * 1024))
    );
    assert_eq!(
        parse_run_mount("type=tmpfs,target=/run,size=2GiB").unwrap(),
        RunMount::Tmpfs(TmpfsMountSpec::new("/run").with_size(2 * 1024 * 1024 * 1024))
    );
    assert_eq!(
        parse_run_mount("type=tmpfs,target=/run,size=4096b").unwrap(),
        RunMount::Tmpfs(TmpfsMountSpec::new("/run").with_size(4096))
    );
}

#[test]
fn parse_run_mounts_batch() {
    let raw = vec![
        "type=cache,id=pip,target=/root/.cache/pip,sharing=private".to_owned(),
        "type=bind,source=requirements.txt,target=/mnt/req.txt".to_owned(),
        "type=tmpfs,target=/tmp/scratch".to_owned(),
    ];
    let parsed = parse_run_mounts(&raw).unwrap();
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].target(), "/root/.cache/pip");
    assert_eq!(parsed[1].target(), "/mnt/req.txt");
    assert_eq!(parsed[2].target(), "/tmp/scratch");
}

#[test]
fn rejects_malformed_and_conflicting_mount_specs() {
    let bad_cases = [
        "",
        "type=cache,target=/a,",
        "type=cache,,target=/a",
        "type=secret,target=/run/secrets/key",
        "type=cache",
        "type=cache,target=relative/path",
        "type=cache,target=/a/../b",
        "type=bind,target=/mnt,source=../secret",
        "type=bind,target=/mnt,source=/a/../../b",
        "type=cache,target=/a\0b",
        "type=cache,target=/a,unknown=1",
        "type=cache,target=/a,dst=/b",
        "type=cache,target=/a,ro,rw",
        "type=cache,target=/a,sharing=bogus",
        "type=cache,target=/a,mode=0888",
        "type=cache,target=/a,mode=10000",
        "type=cache,target=/a,mode=abc",
        "type=cache,target=/a,uid=-1",
        "type=cache,target=/a,size=10m",
        "type=bind,target=/a,sharing=locked",
        "type=tmpfs,target=/a,ro",
        "type=tmpfs,target=/a,size=10tb",
    ];
    for case in bad_cases {
        let err = parse_run_mount(case).unwrap_err();
        assert!(
            matches!(err, ImageError::BuildPlan(_)),
            "expected BuildPlan error for {case:?}, got {err:?}"
        );
    }

    // Reject option-smuggling commas, whitespace, and control bytes in mount specs.
    assert!(BindMountSpec::new("app.txt,rw", "/mnt").validate().is_err());
    assert!(
        BindMountSpec::new("app.txt", "/mnt/a b")
            .validate()
            .is_err()
    );
    assert!(
        BindMountSpec::new("app.txt", "/mnt\nRUN id")
            .validate()
            .is_err()
    );
    assert!(CacheMountSpec::new("id\x07", "/cache").validate().is_err());
    assert!(TmpfsMountSpec::new("/tmp,size=1g").validate().is_err());
}
