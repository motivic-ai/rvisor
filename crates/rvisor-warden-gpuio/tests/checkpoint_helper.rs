#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

use rvisor_warden_gpuio::checkpoint_helper::{EXIT_OK, EXIT_USAGE, MAX_STDOUT_LINE_BYTES};

#[cfg(unix)]
use rvisor_warden_gpuio::checkpoint_caller::{
    FRAME_HEADER_LEN, FrameHeader, Request, RequestKind, Response, ResponseBody,
};
#[cfg(unix)]
use rvisor_warden_gpuio::cuda_checkpoint::CuCheckpointState;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor-gpu-checkpoint")
}

#[test]
fn help_lists_subcommands_and_exit_codes() {
    let out = Command::new(bin())
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(out.status.code(), Some(EXIT_OK));
    let text = String::from_utf8(out.stdout).expect("utf8 help");
    for needle in [
        "quiesce", "resume", "serve", "0  ", "1  ", "2  ", "3  ", "4  ",
    ] {
        assert!(text.contains(needle), "help missing `{needle}`:\n{text}");
    }
    assert!(out.stderr.is_empty(), "unexpected stderr");
}

#[test]
fn usage_errors_exit_2_with_single_bounded_stdout_line() {
    for args in [
        vec![],
        vec!["quiesce"],
        vec!["quiesce", "--timeout-ms", "notanumber"],
        vec!["resume", "--map", "bad-uuid"],
        vec!["unknown-subcommand"],
        vec!["bogus\x1b[31m\x07\x08\t\x7f\u{0085}"],
    ] {
        let out = Command::new(bin())
            .args(&args)
            .output()
            .expect("run usage error case");
        assert_eq!(out.status.code(), Some(EXIT_USAGE), "args={args:?}");
        assert!(
            out.stderr.is_empty(),
            "args={args:?} wrote to stderr: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        assert!(stdout.len() <= MAX_STDOUT_LINE_BYTES);
        assert!(stdout.ends_with('\n'));
        let body = stdout.strip_suffix('\n').unwrap();
        assert!(!body.is_empty());
        assert!(
            !body.chars().any(char::is_control),
            "stdout contained control char: {body:?}"
        );
    }
}

#[cfg(unix)]
fn send_and_recv(stream: &mut UnixStream, req: &Request) -> Response {
    let bytes = req.encode().expect("encode request");
    stream.write_all(&bytes).expect("write request");
    let mut hdr_buf = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut frame = vec![0u8; FRAME_HEADER_LEN + hdr.payload_len as usize];
    frame[..FRAME_HEADER_LEN].copy_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        stream
            .read_exact(&mut frame[FRAME_HEADER_LEN..])
            .expect("read payload");
    }
    Response::decode(&frame).expect("decode response")
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_exits_usage_with_single_line() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new("ckpt-non-utf8");
    let mut bad_sock = dir.0.join("missing-dir").into_os_string();
    bad_sock.push(OsStr::from_bytes(b"/sock\xff\x1b\n"));

    let bad = OsStr::from_bytes(b"bogus\xff\x1b\n");
    for args in [
        vec![bad.to_os_string()],
        vec![OsStr::new("quiesce").to_os_string(), bad.to_os_string()],
        vec![
            OsStr::new("serve").to_os_string(),
            OsStr::new("--socket").to_os_string(),
            bad_sock,
            OsStr::new("--scripted").to_os_string(),
            OsStr::new("--once").to_os_string(),
        ],
    ] {
        let out = Command::new(bin())
            .args(&args)
            .output()
            .expect("run non-utf8 arg");
        assert_eq!(out.status.code(), Some(EXIT_USAGE), "args={args:?}");
        assert!(
            out.stderr.is_empty(),
            "non-utf8 arg wrote to stderr: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        assert!(stdout.len() <= MAX_STDOUT_LINE_BYTES);
        assert!(stdout.ends_with('\n'));
        let body = stdout.strip_suffix('\n').unwrap();
        assert!(body.starts_with("usage:"), "unexpected body: {body:?}");
        assert!(
            body.contains("non-UTF-8"),
            "expected non-UTF-8 message, got: {body:?}"
        );
        assert!(
            !body.chars().any(char::is_control),
            "stdout contained control char: {body:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn serve_self_test_and_scripted_once_socket() {
    let self_test = Command::new(bin())
        .args(["serve", "--self-test"])
        .output()
        .expect("run serve --self-test");
    assert_eq!(self_test.status.code(), Some(EXIT_OK));

    let dir = TempDir::new("ckpt-helper-serve");
    let sock = dir.0.join("ckpt.sock");
    let mut child = Reaped(
        Command::new(bin())
            .args(["serve", "--socket"])
            .arg(&sock)
            .args(["--scripted", "--once"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn serve --scripted --once"),
    );

    let mut ready = String::new();
    let stdout = child.0.stdout.take().expect("stdout");
    BufReader::new(stdout).read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "READY");

    let mut stream = UnixStream::connect(&sock).expect("connect");
    let resp = send_and_recv(
        &mut stream,
        &Request {
            seq: 1,
            pid: 77,
            kind: RequestKind::GetState,
        },
    );
    assert_eq!(resp.body, ResponseBody::State(CuCheckpointState::Running));
    drop(stream);

    let status = child.0.wait().expect("wait serve child");
    assert_eq!(status.code(), Some(EXIT_OK));
}
