use super::*;

#[test]
fn fs_path_validation_enforces_bounds_and_nul() {
    assert!(validate_fs_path("/tmp/hello.txt", "path").is_ok());
    assert!(validate_fs_path("", "path").is_err());
    assert!(validate_fs_path("/tmp/a\0b", "path").is_err());
    let max_ok = "/".repeat(MAX_FS_PATH_BYTES);
    assert!(validate_fs_path(&max_ok, "path").is_ok());
    let too_long = "/".repeat(MAX_FS_PATH_BYTES + 1);
    assert!(validate_fs_path(&too_long, "path").is_err());
}

#[test]
fn fs_file_kind_and_watch_event_kind_round_trip() {
    for kind in [
        FsFileKind::Regular,
        FsFileKind::Directory,
        FsFileKind::Symlink,
        FsFileKind::Fifo,
        FsFileKind::CharDev,
        FsFileKind::BlockDev,
        FsFileKind::Socket,
        FsFileKind::Other,
    ] {
        assert_eq!(FsFileKind::from_wire_str(kind.as_str()).unwrap(), kind);
    }
    assert!(FsFileKind::from_wire_str("bogus").is_err());

    for kind in [
        FsWatchEventKind::Created,
        FsWatchEventKind::Modified,
        FsWatchEventKind::Deleted,
        FsWatchEventKind::Renamed,
        FsWatchEventKind::AttrChanged,
        FsWatchEventKind::Overflow,
    ] {
        assert_eq!(
            FsWatchEventKind::from_wire_str(kind.as_str()).unwrap(),
            kind
        );
    }
    assert!(FsWatchEventKind::from_wire_str("unknown").is_err());
    assert!(FsWatchEventKind::from_wire_str("create").is_err());
    assert!(FsWatchEventKind::from_wire_str("attrib").is_err());
}

#[test]
fn fs_stat_ls_op_and_watch_event_json_round_trip() {
    let stat = FsStat {
        kind: FsFileKind::Symlink,
        size: 12,
        mode: 0o120777,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        ino: 42,
        atime_ns: 100,
        mtime_ns: 200,
        ctime_ns: 300,
        symlink_target: Some("/etc/hosts".into()),
    };
    let parsed = FsStat::from_json_str(&stat.to_json_string()).unwrap();
    assert_eq!(parsed, stat);

    let ls = FsLsResponse {
        path: "/workspace".into(),
        entries: vec![FsDirEntry {
            name: "main.py".into(),
            kind: FsFileKind::Regular,
            ino: 7,
            size: 128,
            mode: 0o644,
            mtime_ns: 1_700_000_000,
        }],
    };
    assert_eq!(
        FsLsResponse::from_json_str(&ls.to_json_string()).unwrap(),
        ls
    );

    let op = FsOpResponse {
        ok: true,
        path: "/workspace/out".into(),
    };
    assert_eq!(
        FsOpResponse::from_json_str(&op.to_json_string()).unwrap(),
        op
    );

    let ev = FsWatchEvent {
        watch_id: 9,
        seq: 3,
        kind: FsWatchEventKind::Renamed,
        path: "/workspace/new.txt".into(),
        old_path: Some("/workspace/old.txt".into()),
        is_dir: false,
    };
    assert_eq!(
        FsWatchEvent::from_json_str(&ev.to_json_string()).unwrap(),
        ev
    );
}

#[test]
fn fs_write_options_default_is_atomic_true() {
    let opts = FsWriteOptions::default();
    assert!(opts.atomic);
    assert_eq!(opts.mode, None);
    assert!(!opts.create_parents);
    assert!(!opts.as_root);
}
