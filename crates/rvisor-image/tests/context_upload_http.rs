#![forbid(unsafe_code)]

//! Black-box process tests for the `serve-contexts` example (`--store <dir> --listen <addr>`).
//!
//! Uses only raw `std::net::TcpStream` (no HTTP client crate), fresh temporary directories,
//! port 0, and an RAII child-process drop guard. Synchronisation reads the `listening=<ip:port>`
//! line from stdout (no sleeps).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore, hash_data, hex_encode};
use rvisor_image::format::{
    ImageConfig, ImageDirent, ImageIndex, ImageInode, ImageInodeId, InodeKind,
};
use rvisor_image::json::{JsonValue, push_json_string};

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-image-ctx-http-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn prebuilt_example_bin(exe_name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .map(|ancestor| ancestor.join("examples").join(exe_name))
        .find(|candidate| candidate.is_file())
}

fn build_example_bin(exe_name: &str) -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut build = Command::new(cargo);
    build
        .args([
            "build",
            "--quiet",
            "-p",
            "rvisor-image",
            "--example",
            "serve-contexts",
            "--message-format=json",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    let out = build
        .output()
        .expect("run cargo build --example serve-contexts");
    assert!(
        out.status.success(),
        "cargo build -p rvisor-image --example serve-contexts: {}",
        out.status
    );
    let suffix = format!("/examples/{exe_name}");
    String::from_utf8_lossy(&out.stdout)
        .split('"')
        .find(|s| s.ends_with(&suffix))
        .map(PathBuf::from)
        .expect("cargo reports the built serve-contexts example")
}

/// The example is built here so that `cargo test --test context_upload_http` works on a clean
/// target directory and never runs a stale server. nextest runs every test in its own process
/// after building examples, so there the binary it built is used as it is.
fn serve_contexts_example_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let exe_name = format!("serve-contexts{}", std::env::consts::EXE_SUFFIX);
        if std::env::var_os("NEXTEST").is_some()
            && let Some(bin) = prebuilt_example_bin(&exe_name)
        {
            return bin;
        }
        build_example_bin(&exe_name)
    })
    .clone()
}

struct ServerGuard {
    child: Child,
    addr: SocketAddr,
}

impl ServerGuard {
    fn spawn(store_dir: &Path) -> Self {
        Self::spawn_with_env(store_dir, &[])
    }

    fn spawn_with_env(store_dir: &Path, envs: &[(&str, &str)]) -> Self {
        let bin = serve_contexts_example_bin();
        let mut cmd = Command::new(&bin);
        cmd.arg("--store")
            .arg(store_dir)
            .args(["--listen", "127.0.0.1:0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("spawn `{}`: {e}", bin.display()));

        // Guard the child immediately after spawn so any panic while waiting for `listening=`
        // still terminates and reaps the child process.
        let mut guard = Self {
            child,
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        };

        let stdout = guard.child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .expect("read listening= line from stdout");
        assert!(n > 0, "server exited before printing listening=");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let addr_str = trimmed
            .strip_prefix("listening=")
            .unwrap_or_else(|| panic!("unexpected first stdout line: {trimmed:?}"));
        let addr: SocketAddr = addr_str
            .parse()
            .unwrap_or_else(|e| panic!("invalid listening address {addr_str:?}: {e}"));

        guard.addr = addr;
        guard
    }

    fn connect(&self) -> HttpConn {
        HttpConn::connect(self.addr)
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpConn {
    reader: BufReader<TcpStream>,
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn cpu_us(&self) -> u64 {
        self.header("x-rvisor-cpu-us")
            .expect("missing x-rvisor-cpu-us header")
            .parse::<u64>()
            .expect("x-rvisor-cpu-us must be u64")
    }

    fn store_put_bytes(&self) -> u64 {
        self.header("x-rvisor-store-put-bytes")
            .expect("missing x-rvisor-store-put-bytes header")
            .parse::<u64>()
            .expect("x-rvisor-store-put-bytes must be u64")
    }

    fn json(&self) -> JsonValue {
        JsonValue::parse_bytes(&self.body).unwrap_or_else(|e| {
            panic!(
                "response body is not valid JSON ({e}): {:?}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

impl HttpConn {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect to server");
        stream.set_nodelay(true).expect("set nodelay");
        Self {
            reader: BufReader::new(stream),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) {
        let s = self.reader.get_mut();
        s.write_all(bytes).expect("write request bytes");
        s.flush().expect("flush request bytes");
    }

    fn request(
        &mut self,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> HttpResponse {
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
        let has_cl = extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        let has_te = extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
        if !has_cl && !has_te && (!body.is_empty() || matches!(method, "PUT" | "POST")) {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        self.write_all(req.as_bytes());
        if !body.is_empty() {
            self.write_all(body);
        }
        self.read_response()
    }

    fn read_line_crlf(&mut self) -> io::Result<String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        Ok(line)
    }

    fn read_response(&mut self) -> HttpResponse {
        let status_line = self.read_line_crlf().expect("read status line");
        let mut parts = status_line.splitn(3, ' ');
        assert_eq!(
            parts.next(),
            Some("HTTP/1.1"),
            "bad status line: {status_line}"
        );
        let status: u16 = parts
            .next()
            .expect("missing status code")
            .parse()
            .expect("numeric status code");

        let mut headers = BTreeMap::new();
        loop {
            let line = self.read_line_crlf().expect("read response header");
            if line.is_empty() {
                break;
            }
            let (k, v) = line.split_once(':').expect("header colon");
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }

        let content_len: usize = headers
            .get("content-length")
            .expect("response missing Content-Length")
            .parse()
            .expect("numeric Content-Length");
        let mut body = vec![0u8; content_len];
        self.reader
            .read_exact(&mut body)
            .expect("read response body");

        HttpResponse {
            status,
            headers,
            body,
        }
    }

    fn assert_eof(&mut self) {
        let mut b = [0u8; 1];
        let n = self.reader.read(&mut b).expect("read for EOF check");
        assert_eq!(n, 0, "expected connection to be closed by server");
    }
}

fn encode_chunked(data: &[u8], chunk_size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(chunk_size.max(1)) {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

fn frame_put_files(blobs: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for b in blobs {
        let len = u32::try_from(b.len()).unwrap();
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(b);
    }
    out
}

struct SampleFixture {
    files: Vec<(&'static str, u32, i64, Vec<u8>)>,
    dirs: Vec<(&'static str, u32, i64)>,
    symlinks: Vec<(&'static str, i64, &'static str)>,
}

impl SampleFixture {
    fn new() -> Self {
        let mut large = vec![0u8; 90_000];
        for (i, b) in large.iter_mut().enumerate() {
            *b = ((i * 31 + 17) & 0xff) as u8;
        }
        Self {
            dirs: vec![
                ("empty-dir", 0o750, 1_700_000_001),
                ("src", 0o755, 1_700_000_002),
                ("src/nested", 0o755, 1_700_000_003),
            ],
            files: vec![
                ("empty.txt", 0o644, 1_700_000_010, Vec::new()),
                (
                    "src/main.rs",
                    0o644,
                    1_700_000_011,
                    b"fn main() {}\n".to_vec(),
                ),
                (
                    "src/nested/run.sh",
                    0o755,
                    1_700_000_012,
                    b"#!/bin/sh\necho ok\n".to_vec(),
                ),
                ("assets/caf\u{00e9}.bin", 0o600, 1_700_000_013, large),
            ],
            symlinks: vec![("src/link", 1_700_000_020, "nested/run.sh")],
        }
    }

    fn build_tar(&self) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut out);
            for &(path, mode, mtime) in &self.dirs {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(mode);
                h.set_mtime(mtime as u64);
                h.set_uid(0);
                h.set_gid(0);
                h.set_cksum();
                builder.append_data(&mut h, path, io::empty()).unwrap();
            }
            for (path, mode, mtime, data) in &self.files {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                h.set_mode(*mode);
                h.set_mtime(*mtime as u64);
                h.set_uid(0);
                h.set_gid(0);
                h.set_cksum();
                builder.append_data(&mut h, path, data.as_slice()).unwrap();
            }
            for &(path, mtime, target) in &self.symlinks {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                h.set_mtime(mtime as u64);
                h.set_uid(0);
                h.set_gid(0);
                h.set_cksum();
                builder.append_link(&mut h, path, target).unwrap();
            }
            builder.finish().unwrap();
        }
        out
    }

    fn commit_json(&self) -> Vec<u8> {
        use std::fmt::Write as _;

        let mut out = String::from("{\"entries\":[");
        let mut first = true;
        for &(path, mode, mtime) in &self.dirs {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"path\":");
            push_json_string(&mut out, path);
            let _ = write!(out, ",\"mode\":{mode},\"mtime\":{mtime},\"kind\":\"dir\"}}");
        }
        for (path, mode, mtime, data) in &self.files {
            if !first {
                out.push(',');
            }
            first = false;
            let digest = hex_encode(&hash_data(data).digest);
            out.push_str("{\"path\":");
            push_json_string(&mut out, path);
            let _ = write!(
                out,
                ",\"mode\":{mode},\"mtime\":{mtime},\"kind\":\"file\",\"size\":{},\"digest\":\"{digest}\"}}",
                data.len()
            );
        }
        for &(path, mtime, target) in &self.symlinks {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str("{\"path\":");
            push_json_string(&mut out, path);
            let _ = write!(
                out,
                ",\"mode\":511,\"mtime\":{mtime},\"kind\":\"symlink\",\"target\":"
            );
            push_json_string(&mut out, target);
            out.push('}');
        }
        out.push_str("]}");
        out.into_bytes()
    }

    fn file_digests_hex(&self) -> Vec<String> {
        self.files
            .iter()
            .map(|(_, _, _, data)| hex_encode(&hash_data(data).digest))
            .collect()
    }
}

#[test]
fn digest_and_tar_flows_match_with_headers_and_restart() {
    let dir = TempDir::new("full-flow");
    let store_dir = dir.path().join("store");
    let server = ServerGuard::spawn(&store_dir);
    let fixture = SampleFixture::new();
    let mut conn = server.connect();

    let mut prev_cpu = 0u64;
    let mut track_cpu = |resp: &HttpResponse| {
        let cpu = resp.cpu_us();
        assert!(
            cpu >= prev_cpu,
            "x-rvisor-cpu-us decreased: {cpu} < {prev_cpu}"
        );
        prev_cpu = cpu;
    };

    // 1. Unknown context -> 404 with both headers.
    let unknown_hex = "00".repeat(32);
    let r_404 = conn.request(
        "GET",
        &format!("/v1/contexts/{unknown_hex}/listing"),
        &[],
        &[],
    );
    assert_eq!(r_404.status, 404);
    track_cpu(&r_404);
    assert_eq!(r_404.store_put_bytes(), 0);
    assert!(r_404.json().get_str("error").is_some());

    // 2. Missing check on same keep-alive connection -> all file digests missing.
    let digests = fixture.file_digests_hex();
    let missing_req = format!(
        "{{\"digests\":[{}]}}",
        digests
            .iter()
            .map(|d| format!("\"{d}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let r_miss = conn.request("POST", "/v1/contexts/missing", &[], missing_req.as_bytes());
    assert_eq!(r_miss.status, 200);
    track_cpu(&r_miss);
    assert_eq!(r_miss.store_put_bytes(), 0);
    assert_eq!(
        r_miss.json().get_array("missing").unwrap().len(),
        digests.len()
    );

    // 3. Commit before uploading files -> 409 Conflict with both headers and missing list.
    let commit_body = fixture.commit_json();
    let r_409 = conn.request("POST", "/v1/contexts/commit", &[], &commit_body);
    assert_eq!(r_409.status, 409);
    track_cpu(&r_409);
    assert_eq!(r_409.store_put_bytes(), 0);
    assert_eq!(
        r_409.json().get_array("missing").unwrap().len(),
        digests.len()
    );

    // 4. PUT /v1/contexts/files -> stores blobs, reports positive store-put-bytes.
    let file_slices: Vec<&[u8]> = fixture
        .files
        .iter()
        .map(|(_, _, _, d)| d.as_slice())
        .collect();
    let framed = frame_put_files(&file_slices);
    let r_put = conn.request("PUT", "/v1/contexts/files", &[], &framed);
    assert_eq!(r_put.status, 200);
    track_cpu(&r_put);
    assert!(r_put.store_put_bytes() > 0);
    assert_eq!(
        r_put.json().get("stored").and_then(JsonValue::as_u64),
        Some(fixture.files.len() as u64)
    );

    // 5. Repeat PUT /v1/contexts/files -> 0 newly written bytes.
    let r_put2 = conn.request("PUT", "/v1/contexts/files", &[], &framed);
    assert_eq!(r_put2.status, 200);
    track_cpu(&r_put2);
    assert_eq!(r_put2.store_put_bytes(), 0);

    // 6. Commit succeeds and writes the context index (+ packed small files).
    let r_commit = conn.request("POST", "/v1/contexts/commit", &[], &commit_body);
    assert_eq!(r_commit.status, 200);
    track_cpu(&r_commit);
    assert!(r_commit.store_put_bytes() > 0);
    let ctx_digest = r_commit
        .json()
        .get_str("context")
        .expect("context hex")
        .to_owned();
    assert_eq!(ctx_digest.len(), 64);

    // 7. A repeat commit on a fresh connection reuses the context.
    let r_commit2 = server
        .connect()
        .request("POST", "/v1/contexts/commit", &[], &commit_body);
    assert_eq!(r_commit2.status, 200);
    track_cpu(&r_commit2);
    assert_eq!(r_commit2.store_put_bytes(), 0);
    assert_eq!(
        r_commit2.json().get_str("context"),
        Some(ctx_digest.as_str())
    );

    // 8. Tar packs the two source directories together, writing a new pack and index.
    let tar_bytes = fixture.build_tar();
    let r_tar = conn.request("PUT", "/v1/contexts/tar", &[], &tar_bytes);
    assert_eq!(r_tar.status, 200);
    track_cpu(&r_tar);
    assert!(r_tar.store_put_bytes() > 0);
    let tar_id = r_tar.json().get_str("context").unwrap().to_owned();
    assert_ne!(tar_id, ctx_digest);

    // 9. Zstd-compressed tar upload on the same server returns the exact same context id.
    let zstd_bytes = zstd::stream::encode_all(tar_bytes.as_slice(), 1).expect("zstd encode");
    let r_zstd = conn.request(
        "PUT",
        "/v1/contexts/tar",
        &[("Content-Encoding", "zstd")],
        &zstd_bytes,
    );
    assert_eq!(r_zstd.status, 200);
    track_cpu(&r_zstd);
    assert_eq!(r_zstd.store_put_bytes(), 0);
    assert_eq!(r_zstd.json().get_str("context"), Some(tar_id.as_str()));

    // 10. Listing returns all entries (including synthesized `assets` dir) sorted by path.
    let r_list = conn.request(
        "GET",
        &format!("/v1/contexts/{ctx_digest}/listing"),
        &[],
        &[],
    );
    assert_eq!(r_list.status, 200);
    track_cpu(&r_list);
    assert_eq!(r_list.store_put_bytes(), 0);
    let listing_json = r_list.body.clone();
    let tar_listing = conn.request("GET", &format!("/v1/contexts/{tar_id}/listing"), &[], &[]);
    assert_eq!(tar_listing.status, 200);
    assert_eq!(tar_listing.body, listing_json);
    let entries = r_list.json().get_array("entries").unwrap().to_vec();
    let paths: Vec<&str> = entries.iter().map(|e| e.get_str("path").unwrap()).collect();
    assert_eq!(
        paths,
        vec![
            "assets",
            "assets/caf\u{00e9}.bin",
            "empty-dir",
            "empty.txt",
            "src",
            "src/link",
            "src/main.rs",
            "src/nested",
            "src/nested/run.sh",
        ]
    );

    // 11. Restart on the same store directory: missing reports none, listing matches byte-for-byte.
    drop(conn);
    drop(server);

    let server2 = ServerGuard::spawn(&store_dir);
    let mut conn2 = server2.connect();
    let r_miss2 = conn2.request("POST", "/v1/contexts/missing", &[], missing_req.as_bytes());
    assert_eq!(r_miss2.status, 200);
    assert_eq!(r_miss2.json().get_array("missing").unwrap().len(), 0);

    let r_list2 = conn2.request(
        "GET",
        &format!("/v1/contexts/{ctx_digest}/listing"),
        &[],
        &[],
    );
    assert_eq!(r_list2.status, 200);
    assert_eq!(r_list2.body, listing_json);

    // 12. Fresh store with plain tar upload produces positive store-put-bytes and same context id.
    let tar_dir = TempDir::new("fresh-tar");
    let tar_server = ServerGuard::spawn(tar_dir.path());
    let mut tar_conn = tar_server.connect();
    let r_fresh_tar = tar_conn.request("PUT", "/v1/contexts/tar", &[], &tar_bytes);
    assert_eq!(r_fresh_tar.status, 200);
    assert!(r_fresh_tar.store_put_bytes() > 0);
    assert_eq!(r_fresh_tar.json().get_str("context"), Some(tar_id.as_str()));
}

#[test]
fn http_keep_alive_chunked_expect_100_and_connection_close() {
    let dir = TempDir::new("http-features");
    let server = ServerGuard::spawn(dir.path());
    let fixture = SampleFixture::new();
    let tar_bytes = fixture.build_tar();
    let zstd_bytes = zstd::stream::encode_all(tar_bytes.as_slice(), 1).expect("zstd encode");

    // 1. Chunked PUT /v1/contexts/tar (zstd) followed by a keep-alive GET listing on the SAME connection.
    let mut conn = server.connect();
    let chunked_zstd = encode_chunked(&zstd_bytes, 1024);
    let r1 = conn.request(
        "PUT",
        "/v1/contexts/tar",
        &[
            ("Transfer-Encoding", "chunked"),
            ("Content-Encoding", "zstd"),
        ],
        &chunked_zstd,
    );
    assert_eq!(r1.status, 200);
    assert_eq!(r1.header("connection"), Some("keep-alive"));
    assert!(r1.store_put_bytes() > 0);
    let ctx_hex = r1.json().get_str("context").unwrap().to_owned();

    // Second request on same TCP connection (verifies chunked+zstd left stream cleanly at EOF).
    let r2 = conn.request("GET", &format!("/v1/contexts/{ctx_hex}/listing"), &[], &[]);
    assert_eq!(r2.status, 200);
    assert_eq!(r2.header("connection"), Some("keep-alive"));
    assert_eq!(r2.store_put_bytes(), 0);
    assert!(r2.cpu_us() >= r1.cpu_us());

    // 2. Chunked PUT /v1/contexts/files on the same connection.
    let framed = frame_put_files(&[b"hello", b"chunked world"]);
    let chunked_files = encode_chunked(&framed, 7);
    let r3 = conn.request(
        "PUT",
        "/v1/contexts/files",
        &[("Transfer-Encoding", "chunked")],
        &chunked_files,
    );
    assert_eq!(r3.status, 200);
    assert_eq!(r3.json().get("stored").and_then(JsonValue::as_u64), Some(2));
    assert_eq!(r3.json().get("bytes").and_then(JsonValue::as_u64), Some(18));

    // 3. Expect: 100-continue on the same connection: wait for `100 Continue` before sending body.
    let head = format!(
        "PUT /v1/contexts/tar HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Length: {}\r\n\
         Expect: 100-continue\r\n\
         \r\n",
        tar_bytes.len()
    );
    conn.write_all(head.as_bytes());
    let interim = conn.read_line_crlf().expect("read 100 Continue line");
    assert_eq!(interim, "HTTP/1.1 100 Continue");
    let blank = conn.read_line_crlf().expect("read blank line after 100");
    assert!(blank.is_empty());

    conn.write_all(&tar_bytes);
    let r4 = conn.read_response();
    assert_eq!(r4.status, 200);
    assert_eq!(r4.json().get_str("context"), Some(ctx_hex.as_str()));
    assert_eq!(r4.store_put_bytes(), 0);

    // 4. Connection: close is honoured and server closes the socket.
    let r5 = conn.request(
        "GET",
        &format!("/v1/contexts/{ctx_hex}/listing"),
        &[("Connection", "close")],
        &[],
    );
    assert_eq!(r5.status, 200);
    assert_eq!(r5.header("connection"), Some("close"));
    conn.assert_eof();
}

#[test]
fn mid_stream_cutoff_leaves_server_healthy_and_commits_nothing_partial() {
    let dir = TempDir::new("cutoff");
    let server = ServerGuard::spawn(dir.path());
    let fixture = SampleFixture::new();
    let tar_bytes = fixture.build_tar();

    // 1. Cut off PUT /v1/contexts/tar mid-stream (Content-Length).
    {
        let mut s = TcpStream::connect(server.addr).expect("connect");
        let head = format!(
            "PUT /v1/contexts/tar HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Length: {}\r\n\
             \r\n",
            tar_bytes.len()
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&tar_bytes[..tar_bytes.len() / 2]).unwrap();
        s.flush().unwrap();
        let _ = s.shutdown(Shutdown::Both);
    }

    // 2. Cut off PUT /v1/contexts/files mid-frame (second file truncated).
    let first_blob = b"complete-first-blob";
    let second_blob = b"this-second-blob-will-be-cut-off-before-the-end";
    {
        let mut s = TcpStream::connect(server.addr).expect("connect");
        let mut partial = Vec::new();
        partial.extend_from_slice(&(first_blob.len() as u32).to_le_bytes());
        partial.extend_from_slice(first_blob);
        partial.extend_from_slice(&(second_blob.len() as u32).to_le_bytes());
        partial.extend_from_slice(&second_blob[..10]);
        let declared_len = 4 + first_blob.len() + 4 + second_blob.len();
        let head = format!(
            "PUT /v1/contexts/files HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Length: {declared_len}\r\n\
             \r\n"
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&partial).unwrap();
        s.flush().unwrap();
        let _ = s.shutdown(Shutdown::Both);
    }

    // 3. Server still serves the next connection normally; truncated blob was NOT stored.
    let mut conn = server.connect();
    let d_second = hex_encode(&hash_data(second_blob).digest);
    let miss_body = format!("{{\"digests\":[\"{d_second}\"]}}");
    let r_miss = conn.request("POST", "/v1/contexts/missing", &[], miss_body.as_bytes());
    assert_eq!(r_miss.status, 200);
    assert_eq!(
        r_miss.json().get_array("missing").unwrap()[0].as_str(),
        Some(d_second.as_str())
    );

    // 4. Full tar upload succeeds cleanly after the cutoffs.
    let r_tar = conn.request("PUT", "/v1/contexts/tar", &[], &tar_bytes);
    assert_eq!(r_tar.status, 200);
    let ctx_hex = r_tar.json().get_str("context").unwrap().to_owned();
    let r_list = conn.request("GET", &format!("/v1/contexts/{ctx_hex}/listing"), &[], &[]);
    assert_eq!(r_list.status, 200);
}

#[test]
fn tar_upload_returns_a_server_error_for_a_missing_spool() {
    let dir = TempDir::new("missing-spool");
    let spool = dir.path().join("private-spool");
    let server = ServerGuard::spawn_with_env(dir.path(), &[("TMPDIR", spool.to_str().unwrap())]);

    // Fill the default 256 MiB budget, then spill one byte. Compress as we write so
    // the client only holds one file and the compressed request.
    let mut tar = tar::Builder::new(zstd::Encoder::new(Vec::new(), 1).unwrap());
    let file = vec![0; 64 * 1024];
    for i in 0..=4096 {
        let data = if i == 4096 { &file[..1] } else { &file[..] };
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, i.to_string(), data).unwrap();
    }
    let compressed = tar.into_inner().unwrap().finish().unwrap();
    let resp = server.connect().request(
        "PUT",
        "/v1/contexts/tar",
        &[("Content-Encoding", "zstd")],
        &compressed,
    );
    let body = String::from_utf8(resp.body).unwrap();
    assert_eq!(resp.status, 500, "{body}");
    assert!(!body.contains("private-spool"), "{body}");
}

#[test]
fn protocol_errors_and_limits_return_expected_statuses_and_headers() {
    let dir = TempDir::new("errors");
    let server = ServerGuard::spawn(dir.path());

    // 1. Both Content-Length and Transfer-Encoding -> 400 + close + headers.
    {
        let mut conn = server.connect();
        conn.write_all(
            b"POST /v1/contexts/missing HTTP/1.1\r\n\
              Host: localhost\r\n\
              Content-Length: 2\r\n\
              Transfer-Encoding: chunked\r\n\
              \r\n",
        );
        let resp = conn.read_response();
        assert_eq!(resp.status, 400);
        assert_eq!(resp.header("connection"), Some("close"));
        let _ = resp.cpu_us();
        assert_eq!(resp.store_put_bytes(), 0);
        assert!(resp.json().get_str("error").is_some());
        conn.assert_eof();
    }

    // 2. Wrong method -> 405, unknown path -> 404, bad hex -> 400 (all keep-alive on one conn).
    {
        let mut conn = server.connect();
        let r_405 = conn.request("GET", "/v1/contexts/tar", &[], &[]);
        assert_eq!(r_405.status, 405);
        let _ = r_405.cpu_us();
        assert_eq!(r_405.store_put_bytes(), 0);

        let r_404 = conn.request("GET", "/v1/does-not-exist", &[], &[]);
        assert_eq!(r_404.status, 404);
        let _ = r_404.cpu_us();
        assert_eq!(r_404.store_put_bytes(), 0);

        let r_400 = conn.request("GET", "/v1/contexts/not-valid-hex/listing", &[], &[]);
        assert_eq!(r_400.status, 400);
        let _ = r_400.cpu_us();
        assert_eq!(r_400.store_put_bytes(), 0);
    }

    // 3. Oversized Content-Length (> MAX_JSON_BODY_BYTES) -> 413 + close immediately.
    {
        let mut conn = server.connect();
        conn.write_all(
            b"POST /v1/contexts/missing HTTP/1.1\r\n\
              Host: localhost\r\n\
              Content-Length: 100000000\r\n\
              \r\n",
        );
        let resp = conn.read_response();
        assert_eq!(resp.status, 413);
        assert_eq!(resp.header("connection"), Some("close"));
        let _ = resp.cpu_us();
        assert_eq!(resp.store_put_bytes(), 0);
        assert!(resp.json().get_str("error").is_some());
        conn.assert_eof();
    }

    // 4. Too many headers (> MAX_HTTP_HEADERS = 64) -> 400 + close + headers.
    {
        let mut conn = server.connect();
        let mut req = String::from("GET /v1/contexts/tar HTTP/1.1\r\nHost: localhost\r\n");
        for i in 0..70 {
            req.push_str(&format!("X-Extra-{i}: v\r\n"));
        }
        req.push_str("\r\n");
        conn.write_all(req.as_bytes());
        let resp = conn.read_response();
        assert_eq!(resp.status, 400);
        assert_eq!(resp.header("connection"), Some("close"));
        let _ = resp.cpu_us();
        assert_eq!(resp.store_put_bytes(), 0);
        conn.assert_eof();
    }
}

#[test]
fn repro_decision4_http_strictness_failures() {
    let dir = TempDir::new("http-strict-repro");
    let server = ServerGuard::spawn(dir.path());
    let zeros = "00".repeat(32);

    // 4a: Bare LF in request line -> 400 + close.
    {
        let mut conn = server.connect();
        conn.write_all(
            format!(
                "GET /v1/contexts/{zeros}/listing HTTP/1.1\nHost: localhost\nConnection: close\n\n"
            )
            .as_bytes(),
        );
        let resp = conn.read_response();
        assert_eq!(resp.status, 400, "bare LF in request line must return 400");
        assert_eq!(resp.header("connection"), Some("close"));
        conn.assert_eof();
    }

    // 4a: Bare LF in header line -> 400 + close.
    {
        let mut conn = server.connect();
        conn.write_all(
            format!(
                "GET /v1/contexts/{zeros}/listing HTTP/1.1\r\nHost: localhost\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        );
        let resp = conn.read_response();
        assert_eq!(resp.status, 400, "bare LF in header must return 400");
        assert_eq!(resp.header("connection"), Some("close"));
        conn.assert_eof();
    }

    // 4b: Malformed chunk lines ("  e\r;ext\r\n", leading whitespace, signed, overflow, bare CR trailer).
    for (label, chunk_body) in [
        (
            "bare CR + leading space",
            "  e\r;ext\r\n{\"digests\":[]}\r\n0\r\n\r\n",
        ),
        ("leading whitespace", "  e\r\n{\"digests\":[]}\r\n0\r\n\r\n"),
        (
            "leading whitespace before ext",
            "  e;ext\r\n{\"digests\":[]}\r\n0\r\n\r\n",
        ),
        (
            "trailing whitespace without ext",
            "e \r\n{\"digests\":[]}\r\n0\r\n\r\n",
        ),
        ("signed plus", "+e\r\n{\"digests\":[]}\r\n0\r\n\r\n"),
        ("signed minus", "-e\r\n{\"digests\":[]}\r\n0\r\n\r\n"),
        ("hex overflow", "10000000000000000\r\n"),
        (
            "bare CR in trailer",
            "e\r\n{\"digests\":[]}\r\n0\r\nX-T: a\rb\r\n\r\n",
        ),
    ] {
        let mut conn = server.connect();
        let req = format!(
            "POST /v1/contexts/missing HTTP/1.1\r\n\
             Host: localhost\r\n\
             Transfer-Encoding: chunked\r\n\
             \r\n\
             {chunk_body}"
        );
        conn.write_all(req.as_bytes());
        let resp = conn.read_response();
        assert_eq!(resp.status, 400, "chunk case {label} must return 400");
        assert_eq!(resp.header("connection"), Some("close"));
        conn.assert_eof();
    }

    // Valid chunk extension with SP/HTAB before `;` is accepted.
    {
        let mut conn = server.connect();
        conn.write_all(
            b"POST /v1/contexts/missing HTTP/1.1\r\n\
              Host: localhost\r\n\
              Transfer-Encoding: chunked\r\n\
              \r\n\
              e \t;ext=1\r\n{\"digests\":[]}\r\n0\r\n\r\n",
        );
        let resp = conn.read_response();
        assert_eq!(resp.status, 200);
    }

    // 4c: HEAD (and any unsupported method) gets 405 with Content-Length: 0, Connection: close,
    // no body; next request on a NEW connection works.
    for (method, path) in [
        ("HEAD", "/v1/contexts/tar"),
        ("HEAD", &format!("/v1/contexts/{zeros}/listing")),
        ("DELETE", "/v1/contexts/tar"),
    ] {
        let mut conn = server.connect();
        conn.write_all(format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes());
        let resp = conn.read_response();
        assert_eq!(resp.status, 405, "{method} {path} must return 405");
        assert_eq!(resp.header("content-length"), Some("0"));
        assert_eq!(resp.header("connection"), Some("close"));
        assert!(resp.body.is_empty());
        conn.assert_eof();

        let mut conn2 = server.connect();
        let ok = conn2.request("POST", "/v1/contexts/missing", &[], b"{\"digests\":[]}");
        assert_eq!(ok.status, 200);
    }

    // 4d: Expect: 100-continue on bad listing path and on body-less route must NOT emit 100 Continue;
    // body-less route refuses Content-Length > 0 and chunked; good upload DOES get 100 Continue.
    {
        let mut conn = server.connect();
        conn.write_all(
            b"GET /v1/contexts/not-hex/listing HTTP/1.1\r\n\
              Host: localhost\r\n\
              Expect: 100-continue\r\n\
              \r\n",
        );
        let resp = conn.read_response();
        assert_eq!(
            resp.status, 400,
            "must get 400 directly without 100 Continue"
        );
    }
    {
        let mut conn = server.connect();
        conn.write_all(
            format!(
                "GET /v1/contexts/{zeros}/listing HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Expect: 100-continue\r\n\
                 \r\n"
            )
            .as_bytes(),
        );
        let resp = conn.read_response();
        assert_eq!(
            resp.status, 404,
            "must get 404 directly without 100 Continue"
        );
    }
    {
        let mut conn = server.connect();
        conn.write_all(
            format!(
                "GET /v1/contexts/{zeros}/listing HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Transfer-Encoding: chunked\r\n\
                 Expect: 100-continue\r\n\
                 \r\n"
            )
            .as_bytes(),
        );
        let resp = conn.read_response();
        assert_eq!(
            resp.status, 400,
            "body-less route with chunked must get 400 without 100"
        );
        assert_eq!(resp.header("connection"), Some("close"));
        conn.assert_eof();
    }
    {
        let mut conn = server.connect();
        conn.write_all(
            format!(
                "GET /v1/contexts/{zeros}/listing HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Content-Length: 5\r\n\
                 Expect: 100-continue\r\n\
                 \r\n"
            )
            .as_bytes(),
        );
        let resp = conn.read_response();
        assert_eq!(
            resp.status, 400,
            "body-less route with Content-Length > 0 must get 400 without 100"
        );
        assert_eq!(resp.header("connection"), Some("close"));
        conn.assert_eof();
    }

    // 4e: Duplicate Content-Encoding, unknown Content-Encoding, and zstd on non-tar route -> 400 + close.
    for (label, raw_req) in [
        (
            "duplicate gzip + identity",
            "PUT /v1/contexts/tar HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Encoding: gzip\r\n\
             Content-Encoding: identity\r\n\
             Content-Length: 0\r\n\
             \r\n",
        ),
        (
            "duplicate identity + identity",
            "PUT /v1/contexts/tar HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Encoding: identity\r\n\
             Content-Encoding: identity\r\n\
             Content-Length: 0\r\n\
             \r\n",
        ),
        (
            "unknown gzip on missing",
            "POST /v1/contexts/missing HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Encoding: gzip\r\n\
             Content-Length: 14\r\n\
             \r\n\
             {\"digests\":[]}",
        ),
        (
            "zstd on non-tar route",
            "POST /v1/contexts/missing HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Encoding: zstd\r\n\
             Content-Length: 14\r\n\
             \r\n\
             {\"digests\":[]}",
        ),
    ] {
        let mut conn = server.connect();
        conn.write_all(raw_req.as_bytes());
        let resp = conn.read_response();
        assert_eq!(resp.status, 400, "case {label} must return 400");
        assert_eq!(resp.header("connection"), Some("close"));
        conn.assert_eof();
    }
}

#[test]
fn connection_cap_refuses_excess_and_recovers_and_idle_timeout_closes() {
    // 1. Lower connection cap to 3 via test-only env knob: 3 active keep-alive connections fill
    // the cap; the 4th is refused (closed immediately); after the 3 close, a new connection works.
    {
        let dir = TempDir::new("conn-cap");
        let server = ServerGuard::spawn_with_env(
            dir.path(),
            &[("RVISOR_SERVE_CONTEXTS_MAX_CONNECTIONS", "3")],
        );

        let mut held = Vec::new();
        for _ in 0..3 {
            let mut c = server.connect();
            let r = c.request("POST", "/v1/contexts/missing", &[], b"{\"digests\":[]}");
            assert_eq!(r.status, 200);
            held.push(c);
        }

        // 4th connection exceeds cap and is closed immediately by the accept loop.
        {
            let mut excess = TcpStream::connect(server.addr).expect("connect 4th");
            excess
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 16];
            let res = excess.read(&mut buf);
            match res {
                Ok(0) => {}
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                other => panic!("expected excess connection to be refused/closed, got {other:?}"),
            }
        }

        // Release all 3 held connections; the server must keep serving normally.
        drop(held);
        let mut ok = false;
        for _ in 0..250 {
            if let Ok(mut stream) = TcpStream::connect(server.addr) {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let req = b"POST /v1/contexts/missing HTTP/1.1\r\nHost: localhost\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"digests\":[]}";
                if stream.write_all(req).is_ok() {
                    let mut resp = Vec::new();
                    if stream.read_to_end(&mut resp).is_ok()
                        && resp.starts_with(b"HTTP/1.1 200 OK\r\n")
                    {
                        ok = true;
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ok, "server did not recover after held connections closed");
    }

    // 2. Short read timeout via test-only env knob: idle connection is closed by the server.
    {
        let dir = TempDir::new("read-timeout");
        let server = ServerGuard::spawn_with_env(
            dir.path(),
            &[("RVISOR_SERVE_CONTEXTS_READ_TIMEOUT_MS", "200")],
        );
        let mut conn = TcpStream::connect(server.addr).expect("connect idle");
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 1];
        let n = conn
            .read(&mut buf)
            .expect("idle connection should close cleanly on read timeout");
        assert_eq!(n, 0, "expected EOF after server read timeout");
    }
}

#[test]
fn listing_http_refuses_non_context_404_and_huge_sparse_or_json_413() {
    let dir = TempDir::new("listing-http-limits");
    let store = LocalDirStore::open(dir.path()).unwrap();

    // Non-context blob (`IndexKind::Manifest`) -> 404.
    let manifest_env = IndexEnvelope::new(IndexKind::Manifest, vec![], b"not-an-image".to_vec());
    let (manifest_id, _) = store.put_index(&manifest_env).unwrap();
    let manifest_hex = hex_encode(&manifest_id.digest);

    // Huge extent-less sparse ImageIndex (100 GiB, 0 extents) -> 413 + close.
    let sparse_index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![],
        inodes: vec![
            ImageInode {
                id: ImageInodeId(1),
                kind: InodeKind::Directory,
                mode: 0o755,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 2,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 1,
            },
            ImageInode {
                id: ImageInodeId(2),
                kind: InodeKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 100 * 1024 * 1024 * 1024,
                mtime_sec: 0,
                mtime_nsec: 0,
                nlink: 1,
                rdev_major: 0,
                rdev_minor: 0,
                data_start: 0,
                data_len: 0,
            },
        ],
        dirents: vec![ImageDirent {
            name_offset: 0,
            name_len: 10,
            child: ImageInodeId(2),
            kind: InodeKind::Regular,
        }],
        extents: vec![],
        string_pool: b"sparse.bin".to_vec(),
        xattrs: Default::default(),
    };
    let (sparse_id, _) = store
        .put_index(&sparse_index.to_envelope().unwrap())
        .unwrap();
    let sparse_hex = hex_encode(&sparse_id.digest);
    drop(store);

    let server = ServerGuard::spawn_with_env(
        dir.path(),
        &[("RVISOR_SERVE_CONTEXTS_MAX_LISTING_JSON_BYTES", "64")],
    );

    // 1. Non-context blob -> 404.
    let mut conn = server.connect();
    let r_404 = conn.request(
        "GET",
        &format!("/v1/contexts/{manifest_hex}/listing"),
        &[],
        &[],
    );
    assert_eq!(r_404.status, 404);

    // 2. Huge sparse file -> 413 + close.
    let r_sparse = conn.request(
        "GET",
        &format!("/v1/contexts/{sparse_hex}/listing"),
        &[],
        &[],
    );
    assert_eq!(r_sparse.status, 413);
    assert_eq!(r_sparse.header("connection"), Some("close"));
    conn.assert_eof();

    // 3. Valid context whose listing JSON exceeds MAX_LISTING_JSON_BYTES (64) -> 413 + close.
    let fixture = SampleFixture::new();
    let tar_bytes = fixture.build_tar();
    let mut conn2 = server.connect();
    let r_tar = conn2.request("PUT", "/v1/contexts/tar", &[], &tar_bytes);
    assert_eq!(r_tar.status, 200);
    let ctx_hex = r_tar.json().get_str("context").unwrap().to_owned();

    let r_json_cap = conn2.request("GET", &format!("/v1/contexts/{ctx_hex}/listing"), &[], &[]);
    assert_eq!(r_json_cap.status, 413);
    assert_eq!(r_json_cap.header("connection"), Some("close"));
    conn2.assert_eof();
}

#[test]
fn concurrent_requests_isolate_store_put_bytes() {
    let dir = TempDir::new("concurrent-put-bytes");
    let server = ServerGuard::spawn(dir.path());
    let addr = server.addr;

    // Two concurrent threads each upload distinct unique blobs; their `x-rvisor-store-put-bytes`
    // headers must report only their own newly written bytes, never mixed.
    let blob_a = vec![0x11u8; 43_210];
    let blob_b = vec![0x22u8; 19_876];
    let framed_a = frame_put_files(&[&blob_a]);
    let framed_b = frame_put_files(&[&blob_b]);

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b1 = std::sync::Arc::clone(&barrier);
    let b2 = std::sync::Arc::clone(&barrier);

    let t1 = thread::spawn(move || {
        let mut conn = HttpConn::connect(addr);
        b1.wait();
        let r = conn.request("PUT", "/v1/contexts/files", &[], &framed_a);
        assert_eq!(r.status, 200);
        r.store_put_bytes()
    });
    let t2 = thread::spawn(move || {
        let mut conn = HttpConn::connect(addr);
        b2.wait();
        let r = conn.request("PUT", "/v1/contexts/files", &[], &framed_b);
        assert_eq!(r.status, 200);
        r.store_put_bytes()
    });

    assert_eq!(t1.join().unwrap(), blob_a.len() as u64);
    assert_eq!(t2.join().unwrap(), blob_b.len() as u64);
}
