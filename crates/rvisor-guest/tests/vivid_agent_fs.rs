#![forbid(unsafe_code)]

//! End-to-end integration tests for Direct FS (`#2893`), Linux `inotify` watch,
//! and `NotifyMaintenance` (`#2903`) in `rvisor-vivid-agent`.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::agent::{AgentConfig, AgentError, serve};
use rvisor_guest::{MaintenanceKind, parse_maintenance};
use rvisor_protocol::{
    FrameHeader, MAX_FS_CHUNK_BYTES, PROTOCOL_VERSION, RuntimeControlMessage as Msg,
    RuntimeFsFileKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsWatchEvent,
    RuntimeFsWatchEventKind, RuntimeMaintenanceKind, RuntimeMaintenanceNotice,
};
use tempfile::TempDir;

const WAIT_DEADLINE: Duration = Duration::from_secs(10);

struct FsAgentSession {
    client: Option<UnixStream>,
    done_rx: mpsc::Receiver<Result<(), AgentError>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FsAgentSession {
    fn start(root: &Path, maintenance_path: &Path) -> Self {
        let config = AgentConfig {
            fs_root: Some(root.to_path_buf()),
            maintenance_path: Some(maintenance_path.to_path_buf()),
            ..AgentConfig::default()
        };
        let (server, client) = UnixStream::pair().expect("UnixStream::pair");
        let server_writer = server.try_clone().expect("clone server stream");
        client
            .set_read_timeout(Some(WAIT_DEADLINE))
            .expect("set_read_timeout");
        client
            .set_write_timeout(Some(WAIT_DEADLINE))
            .expect("set_write_timeout");
        let (tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = tx.send(serve(server, server_writer, config));
        });
        Self {
            client: Some(client),
            done_rx,
            handle: Some(handle),
        }
    }

    fn send(&mut self, corr_id: u64, msg: &Msg) {
        let frame = msg
            .encode_frame_with_version(PROTOCOL_VERSION, corr_id)
            .expect("encode frame");
        let client = self.client.as_mut().expect("client open");
        client.write_all(&frame).expect("write frame");
        client.flush().expect("flush frame");
    }

    fn recv(&mut self) -> (FrameHeader, Msg) {
        let client = self.client.as_mut().expect("client open");
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        client.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut payload = vec![0u8; hdr.payload_len as usize];
        client.read_exact(&mut payload).expect("read payload");
        let msg = Msg::decode_payload(hdr.version, hdr.msg_type, &payload).expect("decode payload");
        (hdr, msg)
    }

    fn handshake(&mut self) {
        self.send(
            1,
            &Msg::Hello {
                min_protocol_version: PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            },
        );
        let (hdr, msg) = self.recv();
        assert_eq!(hdr.correlation_id, 1);
        assert!(matches!(msg, Msg::HelloAck { .. }));
        let (info_hdr, info_msg) = self.recv();
        assert_eq!(info_hdr.correlation_id, 0);
        assert!(matches!(info_msg, Msg::AgentInfo { .. }));
    }

    fn finish(mut self) -> Result<(), AgentError> {
        if let Some(client) = self.client.take() {
            let _ = client.shutdown(Shutdown::Both);
            drop(client);
        }
        let res = self
            .done_rx
            .recv_timeout(WAIT_DEADLINE)
            .expect("agent exited");
        if let Some(h) = self.handle.take() {
            h.join().expect("join agent thread");
        }
        res
    }
}

impl Drop for FsAgentSession {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = client.shutdown(Shutdown::Both);
            drop(client);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn direct_fs_stat_mkdir_ls_mv_rm_and_path_traversal() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let maint = tmp.path().join("run/rvisor/maintenance");
    fs::create_dir_all(&root).unwrap();

    let mut session = FsAgentSession::start(&root, &maint);
    session.handshake();

    // Mkdir single + parents + mode
    session.send(
        10,
        &Msg::FsRequest(RuntimeFsRequest::Mkdir {
            path: "/work".into(),
            mode: 0o750,
            parents: false,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 10);
    assert_eq!(m, Msg::FsResponse(RuntimeFsResponse::Ok));

    session.send(
        11,
        &Msg::FsRequest(RuntimeFsRequest::Mkdir {
            path: "/work/a/b".into(),
            mode: 0o755,
            parents: true,
            as_root: false,
        }),
    );
    assert_eq!(session.recv().1, Msg::FsResponse(RuntimeFsResponse::Ok));

    // Populate files and symlink
    fs::write(root.join("work/alpha.txt"), b"alpha").unwrap();
    fs::write(root.join("work/beta.txt"), b"beta-data").unwrap();
    symlink("alpha.txt", root.join("work/link.txt")).unwrap();

    // Stat regular
    session.send(
        12,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "/work/alpha.txt".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 12);
    let Msg::FsResponse(RuntimeFsResponse::Stat(st)) = m else {
        panic!("expected Stat, got {m:?}");
    };
    assert_eq!(st.kind, RuntimeFsFileKind::Regular);
    assert_eq!(st.size, 5);
    assert_eq!(st.symlink_target, None);

    // Stat dir
    session.send(
        13,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "/work".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::Stat(dir_st)) = session.recv().1 else {
        panic!("expected dir Stat");
    };
    assert_eq!(dir_st.kind, RuntimeFsFileKind::Directory);
    assert_eq!(dir_st.mode & 0o777, 0o750);

    // Stat symlink with follow=true vs follow=false
    session.send(
        14,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "/work/link.txt".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::Stat(link_follow)) = session.recv().1 else {
        panic!("expected symlink follow Stat");
    };
    assert_eq!(link_follow.kind, RuntimeFsFileKind::Regular);
    assert_eq!(link_follow.size, 5);

    session.send(
        15,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "/work/link.txt".into(),
            follow_symlinks: false,
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::Stat(link_lstat)) = session.recv().1 else {
        panic!("expected symlink lstat");
    };
    assert_eq!(link_lstat.kind, RuntimeFsFileKind::Symlink);
    assert_eq!(link_lstat.symlink_target.as_deref(), Some("alpha.txt"));

    // Stat missing -> -ENOENT (-2)
    session.send(
        16,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "/work/missing".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 16);
    assert!(matches!(m, Msg::Error { code: -2, .. }));

    // Ls sorted entries
    session.send(
        17,
        &Msg::FsRequest(RuntimeFsRequest::Ls {
            path: "/work".into(),
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::Entries(entries)) = session.recv().1 else {
        panic!("expected Entries");
    };
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["a", "alpha.txt", "beta.txt", "link.txt"]);
    assert_eq!(entries[0].kind, RuntimeFsFileKind::Directory);
    assert_eq!(entries[2].size, 9);
    assert_eq!(entries[3].kind, RuntimeFsFileKind::Symlink);

    // Mv replace=false rejects existing (-EEXIST = -17)
    session.send(
        18,
        &Msg::FsRequest(RuntimeFsRequest::Mv {
            src: "/work/alpha.txt".into(),
            dst: "/work/beta.txt".into(),
            replace: false,
            as_root: false,
        }),
    );
    assert!(matches!(session.recv().1, Msg::Error { code: -17, .. }));

    // Mv replace=true overwrites
    session.send(
        19,
        &Msg::FsRequest(RuntimeFsRequest::Mv {
            src: "/work/alpha.txt".into(),
            dst: "/work/beta.txt".into(),
            replace: true,
            as_root: false,
        }),
    );
    assert_eq!(session.recv().1, Msg::FsResponse(RuntimeFsResponse::Ok));
    assert_eq!(fs::read(root.join("work/beta.txt")).unwrap(), b"alpha");

    // Rm file, force=true on missing, reject /, recursive=true on tree
    session.send(
        20,
        &Msg::FsRequest(RuntimeFsRequest::Rm {
            path: "/work/beta.txt".into(),
            recursive: false,
            force: false,
            as_root: false,
        }),
    );
    assert_eq!(session.recv().1, Msg::FsResponse(RuntimeFsResponse::Ok));

    session.send(
        21,
        &Msg::FsRequest(RuntimeFsRequest::Rm {
            path: "/work/nonexistent".into(),
            recursive: false,
            force: true,
            as_root: false,
        }),
    );
    assert_eq!(session.recv().1, Msg::FsResponse(RuntimeFsResponse::Ok));

    session.send(
        22,
        &Msg::FsRequest(RuntimeFsRequest::Rm {
            path: "/".into(),
            recursive: true,
            force: true,
            as_root: false,
        }),
    );
    assert!(matches!(session.recv().1, Msg::Error { code: -16, .. }));

    session.send(
        23,
        &Msg::FsRequest(RuntimeFsRequest::Rm {
            path: "/work".into(),
            recursive: true,
            force: false,
            as_root: false,
        }),
    );
    assert_eq!(session.recv().1, Msg::FsResponse(RuntimeFsResponse::Ok));
    assert!(!root.join("work").exists());

    // Path traversal rejected (-EINVAL = -22)
    session.send(
        24,
        &Msg::FsRequest(RuntimeFsRequest::Stat {
            path: "../escape".into(),
            follow_symlinks: true,
            as_root: false,
        }),
    );
    assert!(matches!(session.recv().1, Msg::Error { code: -22, .. }));

    session.finish().expect("clean shutdown");
}

#[test]
fn direct_fs_streaming_write_abort_and_multichunk_read() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let maint = tmp.path().join("run/rvisor/maintenance");
    fs::create_dir_all(&root).unwrap();

    let mut session = FsAgentSession::start(&root, &maint);
    session.handshake();

    // Atomic multi-chunk write (> 256 KiB) with create_parents=true
    let payload: Vec<u8> = (0..(MAX_FS_CHUNK_BYTES + 12_345))
        .map(|i| (i % 251) as u8)
        .collect();
    session.send(
        30,
        &Msg::FsRequest(RuntimeFsRequest::WriteOpen {
            path: "/deep/dir/blob.bin".into(),
            atomic: true,
            mode: 0o640,
            create_parents: true,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 30);
    let Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }) = m else {
        panic!("expected StreamOpened, got {m:?}");
    };

    session.send(
        31,
        &Msg::FsWriteChunk {
            stream_id,
            data: payload[..MAX_FS_CHUNK_BYTES].to_vec(),
            finish: false,
        },
    );
    session.send(
        32,
        &Msg::FsWriteChunk {
            stream_id,
            data: payload[MAX_FS_CHUNK_BYTES..].to_vec(),
            finish: true,
        },
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 32);
    assert_eq!(m, Msg::FsResponse(RuntimeFsResponse::Ok));
    assert_eq!(fs::read(root.join("deep/dir/blob.bin")).unwrap(), payload);

    // Atomic write followed by FsWriteAbort leaves original file untouched and cleans up temp file
    session.send(
        33,
        &Msg::FsRequest(RuntimeFsRequest::WriteOpen {
            path: "/deep/dir/blob.bin".into(),
            atomic: true,
            mode: 0o600,
            create_parents: false,
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::StreamOpened {
        stream_id: abort_id,
    }) = session.recv().1
    else {
        panic!("expected StreamOpened for abort test");
    };
    session.send(
        34,
        &Msg::FsWriteChunk {
            stream_id: abort_id,
            data: b"corrupted".to_vec(),
            finish: false,
        },
    );
    session.send(
        35,
        &Msg::FsWriteAbort {
            stream_id: abort_id,
        },
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 35);
    assert_eq!(m, Msg::FsResponse(RuntimeFsResponse::Ok));
    assert_eq!(fs::read(root.join("deep/dir/blob.bin")).unwrap(), payload);
    let dir_count = fs::read_dir(root.join("deep/dir")).unwrap().count();
    assert_eq!(dir_count, 1, "atomic temp file must be unlinked on abort");

    // Non-atomic write
    session.send(
        36,
        &Msg::FsRequest(RuntimeFsRequest::WriteOpen {
            path: "/direct.txt".into(),
            atomic: false,
            mode: 0o644,
            create_parents: false,
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::StreamOpened {
        stream_id: direct_id,
    }) = session.recv().1
    else {
        panic!("expected StreamOpened");
    };
    session.send(
        37,
        &Msg::FsWriteChunk {
            stream_id: direct_id,
            data: b"direct-write".to_vec(),
            finish: true,
        },
    );
    assert_eq!(session.recv().1, Msg::FsResponse(RuntimeFsResponse::Ok));
    assert_eq!(fs::read(root.join("direct.txt")).unwrap(), b"direct-write");

    // Full multi-chunk Read (> 256 KiB)
    session.send(
        40,
        &Msg::FsRequest(RuntimeFsRequest::Read {
            path: "/deep/dir/blob.bin".into(),
            offset: 0,
            max_bytes: 0,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 40);
    let Msg::FsResponse(RuntimeFsResponse::StreamOpened {
        stream_id: read_sid,
    }) = m
    else {
        panic!("expected StreamOpened");
    };
    let mut got = Vec::new();
    let mut chunks = 0usize;
    loop {
        let (ch_hdr, ch_msg) = session.recv();
        assert_eq!(ch_hdr.correlation_id, 40);
        let Msg::FsDataChunk {
            stream_id,
            data,
            eof,
        } = ch_msg
        else {
            panic!("expected FsDataChunk, got {ch_msg:?}");
        };
        assert_eq!(stream_id, read_sid);
        assert!(data.len() <= MAX_FS_CHUNK_BYTES);
        got.extend_from_slice(&data);
        chunks += 1;
        if eof {
            break;
        }
    }
    assert!(chunks >= 2, "expected multiple chunks for >256 KiB file");
    assert_eq!(got, payload);

    // Read with offset + max_bytes slice
    session.send(
        41,
        &Msg::FsRequest(RuntimeFsRequest::Read {
            path: "/deep/dir/blob.bin".into(),
            offset: 1000,
            max_bytes: 256,
            as_root: false,
        }),
    );
    let Msg::FsResponse(RuntimeFsResponse::StreamOpened {
        stream_id: slice_sid,
    }) = session.recv().1
    else {
        panic!("expected StreamOpened");
    };
    let (ch_hdr, ch_msg) = session.recv();
    assert_eq!(ch_hdr.correlation_id, 41);
    assert_eq!(
        ch_msg,
        Msg::FsDataChunk {
            stream_id: slice_sid,
            data: payload[1000..1256].to_vec(),
            eof: true,
        }
    );

    session.finish().expect("clean shutdown");
}

fn recv_watch_event_matching(
    session: &mut FsAgentSession,
    deadline: Instant,
    pred: impl Fn(&RuntimeFsWatchEvent) -> bool,
) -> RuntimeFsWatchEvent {
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for watch event"
        );
        let (hdr, msg) = session.recv();
        assert_eq!(hdr.correlation_id, 0);
        if let Msg::FsWatchEvent(ev) = msg
            && pred(&ev)
        {
            return ev;
        }
    }
}

#[test]
fn direct_fs_watch_non_recursive_recursive_and_close() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let maint = tmp.path().join("run/rvisor/maintenance");
    fs::create_dir_all(root.join("watch_dir")).unwrap();

    let mut session = FsAgentSession::start(&root, &maint);
    session.handshake();

    // Open recursive watch
    session.send(
        50,
        &Msg::FsRequest(RuntimeFsRequest::WatchOpen {
            path: "/watch_dir".into(),
            recursive: true,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 50);
    let Msg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id }) = m else {
        panic!("expected WatchOpened, got {m:?}");
    };

    let deadline = Instant::now() + Duration::from_secs(5);

    // Create, modify, rename, delete
    fs::write(root.join("watch_dir/f1.txt"), b"one").unwrap();
    let ev_create = recv_watch_event_matching(&mut session, deadline, |e| {
        e.watch_id == watch_id
            && e.kind == RuntimeFsWatchEventKind::Created
            && e.path == "/watch_dir/f1.txt"
    });

    fs::write(root.join("watch_dir/f1.txt"), b"two").unwrap();
    let ev_mod = recv_watch_event_matching(&mut session, deadline, |e| {
        e.watch_id == watch_id
            && e.kind == RuntimeFsWatchEventKind::Modified
            && e.path == "/watch_dir/f1.txt"
    });
    assert!(ev_mod.seq > ev_create.seq);

    fs::rename(root.join("watch_dir/f1.txt"), root.join("watch_dir/f2.txt")).unwrap();
    let ev_rename = recv_watch_event_matching(&mut session, deadline, |e| {
        e.watch_id == watch_id
            && e.kind == RuntimeFsWatchEventKind::Renamed
            && e.path == "/watch_dir/f2.txt"
            && e.old_path.as_deref() == Some("/watch_dir/f1.txt")
    });
    assert!(ev_rename.seq > ev_mod.seq);

    fs::remove_file(root.join("watch_dir/f2.txt")).unwrap();
    let ev_del = recv_watch_event_matching(&mut session, deadline, |e| {
        e.watch_id == watch_id
            && e.kind == RuntimeFsWatchEventKind::Deleted
            && e.path == "/watch_dir/f2.txt"
    });
    assert!(ev_del.seq > ev_rename.seq);

    // Recursive nested directory creation + child file
    fs::create_dir(root.join("watch_dir/nested")).unwrap();
    let _ev_dir = recv_watch_event_matching(&mut session, deadline, |e| {
        e.watch_id == watch_id
            && e.kind == RuntimeFsWatchEventKind::Created
            && e.path == "/watch_dir/nested"
            && e.is_dir
    });
    thread::sleep(Duration::from_millis(50));
    fs::write(root.join("watch_dir/nested/deep.txt"), b"ok").unwrap();
    let ev_deep = recv_watch_event_matching(&mut session, deadline, |e| {
        e.watch_id == watch_id
            && e.kind == RuntimeFsWatchEventKind::Created
            && e.path == "/watch_dir/nested/deep.txt"
    });
    assert!(ev_deep.seq > ev_del.seq);

    // Close watch
    session.send(51, &Msg::FsWatchClose { watch_id });
    loop {
        let (hdr, msg) = session.recv();
        if hdr.correlation_id == 51 {
            assert_eq!(msg, Msg::FsResponse(RuntimeFsResponse::Ok));
            break;
        }
        assert_eq!(hdr.correlation_id, 0);
        assert!(matches!(msg, Msg::FsWatchEvent(_)));
    }

    // Closing again returns -ENOENT
    session.send(52, &Msg::FsWatchClose { watch_id });
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 52);
    assert!(matches!(m, Msg::Error { code: -2, .. }));

    session.finish().expect("clean shutdown");
}

#[test]
fn notify_maintenance_writes_parseable_file_with_optional_reason() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let maint = tmp.path().join("run/rvisor/maintenance");
    fs::create_dir_all(&root).unwrap();

    let mut session = FsAgentSession::start(&root, &maint);
    session.handshake();

    // 4-token notice with reason
    session.send(
        60,
        &Msg::NotifyMaintenance(RuntimeMaintenanceNotice {
            id: "maint-drain-1".into(),
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 5_000,
            reason: Some("quota_exhausted".into()),
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 60);
    assert_eq!(m, Msg::NotifyMaintenanceAck);

    let raw = fs::read_to_string(&maint).unwrap();
    assert_eq!(raw, "maint-drain-1 terminate 5000 quota_exhausted\n");
    let parsed = parse_maintenance(&raw, &maint).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].id, "maint-drain-1");
    assert_eq!(parsed[0].kind, MaintenanceKind::Terminate);
    assert_eq!(parsed[0].remaining_ms, 5_000);
    assert_eq!(parsed[0].reason.as_deref(), Some("quota_exhausted"));

    // 3-token notice without reason overwrites atomically
    session.send(
        61,
        &Msg::NotifyMaintenance(RuntimeMaintenanceNotice {
            id: "maint-mig-2".into(),
            kind: RuntimeMaintenanceKind::Migrate,
            grace_ms: 15_000,
            reason: None,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 61);
    assert_eq!(m, Msg::NotifyMaintenanceAck);

    let raw2 = fs::read_to_string(&maint).unwrap();
    assert_eq!(raw2, "maint-mig-2 migrate 15000\n");
    let parsed2 = parse_maintenance(&raw2, &maint).unwrap();
    assert_eq!(parsed2.len(), 1);
    assert_eq!(parsed2[0].id, "maint-mig-2");
    assert_eq!(parsed2[0].kind, MaintenanceKind::Migrate);
    assert_eq!(parsed2[0].remaining_ms, 15_000);
    assert_eq!(parsed2[0].reason, None);

    session.finish().expect("clean shutdown");
}

#[test]
fn direct_fs_watch_non_recursive_quiesce_silence_and_clean_eof() {
    use rvisor_protocol::LifecycleEvent;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let maint = tmp.path().join("run/rvisor/maintenance");
    fs::create_dir_all(root.join("dir/sub")).unwrap();

    let mut session = FsAgentSession::start(&root, &maint);
    session.handshake();

    // Non-recursive watch on /dir: direct children emit events, nested sub/ files do not.
    session.send(
        70,
        &Msg::FsRequest(RuntimeFsRequest::WatchOpen {
            path: "/dir".into(),
            recursive: false,
            as_root: false,
        }),
    );
    let (h, m) = session.recv();
    assert_eq!(h.correlation_id, 70);
    let Msg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id }) = m else {
        panic!("expected WatchOpened, got {m:?}");
    };

    fs::write(root.join("dir/sub/ignored.txt"), b"nested").unwrap();
    fs::write(root.join("dir/top.txt"), b"top").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for top.txt");
        let (hdr, msg) = session.recv();
        assert_eq!(hdr.correlation_id, 0);
        let Msg::FsWatchEvent(ev) = msg else {
            panic!("expected FsWatchEvent, got {msg:?}");
        };
        assert_eq!(ev.watch_id, watch_id);
        assert_ne!(
            ev.path, "/dir/sub/ignored.txt",
            "non-recursive watch must not emit events for nested subdir files"
        );
        if ev.kind == RuntimeFsWatchEventKind::Created && ev.path == "/dir/top.txt" {
            break;
        }
    }

    // Quiesce must silence unsolicited FsWatchEvent frames after Quiesced until Lifecycle.
    session.send(
        71,
        &Msg::Quiesce {
            operation_id: 901,
            timeout_ms: 5_000,
        },
    );
    loop {
        let (hdr, msg) = session.recv();
        if hdr.correlation_id == 71 {
            assert_eq!(msg, Msg::Quiesced);
            break;
        }
        assert_eq!(hdr.correlation_id, 0);
        assert!(matches!(msg, Msg::FsWatchEvent(_)));
    }

    // Trigger filesystem mutations while quiesced, then send Lifecycle::Continued.
    // The VERY NEXT frame received MUST be LifecycleAck (zero FsWatchEvents while quiesced).
    fs::write(root.join("dir/during_quiesce.txt"), b"silent").unwrap();
    thread::sleep(Duration::from_millis(40));
    session.send(
        72,
        &Msg::Lifecycle {
            event: LifecycleEvent::Continued,
            operation_id: 901,
            wall_time_unix_ns: 0,
        },
    );
    let (hdr, msg) = session.recv();
    assert_eq!(hdr.correlation_id, 72);
    assert_eq!(msg, Msg::LifecycleAck);

    // Clean EOF while watch is active and events are firing must return Ok(()) without BrokenPipe.
    fs::write(root.join("dir/at_eof.txt"), b"eof").unwrap();
    session.finish().expect("clean EOF with active watch");
}
