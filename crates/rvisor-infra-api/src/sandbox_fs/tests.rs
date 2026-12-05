use rvisor_protocol::{
    RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsStat, RuntimeFsWatchEvent,
    RuntimeFsWatchEventKind,
};

use crate::http::HttpRequest;

use super::{
    decode_query_value, dir_entry_to_json, is_fs_write_route, map_fs_errno, stat_to_json,
    watch_event_to_json,
};

#[test]
fn fs_write_route_matching() {
    let make = |method: &str, path: &str| HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: None,
        headers: Vec::new(),
        body: Vec::new(),
        keep_alive: false,
    };

    assert!(is_fs_write_route(&make(
        "PUT",
        "/v1/sandboxes/sbx-123/fs/file"
    )));
    assert!(!is_fs_write_route(&make(
        "GET",
        "/v1/sandboxes/sbx-123/fs/file"
    )));
    assert!(!is_fs_write_route(&make(
        "PUT",
        "/v1/sandboxes/sbx-123/fs/stat"
    )));
    assert!(!is_fs_write_route(&make("PUT", "/v1/sandboxes//fs/file")));
}

#[test]
fn query_value_decoding_handles_percent_and_plus() {
    assert_eq!(
        decode_query_value("%2Fworkspace%2Fmy+file%201.txt").unwrap(),
        "/workspace/my file 1.txt"
    );
    assert!(decode_query_value("bad%2").is_err());
    assert!(decode_query_value("bad%ZZ").is_err());
}

#[test]
fn errno_mapping_matches_http_status_contract() {
    assert_eq!(map_fs_errno(-2, "missing").status, 404);
    assert_eq!(map_fs_errno(-13, "denied").status, 403);
    assert_eq!(map_fs_errno(-1, "eperm").status, 403);
    assert_eq!(map_fs_errno(-17, "exists").status, 409);
    assert_eq!(map_fs_errno(-39, "not empty").status, 409);
    assert_eq!(map_fs_errno(-22, "einval").status, 400);
    assert_eq!(map_fs_errno(-20, "enotdir").status, 400);
    assert_eq!(map_fs_errno(-21, "eisdir").status, 400);
    assert_eq!(map_fs_errno(-95, "unsupported").status, 501);
}

#[test]
fn json_schemas_match_rvisor_http_toml() {
    let stat = RuntimeFsStat {
        kind: RuntimeFsFileKind::Symlink,
        size: 11,
        mode: 0o777,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        ino: 99,
        atime_ns: 100,
        mtime_ns: 200,
        ctime_ns: 300,
        symlink_target: Some("/target".into()),
    };
    let stat_json = stat_to_json(&stat);
    let obj = stat_json.as_object().unwrap();
    assert_eq!(obj.get("kind").unwrap().as_str(), Some("symlink"));
    assert_eq!(obj.get("size").unwrap().as_u64(), Some(11));
    assert_eq!(obj.get("mtime_ns").unwrap().as_i64(), Some(200));
    assert_eq!(obj.get("symlink_target").unwrap().as_str(), Some("/target"));

    let entry = RuntimeFsDirEntry {
        name: "notes.md".into(),
        kind: RuntimeFsFileKind::Regular,
        ino: 55,
        size: 42,
        mode: 0o644,
        mtime_ns: 500,
    };
    let entry_json = dir_entry_to_json(&entry);
    let eobj = entry_json.as_object().unwrap();
    assert_eq!(eobj.get("name").unwrap().as_str(), Some("notes.md"));
    assert_eq!(eobj.get("kind").unwrap().as_str(), Some("regular"));
    assert_eq!(eobj.get("mtime_ns").unwrap().as_i64(), Some(500));

    let event = RuntimeFsWatchEvent {
        watch_id: 7,
        seq: 3,
        kind: RuntimeFsWatchEventKind::Renamed,
        path: "/a".into(),
        old_path: Some("/b".into()),
        is_dir: false,
    };
    let ev_json = watch_event_to_json(&event);
    let ev_obj = ev_json.as_object().unwrap();
    assert_eq!(ev_obj.get("watch_id").unwrap().as_u64(), Some(7));
    assert_eq!(ev_obj.get("seq").unwrap().as_u64(), Some(3));
    assert_eq!(ev_obj.get("kind").unwrap().as_str(), Some("renamed"));
    assert_eq!(ev_obj.get("old_path").unwrap().as_str(), Some("/b"));
    assert_eq!(ev_obj.get("is_dir").unwrap().as_bool(), Some(false));
}

#[test]
fn poll_next_worker_message_distinguishes_idle_and_midframe_timeouts() {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use crate::worker_rpc::{
        WorkerMessagePoll, WorkerRpcError, WorkerStream, poll_next_worker_message,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).expect("connect loopback");
    let (mut server, _) = listener.accept().expect("accept loopback");
    let mut ws = WorkerStream::Plain(client);
    let stop = AtomicBool::new(false);

    // 0 bytes sent -> clean pre-frame IdleTimeout (safe to keep polling).
    let idle = poll_next_worker_message(
        &mut ws,
        Duration::from_millis(40),
        Duration::from_millis(80),
        &stop,
    )
    .expect("idle poll should succeed");
    assert!(matches!(idle, WorkerMessagePoll::IdleTimeout));

    // Write 1 byte of a header and stall -> must fail with Err(Io(TimedOut)),
    // NEVER IdleTimeout, so callers do not resume mid-frame.
    server.write_all(b"R").expect("write partial frame byte");
    server.flush().unwrap();
    let mid = poll_next_worker_message(
        &mut ws,
        Duration::from_millis(40),
        Duration::from_millis(80),
        &stop,
    );
    assert!(matches!(mid, Err(WorkerRpcError::Io(_))));
}
