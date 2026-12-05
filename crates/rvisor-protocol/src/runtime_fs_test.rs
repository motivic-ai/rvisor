use crate::runtime_fs::{
    MAX_FS_CHUNK_BYTES, MAX_FS_DIR_ENTRIES, MAX_FS_NAME_BYTES, MAX_FS_PATH_BYTES,
    RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsStat,
    RuntimeFsWatchEvent, RuntimeFsWatchEventKind, validate_fs_path,
};
use crate::worker::Cursor;
use crate::{RuntimeControlMessage, WireError};

#[test]
fn fs_path_validation() {
    assert!(validate_fs_path("/work/file.txt", "p").is_ok());
    assert!(validate_fs_path(&"a".repeat(MAX_FS_PATH_BYTES), "p").is_ok());
    assert_eq!(validate_fs_path("", "p"), Err(WireError::InvalidField("p")));
    assert_eq!(
        validate_fs_path(&"a".repeat(MAX_FS_PATH_BYTES + 1), "p"),
        Err(WireError::InvalidField("p"))
    );
    assert_eq!(
        validate_fs_path("/work/\0bad", "p"),
        Err(WireError::InvalidField("p"))
    );
}

#[test]
fn fs_request_all_variants_roundtrip_and_reject_invalid() {
    let cases = [
        RuntimeFsRequest::Stat {
            path: "/etc/hosts".into(),
            follow_symlinks: true,
            as_root: false,
        },
        RuntimeFsRequest::Ls {
            path: "/work".into(),
            as_root: true,
        },
        RuntimeFsRequest::Mkdir {
            path: "/work/a/b".into(),
            mode: 0o755,
            parents: true,
            as_root: false,
        },
        RuntimeFsRequest::Rm {
            path: "/work/tmp".into(),
            recursive: true,
            force: true,
            as_root: false,
        },
        RuntimeFsRequest::Mv {
            src: "/work/old".into(),
            dst: "/work/new".into(),
            replace: true,
            as_root: false,
        },
        RuntimeFsRequest::Read {
            path: "/work/data.bin".into(),
            offset: 4096,
            max_bytes: 0,
            as_root: false,
        },
        RuntimeFsRequest::WriteOpen {
            path: "/work/out.bin".into(),
            atomic: true,
            mode: 0o644,
            create_parents: true,
            as_root: true,
        },
        RuntimeFsRequest::WatchOpen {
            path: "/work".into(),
            recursive: true,
            as_root: false,
        },
    ];
    for req in cases {
        let mut buf = Vec::new();
        req.encode(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        assert_eq!(RuntimeFsRequest::decode(&mut cur).unwrap(), req);
        assert_eq!(cur.remaining(), 0);
    }

    // Empty or NUL paths fail on encode.
    assert_eq!(
        RuntimeFsRequest::Ls {
            path: String::new(),
            as_root: false,
        }
        .encode(&mut Vec::new()),
        Err(WireError::InvalidField("fs_request.path"))
    );
    assert_eq!(
        RuntimeFsRequest::Mv {
            src: "/ok".into(),
            dst: "/bad\0dst".into(),
            replace: false,
            as_root: false,
        }
        .encode(&mut Vec::new()),
        Err(WireError::InvalidField("fs_request.dst"))
    );

    // Unknown discriminant rejected.
    assert_eq!(
        RuntimeFsRequest::decode(&mut Cursor::new(&[99u8])),
        Err(WireError::InvalidDiscriminant {
            field: "fs_request",
            value: 99,
        })
    );
}

#[test]
fn fs_response_and_watch_event_roundtrip_and_bounds() {
    let stat = RuntimeFsStat {
        kind: RuntimeFsFileKind::Symlink,
        size: 12,
        mode: 0o120_777,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        ino: 99,
        atime_ns: 1_700_000_000_000_000_000,
        mtime_ns: 1_700_000_000_000_000_123,
        ctime_ns: -42,
        symlink_target: Some("/target/path".into()),
    };
    let entry = RuntimeFsDirEntry {
        name: "README.md".into(),
        kind: RuntimeFsFileKind::Regular,
        ino: 100,
        size: 512,
        mode: 0o644,
        mtime_ns: 123_456,
    };
    let responses = [
        RuntimeFsResponse::Ok,
        RuntimeFsResponse::Stat(stat.clone()),
        RuntimeFsResponse::Stat(RuntimeFsStat {
            symlink_target: None,
            kind: RuntimeFsFileKind::Regular,
            ..stat
        }),
        RuntimeFsResponse::Entries(vec![entry.clone()]),
        RuntimeFsResponse::StreamOpened { stream_id: 7 },
        RuntimeFsResponse::WatchOpened { watch_id: 19 },
    ];
    for resp in responses {
        let mut buf = Vec::new();
        resp.encode(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        assert_eq!(RuntimeFsResponse::decode(&mut cur).unwrap(), resp);
        assert_eq!(cur.remaining(), 0);
    }

    // Invalid directory entry names rejected.
    for bad_name in [
        String::new(),
        "a/b".into(),
        "a\0b".into(),
        "x".repeat(MAX_FS_NAME_BYTES + 1),
    ] {
        let bad = RuntimeFsDirEntry {
            name: bad_name,
            ..entry.clone()
        };
        assert_eq!(
            bad.encode(&mut Vec::new()),
            Err(WireError::InvalidField("fs_dir_entry.name"))
        );
    }

    // Too many directory entries rejected on decode before allocating.
    let mut wire_too_many = vec![2u8];
    wire_too_many.extend_from_slice(&((MAX_FS_DIR_ENTRIES + 1) as u32).to_le_bytes());
    assert_eq!(
        RuntimeFsResponse::decode(&mut Cursor::new(&wire_too_many)),
        Err(WireError::InvalidField("fs_response.entries"))
    );

    // Watch events round-trip cleanly.
    let ev = RuntimeFsWatchEvent {
        watch_id: 5,
        seq: 42,
        kind: RuntimeFsWatchEventKind::Renamed,
        path: "/work/new".into(),
        old_path: Some("/work/old".into()),
        is_dir: false,
    };
    let mut buf = Vec::new();
    ev.encode(&mut buf).unwrap();
    let mut cur = Cursor::new(&buf);
    assert_eq!(RuntimeFsWatchEvent::decode(&mut cur).unwrap(), ev);
    assert_eq!(cur.remaining(), 0);

    // Oversized data/write chunks rejected on encode.
    for msg in [
        RuntimeControlMessage::FsDataChunk {
            stream_id: 1,
            data: vec![0u8; MAX_FS_CHUNK_BYTES + 1],
            eof: false,
        },
        RuntimeControlMessage::FsWriteChunk {
            stream_id: 1,
            data: vec![0u8; MAX_FS_CHUNK_BYTES + 1],
            finish: true,
        },
    ] {
        assert!(matches!(
            msg.encode_frame(1),
            Err(WireError::InvalidField(_))
        ));
    }
}
