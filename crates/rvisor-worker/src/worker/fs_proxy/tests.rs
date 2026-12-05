use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    JobId, PROTOCOL_VERSION, RuntimeControlMessage as WardenMsg, RuntimeFsDirEntry,
    RuntimeFsFileKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent,
    RuntimeFsWatchEventKind, WorkerFsOutcome, WorkerMessage,
};
use tempfile::TempDir;

use crate::wire::{
    FrameRead, FrameWriter, WardenFrameReader, read_worker_frame, write_warden_frame,
};

use super::FsClientReader;
use super::session::proxy_fs_session;

impl FsClientReader for TcpStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp");
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).expect("connect client");
    let (server, _) = listener.accept().expect("accept server");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    (client, server)
}

fn spawn_mock_warden<F>(
    dir: &TempDir,
    name: &str,
    handler: F,
) -> (std::path::PathBuf, thread::JoinHandle<()>)
where
    F: FnOnce(&mut std::os::unix::net::UnixStream, &mut WardenFrameReader) + Send + 'static,
{
    let sock_path = dir.path().join(name);
    let listener = UnixListener::bind(&sock_path).expect("bind mock warden unix socket");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept warden client");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = WardenFrameReader::new();
        let FrameRead::Frame(hdr, WardenMsg::Hello { .. }) =
            reader.read_next(&mut stream).expect("read hello")
        else {
            panic!("expected Hello");
        };
        write_warden_frame(
            &mut stream,
            &WardenMsg::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            },
            hdr.correlation_id,
        )
        .expect("write HelloAck");
        handler(&mut stream, &mut reader);
    });
    (sock_path, handle)
}

#[test]
fn proxy_unary_stat_ls_mkdir_rm_mv_and_error() {
    let dir = TempDir::new().expect("tempdir");
    let job_id = JobId::new(1, 77);
    let shutdown = Arc::new(AtomicBool::new(false));
    let ok_placement = || Ok(());

    let cases: Vec<(RuntimeFsRequest, WardenMsg, WorkerFsOutcome)> = vec![
        (
            RuntimeFsRequest::Stat {
                path: "/app/main.rs".into(),
                follow_symlinks: true,
                as_root: false,
            },
            WardenMsg::FsResponse(RuntimeFsResponse::Stat(RuntimeFsStat {
                kind: RuntimeFsFileKind::Regular,
                size: 512,
                mode: 0o644,
                uid: 0,
                gid: 0,
                nlink: 1,
                ino: 9,
                atime_ns: 1,
                mtime_ns: 2,
                ctime_ns: 3,
                symlink_target: None,
            })),
            WorkerFsOutcome::Response(RuntimeFsResponse::Stat(RuntimeFsStat {
                kind: RuntimeFsFileKind::Regular,
                size: 512,
                mode: 0o644,
                uid: 0,
                gid: 0,
                nlink: 1,
                ino: 9,
                atime_ns: 1,
                mtime_ns: 2,
                ctime_ns: 3,
                symlink_target: None,
            })),
        ),
        (
            RuntimeFsRequest::Ls {
                path: "/app".into(),
                as_root: false,
            },
            WardenMsg::FsResponse(RuntimeFsResponse::Entries(vec![RuntimeFsDirEntry {
                name: "main.rs".into(),
                kind: RuntimeFsFileKind::Regular,
                ino: 9,
                size: 512,
                mode: 0o644,
                mtime_ns: 2,
            }])),
            WorkerFsOutcome::Response(RuntimeFsResponse::Entries(vec![RuntimeFsDirEntry {
                name: "main.rs".into(),
                kind: RuntimeFsFileKind::Regular,
                ino: 9,
                size: 512,
                mode: 0o644,
                mtime_ns: 2,
            }])),
        ),
        (
            RuntimeFsRequest::Mkdir {
                path: "/app/sub".into(),
                mode: 0o755,
                parents: true,
                as_root: false,
            },
            WardenMsg::FsResponse(RuntimeFsResponse::Ok),
            WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
        ),
        (
            RuntimeFsRequest::Rm {
                path: "/app/sub".into(),
                recursive: true,
                force: false,
                as_root: false,
            },
            WardenMsg::FsResponse(RuntimeFsResponse::Ok),
            WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
        ),
        (
            RuntimeFsRequest::Mv {
                src: "/app/a".into(),
                dst: "/app/b".into(),
                replace: true,
                as_root: false,
            },
            WardenMsg::FsResponse(RuntimeFsResponse::Ok),
            WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
        ),
        (
            RuntimeFsRequest::Stat {
                path: "/missing".into(),
                follow_symlinks: true,
                as_root: false,
            },
            WardenMsg::Error {
                code: -2,
                message: "no such file".into(),
            },
            WorkerFsOutcome::Error {
                code: -2,
                message: "no such file".into(),
            },
        ),
    ];

    for (idx, (req, warden_reply, expected_outcome)) in cases.into_iter().enumerate() {
        let req_expected = req.clone();
        let (sock_path, warden_handle) =
            spawn_mock_warden(&dir, &format!("unary-{idx}.sock"), move |stream, reader| {
                let FrameRead::Frame(hdr, WardenMsg::FsRequest(got)) =
                    reader.read_next(stream).expect("read FsRequest")
                else {
                    panic!("expected FsRequest");
                };
                assert_eq!(got, req_expected);
                write_warden_frame(stream, &warden_reply, hdr.correlation_id)
                    .expect("write warden reply");
            });

        let (mut client_stream, server_stream) = tcp_pair();
        let server_write = server_stream.try_clone().unwrap();
        let writer = FrameWriter::with_protocol_version(server_write, PROTOCOL_VERSION);

        proxy_fs_session(
            &sock_path,
            job_id,
            req,
            42 + idx as u64,
            &writer,
            server_stream,
            &shutdown,
            &ok_placement,
            None,
        );

        let (hdr, msg) = read_worker_frame(&mut client_stream)
            .expect("read worker reply")
            .expect("expected reply frame");
        assert_eq!(hdr.correlation_id, 42 + idx as u64);
        match msg {
            WorkerMessage::FsResponse(resp) => {
                assert_eq!(resp.job_id, job_id);
                assert_eq!(resp.outcome, expected_outcome);
            }
            other => panic!("unexpected reply: {other:?}"),
        }
        warden_handle.join().unwrap();
    }
}

#[test]
fn proxy_streaming_read_chunks() {
    let dir = TempDir::new().expect("tempdir");
    let job_id = JobId::new(1, 88);
    let shutdown = Arc::new(AtomicBool::new(false));
    let ok_placement = || Ok(());

    let (sock_path, warden_handle) = spawn_mock_warden(&dir, "read.sock", move |stream, reader| {
        let FrameRead::Frame(hdr, WardenMsg::FsRequest(RuntimeFsRequest::Read { path, .. })) =
            reader.read_next(stream).expect("read FsRequest")
        else {
            panic!("expected Read");
        };
        assert_eq!(path, "/data.bin");
        write_warden_frame(
            stream,
            &WardenMsg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 7 }),
            hdr.correlation_id,
        )
        .unwrap();
        write_warden_frame(
            stream,
            &WardenMsg::FsDataChunk {
                stream_id: 7,
                data: b"hello ".to_vec(),
                eof: false,
            },
            0,
        )
        .unwrap();
        write_warden_frame(
            stream,
            &WardenMsg::FsDataChunk {
                stream_id: 7,
                data: b"world".to_vec(),
                eof: true,
            },
            0,
        )
        .unwrap();
    });

    let (mut client_stream, server_stream) = tcp_pair();
    let server_write = server_stream.try_clone().unwrap();
    let writer = FrameWriter::with_protocol_version(server_write, PROTOCOL_VERSION);

    proxy_fs_session(
        &sock_path,
        job_id,
        RuntimeFsRequest::Read {
            path: "/data.bin".into(),
            offset: 0,
            max_bytes: 0,
            as_root: false,
        },
        10,
        &writer,
        server_stream,
        &shutdown,
        &ok_placement,
        None,
    );

    let (_, first) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        first,
        WorkerMessage::FsResponse(rvisor_protocol::WorkerFsResponse {
            job_id,
            outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id: 7 }),
        })
    );
    let (_, c1) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        c1,
        WorkerMessage::FsDataChunk {
            stream_id: 7,
            data: b"hello ".to_vec(),
            eof: false,
        }
    );
    let (_, c2) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        c2,
        WorkerMessage::FsDataChunk {
            stream_id: 7,
            data: b"world".to_vec(),
            eof: true,
        }
    );
    warden_handle.join().unwrap();
}

#[test]
fn proxy_streaming_write_chunks() {
    let dir = TempDir::new().expect("tempdir");
    let job_id = JobId::new(1, 89);
    let shutdown = Arc::new(AtomicBool::new(false));

    let (sock_path, warden_handle) =
        spawn_mock_warden(&dir, "write.sock", move |stream, reader| {
            let FrameRead::Frame(
                hdr,
                WardenMsg::FsRequest(RuntimeFsRequest::WriteOpen { path, .. }),
            ) = reader.read_next(stream).expect("read WriteOpen")
            else {
                panic!("expected WriteOpen");
            };
            assert_eq!(path, "/out.bin");
            write_warden_frame(
                stream,
                &WardenMsg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 11 }),
                hdr.correlation_id,
            )
            .unwrap();

            let mut received = Vec::new();
            let final_corr = loop {
                match reader.read_next(stream).expect("read write chunk") {
                    FrameRead::Frame(
                        chdr,
                        WardenMsg::FsWriteChunk {
                            stream_id: 11,
                            data,
                            finish,
                        },
                    ) => {
                        received.extend_from_slice(&data);
                        if finish {
                            break chdr.correlation_id;
                        }
                    }
                    other => panic!("unexpected warden frame: {other:?}"),
                }
            };
            assert_eq!(received, b"part1-part2");
            write_warden_frame(
                stream,
                &WardenMsg::FsResponse(RuntimeFsResponse::Ok),
                final_corr,
            )
            .unwrap();
        });

    let (mut client_stream, server_stream) = tcp_pair();
    let server_write = server_stream.try_clone().unwrap();
    let writer = FrameWriter::with_protocol_version(server_write, PROTOCOL_VERSION);
    let proxy_shutdown = Arc::clone(&shutdown);

    let proxy_handle = thread::spawn(move || {
        let ok_placement = || Ok(());
        proxy_fs_session(
            &sock_path,
            job_id,
            RuntimeFsRequest::WriteOpen {
                path: "/out.bin".into(),
                atomic: true,
                mode: 0o644,
                create_parents: true,
                as_root: false,
            },
            20,
            &writer,
            server_stream,
            &proxy_shutdown,
            &ok_placement,
            None,
        );
    });

    let (_, opened) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        opened,
        WorkerMessage::FsResponse(rvisor_protocol::WorkerFsResponse {
            job_id,
            outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id: 11 }),
        })
    );

    let client_writer =
        FrameWriter::with_protocol_version(client_stream.try_clone().unwrap(), PROTOCOL_VERSION);
    client_writer
        .send_with_version(
            PROTOCOL_VERSION,
            &WorkerMessage::FsWriteChunk {
                stream_id: 11,
                data: b"part1-".to_vec(),
                finish: false,
            },
            20,
        )
        .unwrap();
    client_writer
        .send_with_version(
            PROTOCOL_VERSION,
            &WorkerMessage::FsWriteChunk {
                stream_id: 11,
                data: b"part2".to_vec(),
                finish: true,
            },
            20,
        )
        .unwrap();

    let (_, committed) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        committed,
        WorkerMessage::FsResponse(rvisor_protocol::WorkerFsResponse {
            job_id,
            outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
        })
    );
    proxy_handle.join().unwrap();
    warden_handle.join().unwrap();
}

#[test]
fn proxy_watch_events_and_close() {
    let dir = TempDir::new().expect("tempdir");
    let job_id = JobId::new(1, 90);
    let shutdown = Arc::new(AtomicBool::new(false));

    let expected_event = RuntimeFsWatchEvent {
        watch_id: 5,
        seq: 1,
        kind: RuntimeFsWatchEventKind::Created,
        path: "/workspace/new.txt".into(),
        old_path: None,
        is_dir: false,
    };
    let warden_event = expected_event.clone();

    let (sock_path, warden_handle) =
        spawn_mock_warden(&dir, "watch.sock", move |stream, reader| {
            let FrameRead::Frame(
                hdr,
                WardenMsg::FsRequest(RuntimeFsRequest::WatchOpen { path, .. }),
            ) = reader.read_next(stream).expect("read WatchOpen")
            else {
                panic!("expected WatchOpen");
            };
            assert_eq!(path, "/workspace");
            write_warden_frame(
                stream,
                &WardenMsg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id: 5 }),
                hdr.correlation_id,
            )
            .unwrap();
            write_warden_frame(stream, &WardenMsg::FsWatchEvent(warden_event), 0).unwrap();

            // Wait for FsWatchClose from proxy.
            let FrameRead::Frame(_, WardenMsg::FsWatchClose { watch_id }) =
                reader.read_next(stream).expect("read FsWatchClose")
            else {
                panic!("expected FsWatchClose");
            };
            assert_eq!(watch_id, 5);
        });

    let (mut client_stream, server_stream) = tcp_pair();
    let server_write = server_stream.try_clone().unwrap();
    let writer = FrameWriter::with_protocol_version(server_write, PROTOCOL_VERSION);
    let proxy_shutdown = Arc::clone(&shutdown);

    let proxy_handle = thread::spawn(move || {
        let ok_placement = || Ok(());
        proxy_fs_session(
            &sock_path,
            job_id,
            RuntimeFsRequest::WatchOpen {
                path: "/workspace".into(),
                recursive: true,
                as_root: false,
            },
            30,
            &writer,
            server_stream,
            &proxy_shutdown,
            &ok_placement,
            None,
        );
    });

    let (_, opened) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        opened,
        WorkerMessage::FsResponse(rvisor_protocol::WorkerFsResponse {
            job_id,
            outcome: WorkerFsOutcome::Response(RuntimeFsResponse::WatchOpened { watch_id: 5 }),
        })
    );
    let (_, ev) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(ev, WorkerMessage::FsWatchEvent(expected_event));

    let client_writer =
        FrameWriter::with_protocol_version(client_stream.try_clone().unwrap(), PROTOCOL_VERSION);
    client_writer
        .send_with_version(
            PROTOCOL_VERSION,
            &WorkerMessage::FsWatchClose { watch_id: 5 },
            30,
        )
        .unwrap();

    proxy_handle.join().unwrap();
    warden_handle.join().unwrap();
}

#[test]
fn proxy_write_stream_preserves_midstream_enospc_error() {
    let dir = TempDir::new().expect("tempdir");
    let job_id = JobId::new(1, 91);
    let shutdown = Arc::new(AtomicBool::new(false));

    let (sock_path, warden_handle) =
        spawn_mock_warden(&dir, "write-enospc.sock", |stream, reader| {
            let FrameRead::Frame(
                hdr,
                WardenMsg::FsRequest(RuntimeFsRequest::WriteOpen { path, .. }),
            ) = reader.read_next(stream).expect("read WriteOpen")
            else {
                panic!("expected WriteOpen");
            };
            assert_eq!(path, "/full.bin");
            write_warden_frame(
                stream,
                &WardenMsg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id: 21 }),
                hdr.correlation_id,
            )
            .unwrap();

            // Simulate rvisor-guest behavior: chunk 1 fails with -28 ENOSPC and
            // closes the stream; if a second chunk arrives it elicits -2 ENOENT.
            let FrameRead::Frame(
                ch1_hdr,
                WardenMsg::FsWriteChunk {
                    stream_id: 21,
                    finish: false,
                    ..
                },
            ) = reader.read_next(stream).expect("read chunk 1")
            else {
                panic!("expected first write chunk");
            };
            write_warden_frame(
                stream,
                &WardenMsg::Error {
                    code: -28,
                    message: "no space left on device".into(),
                },
                ch1_hdr.correlation_id,
            )
            .unwrap();

            // If the proxy already sent chunk 2 before draining chunk 1's error,
            // reply with -2 "unknown write stream" just like rvisor-guest does.
            if let Ok(FrameRead::Frame(ch2_hdr, WardenMsg::FsWriteChunk { .. })) =
                reader.read_next(stream)
            {
                let _ = write_warden_frame(
                    stream,
                    &WardenMsg::Error {
                        code: -2,
                        message: "unknown write stream 21".into(),
                    },
                    ch2_hdr.correlation_id,
                );
            }
        });

    let (mut client_stream, server_stream) = tcp_pair();
    let server_write = server_stream.try_clone().unwrap();
    let writer = FrameWriter::with_protocol_version(server_write, PROTOCOL_VERSION);
    let proxy_shutdown = Arc::clone(&shutdown);

    let proxy_handle = thread::spawn(move || {
        let ok_placement = || Ok(());
        proxy_fs_session(
            &sock_path,
            job_id,
            RuntimeFsRequest::WriteOpen {
                path: "/full.bin".into(),
                atomic: true,
                mode: 0o644,
                create_parents: false,
                as_root: false,
            },
            40,
            &writer,
            server_stream,
            &proxy_shutdown,
            &ok_placement,
            None,
        );
    });

    let (_, opened) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        opened,
        WorkerMessage::FsResponse(rvisor_protocol::WorkerFsResponse {
            job_id,
            outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id: 21 }),
        })
    );

    let client_writer =
        FrameWriter::with_protocol_version(client_stream.try_clone().unwrap(), PROTOCOL_VERSION);
    let _ = client_writer.send_with_version(
        PROTOCOL_VERSION,
        &WorkerMessage::FsWriteChunk {
            stream_id: 21,
            data: b"chunk1".to_vec(),
            finish: false,
        },
        40,
    );
    let _ = client_writer.send_with_version(
        PROTOCOL_VERSION,
        &WorkerMessage::FsWriteChunk {
            stream_id: 21,
            data: b"chunk2".to_vec(),
            finish: true,
        },
        40,
    );

    let (_, err_reply) = read_worker_frame(&mut client_stream).unwrap().unwrap();
    assert_eq!(
        err_reply,
        WorkerMessage::FsResponse(rvisor_protocol::WorkerFsResponse {
            job_id,
            outcome: WorkerFsOutcome::Error {
                code: -28,
                message: "no space left on device".into(),
            },
        })
    );

    proxy_handle.join().unwrap();
    warden_handle.join().unwrap();
}
