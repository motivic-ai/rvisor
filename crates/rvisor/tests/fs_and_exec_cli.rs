#![forbid(unsafe_code)]

//! Mock-API CLI integration tests for `rvisor fs ...` (`#2893`) and `rvisor exec <start|poll|wait|output|kill|stream> ...` (`#2894`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor::json::{JsonValue, parse_json};

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

struct CapturedRequest {
    method: String,
    target: String,
    body: Vec<u8>,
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
                            if let Some((k, v)) = trimmed.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 && reader.read_exact(&mut body).is_err() {
                            continue;
                        }
                        let resp_bytes = handler(CapturedRequest {
                            method,
                            target,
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

#[test]
fn cli_fs_and_exec_handle_end_to_end_against_mock_api() {
    let srv = MockServer::start(|req| {
        match (req.method.as_str(), req.target.as_str()) {
        ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/stat?") => http_json(
            "200 OK",
            r#"{"kind":"regular","size":5,"mode":420,"uid":0,"gid":0,"nlink":1,"ino":1,"atime_ns":1,"mtime_ns":2,"ctime_ns":3}"#,
        ),
        ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/ls?") => http_json(
            "200 OK",
            r#"{"path":"/tmp","entries":[{"name":"f.bin","kind":"regular","ino":1,"size":4,"mode":420,"mtime_ns":2}]}"#,
        ),
        ("POST", "/v1/sandboxes/job-0000000000000001/fs/mkdir") => {
            http_json("200 OK", r#"{"ok":true,"path":"/tmp/d"}"#)
        }
        ("POST", "/v1/sandboxes/job-0000000000000001/fs/mv") => {
            http_json("200 OK", r#"{"ok":true,"path":"/tmp/b"}"#)
        }
        ("DELETE", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs?") => {
            http_json("200 OK", r#"{"deleted":true,"id":"/tmp/b"}"#)
        }
        ("PUT", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/file?") => {
            assert_eq!(req.body, b"\x00\x01\x02\xff");
            http_json("200 OK", r#"{"ok":true,"path":"/tmp/f.bin"}"#)
        }
        ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/file?") => {
            http_bytes("200 OK", "application/octet-stream", b"\x00\x01\x02\xff")
        }
        ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/fs/watch?") => http_bytes(
            "200 OK",
            "application/x-ndjson",
            b"{\"watch_id\":1,\"seq\":1,\"kind\":\"created\",\"path\":\"/tmp/f.bin\",\"is_dir\":false}\n",
        ),
        ("POST", "/v1/sandboxes/job-0000000000000001/exec/start") => {
            http_json("200 OK", r#"{"exec_id":"exec-7","pid":99,"state":"running"}"#)
        }
        ("GET", "/v1/sandboxes/job-0000000000000001/exec/exec-7") => http_json(
            "200 OK",
            r#"{"exec_id":"exec-7","state":"exited","pid":99,"exit_code":0,"stdout_bytes":3,"stderr_bytes":0,"stdout_dropped_bytes":0,"stderr_dropped_bytes":0}"#,
        ),
        ("GET", t) if t.starts_with("/v1/sandboxes/job-0000000000000001/exec/exec-7/output") => {
            http_json(
                "200 OK",
                r#"{"exec_id":"exec-7","stdout":"ok\n","stdout_offset":0,"stdout_next_offset":3,"stderr":"","stderr_offset":0,"stderr_next_offset":0,"done":true}"#,
            )
        }
        ("POST", "/v1/sandboxes/job-0000000000000001/exec/exec-7/kill") => {
            http_json("200 OK", r#"{"exec_id":"exec-7","signaled":true,"signal":15}"#)
        }
        ("GET", "/v1/sandboxes/job-0000000000000001/exec/exec-7/stream") => http_bytes(
            "200 OK",
            "application/x-ndjson",
            b"{\"type\":\"chunk\",\"exec_id\":\"exec-7\",\"stream\":\"stdout\",\"offset\":0,\"data\":\"ok\\n\"}\n{\"type\":\"done\",\"exec_id\":\"exec-7\",\"state\":\"exited\",\"exit_code\":0}\n",
        ),
        _ => http_json("404 Not Found", r#"{"error":"not_found","message":"unknown"}"#),
    }
    });

    let url = srv.url();
    let job = "job-0000000000000001";

    // fs stat --json
    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "fs", "stat", job, "/tmp/f.bin", "--json"])
        .output()
        .expect("fs stat");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(st.get("kind").and_then(JsonValue::as_str), Some("regular"));

    // fs write via stdin (binary bytes) and read via --output
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut child = Command::new(rvisor_bin())
        .args(["--url", &url, "fs", "write", job, "/tmp/f.bin", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fs write");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"\x00\x01\x02\xff")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out_file = tmp.path().join("downloaded.bin");
    let out = Command::new(rvisor_bin())
        .args([
            "--url",
            &url,
            "fs",
            "read",
            job,
            "/tmp/f.bin",
            "--output",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("fs read");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(&out_file).unwrap(), b"\x00\x01\x02\xff");

    // fs watch --json
    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "fs", "watch", job, "/tmp", "--json"])
        .output()
        .expect("fs watch");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ev = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(ev.get("kind").and_then(JsonValue::as_str), Some("created"));

    // exec start / poll / wait / output / kill / stream
    let out = Command::new(rvisor_bin())
        .args([
            "--url", &url, "exec", "start", job, "--detach", "--stream", "--json", "--", "echo",
            "ok",
        ])
        .output()
        .expect("exec start");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let started = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        started.get("exec_id").and_then(JsonValue::as_str),
        Some("exec-7")
    );

    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "exec", "wait", job, "exec-7", "--json"])
        .output()
        .expect("exec wait");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let waited = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        waited.get("state").and_then(JsonValue::as_str),
        Some("exited")
    );

    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "exec", "output", job, "exec-7", "--json"])
        .output()
        .expect("exec output");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out_json = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        out_json.get("stdout").and_then(JsonValue::as_str),
        Some("ok\n")
    );

    let out = Command::new(rvisor_bin())
        .args([
            "--url", &url, "exec", "kill", job, "exec-7", "--signal", "15", "--json",
        ])
        .output()
        .expect("exec kill");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = Command::new(rvisor_bin())
        .args(["--url", &url, "exec", "stream", job, "exec-7"])
        .output()
        .expect("exec stream");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"ok\n");
}
