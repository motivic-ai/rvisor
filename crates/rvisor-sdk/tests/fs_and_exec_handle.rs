#![forbid(unsafe_code)]

//! Mock-HTTP integration tests for direct sandbox filesystem (`#2893`) and unified `ExecHandle` (`#2894`).

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::parse_json;
use rvisor_sdk::{
    Client, Error, ExecOutputRequest, ExecStartRequest, ExecStateKind, ExecStreamEvent,
    ExecStreamKind, FsFileKind, FsLsOptions, FsMkdirRequest, FsMvRequest, FsReadOptions,
    FsRmOptions, FsStatOptions, FsWatchEventKind, FsWatchOptions, FsWriteOptions,
    MAX_EXEC_BUFFER_BYTES, MAX_FS_PATH_BYTES, parse_job_id,
};

struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(CapturedRequest) -> Vec<u8> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let mut parts = req_line.trim_end().splitn(3, ' ');
                        let method = parts.next().unwrap_or("").to_owned();
                        let target = parts.next().unwrap_or("").to_owned();
                        let mut headers = Vec::new();
                        let mut content_length = 0usize;
                        loop {
                            let mut hline = String::new();
                            if reader.read_line(&mut hline).unwrap_or(0) == 0 {
                                break;
                            }
                            let trimmed = hline.trim_end_matches(['\r', '\n']);
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':') {
                                let k = k.trim().to_owned();
                                let v = v.trim().to_owned();
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_length = v.parse().unwrap_or(0);
                                }
                                headers.push((k, v));
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 && reader.read_exact(&mut body).is_err() {
                            continue;
                        }
                        let resp_bytes = handler(CapturedRequest {
                            method,
                            target,
                            headers,
                            body,
                        });
                        let _ = reader.get_mut().write_all(&resp_bytes);
                        let _ = reader.get_mut().flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn http_json(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn http_bytes(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn http_chunked(content_type: &str, chunks: &[&[u8]]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    for chunk in chunks {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

#[test]
fn fs_crud_raw_binary_and_watch_streams() {
    let all_bytes: Vec<u8> = (0u8..=255u8).collect();
    let expected_bytes = all_bytes.clone();

    let server = MockServer::start(
        move |req| match (req.method.as_str(), req.target.as_str()) {
            ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/stat?") => {
                assert!(t.contains("path=%2Fworkspace%2Fhello%20world.txt"));
                assert!(t.contains("follow_symlinks=true"));
                assert!(t.contains("as_root=true"));
                http_json(
                    "200 OK",
                    r#"{"kind":"regular","size":256,"mode":420,"uid":0,"gid":0,"nlink":1,"ino":99,"atime_ns":1,"mtime_ns":2,"ctime_ns":3}"#,
                )
            }
            ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/ls?") => {
                assert!(t.contains("path=%2Fworkspace"));
                http_json(
                    "200 OK",
                    r#"{"path":"/workspace","entries":[{"name":"a.bin","kind":"regular","ino":11,"size":256,"mode":420,"mtime_ns":10}]}"#,
                )
            }
            ("POST", "/v1/sandboxes/job-0000000000000001/fs/mkdir") => {
                let val = parse_json(std::str::from_utf8(&req.body).unwrap()).unwrap();
                assert_eq!(
                    val.get("path").and_then(|v| v.as_str()),
                    Some("/workspace/sub")
                );
                assert_eq!(val.get("mode").and_then(|v| v.as_u64()), Some(0o750));
                assert_eq!(val.get("parents").and_then(|v| v.as_bool()), Some(true));
                assert_eq!(val.get("as_root").and_then(|v| v.as_bool()), Some(true));
                http_json("200 OK", r#"{"ok":true,"path":"/workspace/sub"}"#)
            }
            ("POST", "/v1/sandboxes/job-0000000000000001/fs/mv") => {
                let val = parse_json(std::str::from_utf8(&req.body).unwrap()).unwrap();
                assert_eq!(val.get("src").and_then(|v| v.as_str()), Some("/a"));
                assert_eq!(val.get("dst").and_then(|v| v.as_str()), Some("/b"));
                assert_eq!(val.get("replace").and_then(|v| v.as_bool()), Some(true));
                http_json("200 OK", r#"{"ok":true,"path":"/b"}"#)
            }
            ("DELETE", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs?") => {
                assert!(t.contains("path=%2Fworkspace%2Fsub"));
                assert!(t.contains("recursive=true"));
                assert!(t.contains("force=true"));
                http_json("200 OK", r#"{"deleted":true,"id":"/workspace/sub"}"#)
            }
            ("PUT", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/file?") => {
                assert_eq!(req.header("content-type"), Some("application/octet-stream"));
                assert!(t.contains("path=%2Fworkspace%2Fa.bin"));
                assert!(t.contains("atomic=true"));
                assert!(t.contains("mode=384"));
                assert!(t.contains("create_parents=true"));
                assert_eq!(req.body, expected_bytes);
                http_json("200 OK", r#"{"ok":true,"path":"/workspace/a.bin"}"#)
            }
            ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/file?") => {
                assert_eq!(req.header("accept"), Some("application/octet-stream"));
                assert!(t.contains("offset=4"));
                assert!(t.contains("max_bytes=8"));
                http_bytes("200 OK", "application/octet-stream", &expected_bytes[4..12])
            }
            ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/watch?") => {
                if t.contains("path=%2Fbad-utf8") {
                    http_bytes("200 OK", "application/x-ndjson", b"\xff\xfe\n")
                } else if t.contains("recursive=true") {
                    // Chunked SSE with comments, blank lines, and trailing line without newline.
                    http_chunked(
                        "text/event-stream",
                        &[
                            b": keepalive\n\n",
                            b"data: {\"watch_id\":1,\"seq\":1,\"kind\":\"created\",\"path\":\"/w/a\",\"is_dir\":false}\n\n",
                            b"data: {\"watch_id\":1,\"seq\":2,\"kind\":\"renamed\",\"path\":\"/w/b\",\"old_path\":\"/w/a\",\"is_dir\":false}",
                        ],
                    )
                } else {
                    // Plain NDJSON stream.
                    http_chunked(
                        "application/x-ndjson",
                        &[
                            b"{\"watch_id\":2,\"seq\":1,\"kind\":\"modified\",\"path\":\"/w/x\",\"is_dir\":false}\n",
                            b"{\"watch_id\":2,\"seq\":2,\"kind\":\"deleted\",\"path\":\"/w/x\",\"is_dir\":false}\n",
                        ],
                    )
                }
            }
            _ => http_json("404 Not Found", r#"{"error":"not_found","message":"nope"}"#),
        },
    );

    let client = Client::connect(server.url()).unwrap();
    let job_id = parse_job_id("job-0000000000000001").unwrap();
    let fs = client.fs(job_id);

    let stat = fs
        .stat(
            "/workspace/hello world.txt",
            &FsStatOptions {
                follow_symlinks: true,
                as_root: true,
            },
        )
        .unwrap();
    assert_eq!(stat.kind, FsFileKind::Regular);
    assert_eq!(stat.size, 256);

    let ls = fs.ls("/workspace", &FsLsOptions::default()).unwrap();
    assert_eq!(ls.entries.len(), 1);
    assert_eq!(ls.entries[0].name, "a.bin");

    let mk = fs
        .mkdir(
            &FsMkdirRequest::new("/workspace/sub")
                .with_mode(0o750)
                .with_parents(true)
                .with_as_root(true),
        )
        .unwrap();
    assert!(mk.ok);

    let mv = fs
        .mv(&FsMvRequest::new("/a", "/b").with_replace(true))
        .unwrap();
    assert_eq!(mv.path, "/b");

    let rm = fs
        .rm(
            "/workspace/sub",
            &FsRmOptions {
                recursive: true,
                force: true,
                as_root: false,
            },
        )
        .unwrap();
    assert!(rm.deleted);

    let wr = fs
        .write(
            "/workspace/a.bin",
            &all_bytes,
            &FsWriteOptions {
                mode: Some(0o600),
                create_parents: true,
                ..FsWriteOptions::default()
            },
        )
        .unwrap();
    assert!(wr.ok);

    let got = fs
        .read(
            "/workspace/a.bin",
            &FsReadOptions {
                offset: Some(4),
                max_bytes: Some(8),
                as_root: false,
            },
        )
        .unwrap();
    assert_eq!(got, &all_bytes[4..12]);

    // SSE watch stream (including trailing event without trailing newline).
    let sse_events: Vec<_> = fs
        .watch(
            "/w",
            &FsWatchOptions {
                recursive: true,
                as_root: false,
            },
        )
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(sse_events.len(), 2);
    assert_eq!(sse_events[0].kind, FsWatchEventKind::Created);
    assert_eq!(sse_events[1].kind, FsWatchEventKind::Renamed);
    assert_eq!(sse_events[1].old_path.as_deref(), Some("/w/a"));

    // NDJSON watch stream.
    let ndjson_events: Vec<_> = fs
        .watch("/w", &FsWatchOptions::default())
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ndjson_events.len(), 2);
    assert_eq!(ndjson_events[0].kind, FsWatchEventKind::Modified);
    assert_eq!(ndjson_events[1].kind, FsWatchEventKind::Deleted);

    // Stream error terminates cleanly: Some(Err(_)) once, then None.
    let mut err_stream = fs.watch("/bad-utf8", &FsWatchOptions::default()).unwrap();
    assert!(matches!(err_stream.next(), Some(Err(Error::Protocol(_)))));
    assert!(err_stream.next().is_none());
}

#[test]
fn exec_handle_lifecycle_stream_and_validation() {
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let poll_calls_bg = Arc::clone(&poll_calls);

    let server = MockServer::start(move |req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/v1/sandboxes/job-0000000000000001/exec/start") => {
            let val = parse_json(std::str::from_utf8(&req.body).unwrap()).unwrap();
            assert_eq!(
                val.get("detached").and_then(|v| v.as_bool()),
                Some(true)
            );
            assert_eq!(val.get("stream").and_then(|v| v.as_bool()), Some(true));
            http_json(
                "200 OK",
                r#"{"exec_id":"exec-42","pid":1234,"state":"running"}"#,
            )
        }
        ("GET", "/v1/sandboxes/job-0000000000000001/exec/exec-42") => {
            let n = poll_calls_bg.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                http_json(
                    "200 OK",
                    r#"{"exec_id":"exec-42","state":"running","pid":1234,"stdout_bytes":6,"stderr_bytes":0,"stdout_dropped_bytes":0,"stderr_dropped_bytes":0}"#,
                )
            } else {
                http_json(
                    "200 OK",
                    r#"{"exec_id":"exec-42","state":"exited","pid":1234,"exit_code":0,"stdout_bytes":12,"stderr_bytes":4,"stdout_dropped_bytes":0,"stderr_dropped_bytes":0}"#,
                )
            }
        }
        ("GET", t)
            if t.starts_with("/v1/sandboxes/job-0000000000000001/exec/exec-42/output") =>
        {
            assert!(t.contains("stdout_offset=6"));
            assert!(t.contains("stderr_offset=0"));
            assert!(t.contains("max_bytes=1024"));
            http_json(
                "200 OK",
                r#"{"exec_id":"exec-42","stdout":"world\n","stdout_offset":6,"stdout_next_offset":12,"stderr":"warn","stderr_offset":0,"stderr_next_offset":4,"done":true}"#,
            )
        }
        ("POST", "/v1/sandboxes/job-0000000000000001/exec/exec-42/kill") => {
            let val = parse_json(std::str::from_utf8(&req.body).unwrap()).unwrap();
            assert_eq!(val.get("signal").and_then(|v| v.as_i64()), Some(15));
            http_json(
                "200 OK",
                r#"{"exec_id":"exec-42","signaled":true,"signal":15}"#,
            )
        }
        ("GET", "/v1/sandboxes/job-0000000000000001/exec/exec-42/stream") => http_chunked(
            "application/x-ndjson",
            &[
                b"{\"type\":\"chunk\",\"exec_id\":\"exec-42\",\"stream\":\"stdout\",\"offset\":0,\"data\":\"hello\\n\"}\n",
                b"data: {\"type\":\"truncated\",\"exec_id\":\"exec-42\",\"stream\":\"stderr\",\"dropped_until\":128}\n",
                b"{\"type\":\"done\",\"exec_id\":\"exec-42\",\"state\":\"exited\",\"exit_code\":0}",
            ],
        ),
        ("GET", "/v1/sandboxes/job-0000000000000001/exec/exec-missing") => {
            http_json("404 Not Found", r#"{"error":"not_found","message":"unknown exec"}"#)
        }
        _ => http_json("503 Service Unavailable", r#"{"error":"exec_busy","message":"saturated"}"#),
    }
    });

    let client = Client::connect(server.url()).unwrap();
    let job_id = parse_job_id("job-0000000000000001").unwrap();
    let sb = client.sandbox(job_id);

    let handle = sb
        .exec_start(
            &ExecStartRequest::new(["sh", "-c", "echo hello"])
                .with_detached(true)
                .with_stream(true)
                .with_workdir("/workspace")
                .with_env("A", "1")
                .with_max_output_buffer_bytes(65_536),
        )
        .unwrap();
    assert_eq!(handle.exec_id(), "exec-42");
    assert_eq!(handle.pid(), Some(1234));
    assert_eq!(handle.initial_state(), Some(ExecStateKind::Running));

    let waited = handle
        .wait(Duration::from_millis(5), Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(waited.state, ExecStateKind::Exited);
    assert_eq!(waited.exit_code, Some(0));
    assert!(poll_calls.load(Ordering::Relaxed) >= 2);

    let out = handle
        .output(&ExecOutputRequest {
            stdout_offset: Some(6),
            stderr_offset: Some(0),
            max_bytes: Some(1024),
        })
        .unwrap();
    assert_eq!(out.stdout, "world\n");
    assert_eq!(out.stdout_next_offset, 12);
    assert_eq!(out.stderr, "warn");
    assert!(out.done);

    let killed = handle.kill(Some(15)).unwrap();
    assert!(killed.signaled);
    assert_eq!(killed.signal, 15);

    let events: Vec<_> = handle.stream().unwrap().map(Result::unwrap).collect();
    assert_eq!(
        events,
        vec![
            ExecStreamEvent::Chunk {
                exec_id: "exec-42".into(),
                stream: ExecStreamKind::Stdout,
                offset: 0,
                data: "hello\n".into(),
            },
            ExecStreamEvent::Truncated {
                exec_id: "exec-42".into(),
                stream: ExecStreamKind::Stderr,
                dropped_until: 128,
            },
            ExecStreamEvent::Done {
                exec_id: "exec-42".into(),
                state: ExecStateKind::Exited,
                exit_code: Some(0),
                signal: None,
                error_code: None,
                error_message: None,
            },
        ]
    );

    // 404 maps to Error::NotFound.
    let missing = client.exec_handle(job_id, "exec-missing").unwrap();
    assert!(matches!(missing.poll(), Err(Error::NotFound { .. })));

    // Client-side validation errors.
    let fs = client.fs(job_id);
    assert!(matches!(
        fs.stat("", &FsStatOptions::default()),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        fs.stat(
            &"/".repeat(MAX_FS_PATH_BYTES + 1),
            &FsStatOptions::default()
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        fs.stat("/a\0b", &FsStatOptions::default()),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.exec_start(job_id, &ExecStartRequest::new(Vec::<String>::new())),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.exec_start(
            job_id,
            &ExecStartRequest::new(["true"])
                .with_max_output_buffer_bytes(MAX_EXEC_BUFFER_BYTES + 1),
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(handle.kill(Some(0)), Err(Error::InvalidInput(_))));
    assert!(matches!(handle.kill(Some(65)), Err(Error::InvalidInput(_))));
    assert!(matches!(
        client.exec_handle(job_id, "../bad"),
        Err(Error::InvalidInput(_))
    ));
}
