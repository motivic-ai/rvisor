#![forbid(unsafe_code)]

//! Black-box HTTP integration tests for `/v1/image-builds/contexts`,
//! `POST /v1/image-builds`, and `GET /v1/image-builds/<build_id>`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use rvisor_blob::{BlobId, BlobStore, LocalDirStore, hash_data, hash_index};
use rvisor_image::receipt::ImageBuildReceipt;
use rvisor_image::registry::TargetPlatform;
use rvisor_image::spec::{ImageBuildBase, ImageBuildSpec};
use rvisor_infra_api::image_builds::{
    format_build_context_id, format_build_id, format_image_id, parse_build_id,
};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, DEFAULT_BUILD_CPU_MILLIS, DEFAULT_BUILD_MEMORY_MIB,
    ImageBuildStore, SpecStore, TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota,
    format_blob_id_hex,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, JobKind, JobRuntime, JobTier, LeaderTerm,
    PlacementEpoch, PlacementRecord, PreemptionOutcome, RECORD_VERSION,
};

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-api-imgbuild-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn field(&self, key: &str) -> Option<&str> {
        let needle = format!("\"{key}\":\"");
        let start = self.body.find(&needle)? + needle.len();
        let rest = &self.body[start..];
        let mut end = 0usize;
        let bytes = rest.as_bytes();
        while end < bytes.len() {
            if bytes[end] == b'\\' {
                end += 2;
                continue;
            }
            if bytes[end] == b'"' {
                return Some(&rest[..end]);
            }
            end += 1;
        }
        None
    }

    fn u64_field(&self, key: &str) -> Option<u64> {
        let needle = format!("\"{key}\":");
        let start = self.body.find(&needle)? + needle.len();
        let rest = self.body[start..].trim_start();
        let end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if end == 0 {
            return None;
        }
        rest[..end].parse().ok()
    }

    fn error(&self) -> Option<&str> {
        self.field("error")
    }

    fn message(&self) -> Option<&str> {
        self.field("message")
    }
}

fn send_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head =
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n");
    if let Some(k) = key {
        head.push_str(&format!("Authorization: Bearer {k}\r\n"));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).expect("write head");
    if !body.is_empty() {
        stream.write_all(body).expect("write body");
    }
    read_response(stream)
}

fn send_chunked_post(
    addr: SocketAddr,
    path: &str,
    key: Option<&str>,
    chunks: &[&[u8]],
    terminate: bool,
) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nTransfer-Encoding: chunked\r\n"
    );
    if let Some(k) = key {
        head.push_str(&format!("Authorization: Bearer {k}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).expect("write head");
    for chunk in chunks {
        if chunk.is_empty() {
            continue;
        }
        let prefix = format!("{:x}\r\n", chunk.len());
        stream.write_all(prefix.as_bytes()).expect("chunk size");
        stream.write_all(chunk).expect("chunk data");
        stream.write_all(b"\r\n").expect("chunk crlf");
    }
    if terminate {
        stream.write_all(b"0\r\n\r\n").expect("chunk end");
    } else {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    read_response(stream)
}

fn read_response(stream: TcpStream) -> Resp {
    let mut reader = BufReader::new(stream);
    read_response_from_reader(&mut reader)
}

fn read_response_from_reader(reader: &mut BufReader<TcpStream>) -> Resp {
    let mut line = String::new();
    reader.read_line(&mut line).expect("status line");
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line {line:?}"));
    let mut len = None;
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line).expect("header line");
        let h = line.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let val = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                len = Some(val.parse::<usize>().expect("content-length"));
            }
            headers.push((k.trim().to_owned(), val.to_owned()));
        }
    }
    let body = if let Some(len) = len {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).expect("body");
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).expect("body eof");
        buf
    };
    Resp {
        status,
        headers,
        body: String::from_utf8(body).expect("utf-8 body"),
    }
}

fn assert_socket_closed(reader: &mut BufReader<TcpStream>) {
    let mut b = [0u8; 1];
    match reader.read(&mut b) {
        Ok(0) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ) => {}
        other => panic!("expected server to close connection, got {other:?}"),
    }
}

fn parse_build_id_str(s: &str) -> JobId {
    parse_build_id(s).expect("valid build id")
}

// ---------------------------------------------------------------------------
// Zero-dependency POSIX ustar tar & RFC 1952 gzip builders
// ---------------------------------------------------------------------------

fn tar_header(name: &str, size: u64) -> [u8; 512] {
    let mut hdr = [0u8; 512];
    let name_bytes = name.as_bytes();
    assert!(name_bytes.len() <= 100, "tar test name too long: {name}");
    hdr[..name_bytes.len()].copy_from_slice(name_bytes);
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_octal = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(size_octal.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let checksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{checksum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk.as_bytes());
    hdr
}

fn append_tar_entry(out: &mut Vec<u8>, name: &str, data: &[u8]) {
    out.extend_from_slice(&tar_header(name, data.len() as u64));
    out.extend_from_slice(data);
    let rem = data.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
}

fn build_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in files {
        append_tar_entry(&mut out, name, data);
    }
    out.resize(out.len() + 1024, 0);
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Valid RFC 1952 gzip wrapping `raw` using RFC 1951 stored deflate blocks.
fn gzip_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03]);
    let mut offset = 0usize;
    if raw.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        while offset < raw.len() {
            let end = (offset + 65_535).min(raw.len());
            let chunk = &raw[offset..end];
            let is_final = u8::from(end == raw.len());
            out.push(is_final);
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
            offset = end;
        }
    }
    let crc = crc32_ieee(raw);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct TestStack {
    _blobs_dir: tempfile::TempDir,
    store: Arc<LocalDirStore>,
    log: SharedShardLog,
    server: ApiServer,
    base_image: BlobId,
    _missing_alias_image: BlobId,
}

impl TestStack {
    fn new(configure: impl FnOnce(ApiConfig, Arc<LocalDirStore>, BlobId) -> ApiConfig) -> Self {
        let blobs_dir = temp_dir("blobs");
        let store = Arc::new(LocalDirStore::open(blobs_dir.path()).expect("open LocalDirStore"));
        let (base_image, _) = store.put_data(b"base image payload").expect("put base");
        let missing_alias_image = hash_data(b"never stored alias target");

        let spec_store = SpecStore::new(Arc::clone(&store) as Arc<dyn BlobStore>)
            .with_image_alias("alpine", base_image)
            .expect("alpine alias")
            .with_image_alias("gone", missing_alias_image)
            .expect("gone alias");

        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let cfg = ApiConfig::new(listen, ApiBackend::EmbeddedLog(log.clone()))
            .with_spec_store(spec_store);
        let cfg = configure(cfg, Arc::clone(&store), base_image);
        let server = ApiServer::start(cfg).expect("start ApiServer");

        Self {
            _blobs_dir: blobs_dir,
            store,
            log,
            server,
            base_image,
            _missing_alias_image: missing_alias_image,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }
}

fn add_tenant(tenants: &TenantRegistry, id: u64, name: &str) -> String {
    tenants
        .create_tenant(TenantRecord::new(id, name, TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .issue_api_key(id, format!("k-{name}"))
        .unwrap()
        .plaintext_key
}

fn record_placement(log: &SharedShardLog, job_id: JobId) {
    let placement = PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 0, 0, 0);
    log.append_placement(LeaderTerm(1), placement)
        .expect("append placement");
}

fn record_exit(
    log: &SharedShardLog,
    job_id: JobId,
    reason: ExitReason,
    exit_code: i32,
    result: Option<BlobId>,
) {
    let exit = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        worker_id: 7,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        reason,
        exit_code,
        exited_at_unix_ms: 1_700_000_001_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    log.append_exit_with_result(LeaderTerm(1), exit, result)
        .expect("append exit");
}

fn store_receipt(
    store: &LocalDirStore,
    tag_seed: &[u8],
    cache_hits: u32,
    cache_misses: u32,
    step_snapshots_written: u32,
) -> (BlobId, ImageBuildReceipt) {
    let mut img_bytes = b"built-image-".to_vec();
    img_bytes.extend_from_slice(tag_seed);
    let image = hash_index(&img_bytes);
    store.put(&image, &img_bytes).expect("put built image");
    let mut idx_bytes = b"build-index-".to_vec();
    idx_bytes.extend_from_slice(tag_seed);
    let build_index = hash_index(&idx_bytes);
    store
        .put(&build_index, &idx_bytes)
        .expect("put build index");
    let receipt = ImageBuildReceipt {
        image,
        build_index,
        cache_hits,
        cache_misses,
        step_snapshots_written,
    };
    let receipt_id = receipt.store(store).expect("store receipt");
    (receipt_id, receipt)
}

fn simple_context_tar() -> Vec<u8> {
    build_tar(&[
        ("Dockerfile", b"FROM scratch\nCOPY hello.txt /hello.txt\n"),
        ("hello.txt", b"hello from build context\n"),
    ])
}

// ---------------------------------------------------------------------------
// 1. Upload + submit + decoded ImageBuildSpec + idempotency
// ---------------------------------------------------------------------------

#[test]
fn upload_submit_and_decode_image_build_spec() {
    let stack = TestStack::new(|cfg, _, _| cfg);
    let tar = simple_context_tar();

    let up = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[("Content-Type", "application/x-tar")],
        &tar,
    );
    assert_eq!(up.status, 201, "upload failed: {}", up.body);
    let context_id = up.field("context_id").expect("context_id field").to_owned();
    assert!(
        context_id.starts_with("build-ctx-"),
        "expected build-ctx-* id: {context_id}"
    );
    assert!(up.field("context").is_none());
    assert_eq!(up.u64_field("entries"), Some(2));
    assert!(up.u64_field("bytes").unwrap_or(0) > 0);

    let submit_body = format!(
        r#"{{"context_id":"{context_id}","dockerfile_path":"docker/Dockerfile.prod","build_args":{{"FOO":"bar","NUM":"42"}},"target_stage":"final","no_cache":true,"platform":{{"os":"linux","architecture":"aarch64","variant":"v8"}},"base":"alpine","vcpus":2,"ram_mib":1024,"tier":"on-demand"}}"#
    );
    let sub = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "build-idem-key-1"),
        ],
        submit_body.as_bytes(),
    );
    assert_eq!(sub.status, 202, "submit failed: {}", sub.body);
    let build_id_str = sub.field("id").expect("id").to_owned();
    assert!(
        build_id_str.starts_with("build-"),
        "expected build-* id: {build_id_str}"
    );
    assert!(sub.field("job_id").is_none());
    assert_eq!(sub.field("state"), Some("pending"));
    let job_id = parse_build_id_str(&build_id_str);

    let queried = stack.log.query_job(job_id);
    assert!(queried.found);
    let req = queried.create_request.expect("create request on log");
    assert_eq!(req.kind, JobKind::ImageBuild);
    assert_eq!(req.runtime, JobRuntime::Warden);
    assert_eq!(
        req.flags.preemption_outcome(),
        Ok(PreemptionOutcome::Terminate)
    );
    assert_eq!(req.flags.tier(), Ok(JobTier::OnDemand));
    assert_eq!(req.cpu_millis, 2000);
    assert_eq!(req.memory_mib, 1024);
    assert_eq!(req.manifest_digest, [0u8; 32]);
    assert_ne!(req.spec_digest, [0u8; 32]);

    let spec_blob_id = BlobId::new(req.blob_tag, req.spec_digest);
    let decoded =
        ImageBuildSpec::load(stack.store.as_ref(), &spec_blob_id).expect("decode ImageBuildSpec");
    assert_eq!(format_build_context_id(&decoded.context_blob), context_id);
    assert_eq!(decoded.dockerfile_path, "docker/Dockerfile.prod");
    assert_eq!(
        decoded.build_args,
        BTreeMap::from([
            ("FOO".to_owned(), "bar".to_owned()),
            ("NUM".to_owned(), "42".to_owned()),
        ])
    );
    assert_eq!(decoded.target_stage.as_deref(), Some("final"));
    assert!(decoded.no_cache);
    assert_eq!(
        decoded.target_platform,
        TargetPlatform::new("linux", "arm64", Some("v8".to_owned()))
    );
    assert_eq!(
        decoded.base_image,
        Some(ImageBuildBase::ImageBlob(stack.base_image))
    );
    assert_eq!(decoded.cache_index_blob, None);

    // Idempotent retry with same Idempotency-Key returns same build id; different spec conflicts (409).
    let retry = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "build-idem-key-1"),
        ],
        submit_body.as_bytes(),
    );
    assert_eq!(retry.status, 202, "idempotent retry: {}", retry.body);
    assert_eq!(retry.field("id"), Some(build_id_str.as_str()));

    let conflict_body =
        format!(r#"{{"context_id":"{context_id}","dockerfile_path":"Dockerfile"}}"#);
    let conflict = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "build-idem-key-1"),
        ],
        conflict_body.as_bytes(),
    );
    assert_eq!(conflict.status, 409, "conflict: {}", conflict.body);
    assert_eq!(conflict.error(), Some("request_id_conflict"));

    // Defaults when optional fields are omitted (default tier is `spot`).
    let minimal = format!(r#"{{"context_id":"{context_id}"}}"#);
    let sub2 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[("Content-Type", "application/json")],
        minimal.as_bytes(),
    );
    assert_eq!(sub2.status, 202, "minimal submit: {}", sub2.body);
    let job2 = parse_build_id_str(sub2.field("id").unwrap());
    let req2 = stack.log.query_job(job2).create_request.unwrap();
    assert_eq!(req2.cpu_millis, DEFAULT_BUILD_CPU_MILLIS);
    assert_eq!(req2.memory_mib, DEFAULT_BUILD_MEMORY_MIB);
    assert_eq!(req2.flags.tier(), Ok(JobTier::Spot));
    let spec2 = ImageBuildSpec::load(
        stack.store.as_ref(),
        &BlobId::new(req2.blob_tag, req2.spec_digest),
    )
    .unwrap();
    assert_eq!(spec2.dockerfile_path, "Dockerfile");
    assert_eq!(spec2.target_platform, TargetPlatform::host_linux());
    assert_eq!(spec2.base_image, None);
    assert_eq!(spec2.cache_index_blob, None);
}

// ---------------------------------------------------------------------------
// 2. Poll lifecycle + receipt errors + sandbox create from built image
// ---------------------------------------------------------------------------

#[test]
fn poll_lifecycle_receipts_failures_and_sandbox_from_built_image() {
    let tenants = TenantRegistry::new();
    let t10_key = add_tenant(&tenants, 10, "t10");
    let t20_key = add_tenant(&tenants, 20, "t20");

    let stack = TestStack::new(|cfg, _, _| cfg.with_tenants(tenants));
    let tar = simple_context_tar();

    let up = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&t10_key),
        &[],
        &tar,
    );
    assert_eq!(up.status, 201, "{}", up.body);
    let ctx = up.field("context_id").unwrap().to_owned();

    // Job 1: pending -> placed -> Exited(0) with valid receipt.
    let sub1 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&t10_key),
        &[],
        format!(r#"{{"context_id":"{ctx}"}}"#).as_bytes(),
    );
    assert_eq!(sub1.status, 202, "{}", sub1.body);
    let build1_str = sub1.field("id").unwrap().to_owned();
    let job1 = parse_build_id_str(&build1_str);

    // Raw job-* id is rejected on GET /v1/image-builds/<id> with 400 invalid_build_id.
    let raw_job_poll = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{job1}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(raw_job_poll.status, 400, "{}", raw_job_poll.body);
    assert_eq!(raw_job_poll.error(), Some("invalid_build_id"));

    let p_pending = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build1_str}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(p_pending.status, 200, "{}", p_pending.body);
    assert_eq!(p_pending.field("id"), Some(build1_str.as_str()));
    assert_eq!(p_pending.field("state"), Some("pending"));
    assert!(p_pending.field("image_id").is_none());
    assert!(!p_pending.body.contains("\"exit\""));

    record_placement(&stack.log, job1);
    let p_placed = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build1_str}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(p_placed.status, 200, "{}", p_placed.body);
    assert_eq!(p_placed.field("state"), Some("placed"));
    assert!(p_placed.field("image_id").is_none());

    let (receipt1_id, receipt1) = store_receipt(&stack.store, b"job1", 4, 2, 1);
    record_exit(&stack.log, job1, ExitReason::Exited, 0, Some(receipt1_id));

    let p_done = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build1_str}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(p_done.status, 200, "{}", p_done.body);
    assert_eq!(p_done.field("id"), Some(build1_str.as_str()));
    assert_eq!(p_done.field("state"), Some("exited"));
    assert_eq!(p_done.field("reason"), Some("exited"));
    assert_eq!(p_done.u64_field("exit_code"), Some(0));
    let expected_image_id = format_image_id(&receipt1.image);
    assert_eq!(p_done.field("image_id"), Some(expected_image_id.as_str()));
    assert!(p_done.field("image").is_none());
    assert!(p_done.field("result").is_none());
    assert_eq!(p_done.u64_field("cache_hits"), Some(4));
    assert_eq!(p_done.u64_field("cache_misses"), Some(2));
    assert_eq!(p_done.u64_field("step_snapshots_written"), Some(1));

    // Owning tenant can create a sandbox directly from the opaque `image-*` id returned by GET.
    let sb_own_opaque = send_request(
        stack.addr(),
        "POST",
        "/v1/sandboxes",
        Some(&t10_key),
        &[("Content-Type", "application/json")],
        format!(r#"{{"image":"{expected_image_id}","command":["/bin/true"]}}"#).as_bytes(),
    );
    assert_eq!(
        sb_own_opaque.status, 201,
        "owner sandbox create via opaque image-* id: {}",
        sb_own_opaque.body
    );

    // Another tenant cannot use tenant 10's opaque `image-*` id.
    let sb_other_opaque = send_request(
        stack.addr(),
        "POST",
        "/v1/sandboxes",
        Some(&t20_key),
        &[("Content-Type", "application/json")],
        format!(r#"{{"image":"{expected_image_id}","command":["/bin/true"]}}"#).as_bytes(),
    );
    assert_eq!(
        sb_other_opaque.status, 400,
        "foreign sandbox create via opaque image-* id: {}",
        sb_other_opaque.body
    );
    assert_eq!(sb_other_opaque.error(), Some("unknown_image"));

    // Owning tenant can also create a sandbox directly from the 66-hex built image id.
    let built_image_hex = format_blob_id_hex(&receipt1.image);
    let sb_own = send_request(
        stack.addr(),
        "POST",
        "/v1/sandboxes",
        Some(&t10_key),
        &[("Content-Type", "application/json")],
        format!(r#"{{"image":"{built_image_hex}","command":["/bin/true"]}}"#).as_bytes(),
    );
    assert_eq!(sb_own.status, 201, "owner sandbox create: {}", sb_own.body);

    // Another tenant cannot use tenant 10's built image id (same refusal as any raw id).
    let sb_other = send_request(
        stack.addr(),
        "POST",
        "/v1/sandboxes",
        Some(&t20_key),
        &[("Content-Type", "application/json")],
        format!(r#"{{"image":"{built_image_hex}","command":["/bin/true"]}}"#).as_bytes(),
    );
    assert_eq!(
        sb_other.status, 400,
        "foreign sandbox create: {}",
        sb_other.body
    );
    assert_eq!(sb_other.error(), Some("invalid_request"));

    // Job 2: Exit Failed -> 200 with exit object and NO image_id/result.
    let sub2 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&t10_key),
        &[],
        format!(r#"{{"context_id":"{ctx}"}}"#).as_bytes(),
    );
    let build2_str = sub2.field("id").unwrap().to_owned();
    let job2 = parse_build_id_str(&build2_str);
    record_placement(&stack.log, job2);
    record_exit(&stack.log, job2, ExitReason::Failed, 1, None);

    let p_fail = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build2_str}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(p_fail.status, 200, "{}", p_fail.body);
    assert_eq!(p_fail.field("state"), Some("exited"));
    assert_eq!(p_fail.field("reason"), Some("failed"));
    assert!(p_fail.field("image_id").is_none());
    assert!(p_fail.field("result").is_none());

    // Job 3: Exited(0) with missing receipt blob -> 500 build_receipt_missing.
    let sub3 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&t10_key),
        &[],
        format!(r#"{{"context_id":"{ctx}"}}"#).as_bytes(),
    );
    let build3_str = sub3.field("id").unwrap().to_owned();
    let job3 = parse_build_id_str(&build3_str);
    record_placement(&stack.log, job3);
    let missing_receipt = hash_index(b"not in store");
    record_exit(
        &stack.log,
        job3,
        ExitReason::Exited,
        0,
        Some(missing_receipt),
    );

    let p_missing = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build3_str}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(p_missing.status, 500, "{}", p_missing.body);
    assert_eq!(p_missing.error(), Some("build_receipt_missing"));

    // Job 4: Exited(0) with non-receipt blob -> 500 invalid_build_receipt.
    let sub4 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&t10_key),
        &[],
        format!(r#"{{"context_id":"{ctx}"}}"#).as_bytes(),
    );
    let build4_str = sub4.field("id").unwrap().to_owned();
    let job4 = parse_build_id_str(&build4_str);
    record_placement(&stack.log, job4);
    let garbage_blob = hash_index(b"not a receipt envelope");
    stack
        .store
        .put(&garbage_blob, b"not a receipt envelope")
        .unwrap();
    record_exit(&stack.log, job4, ExitReason::Exited, 0, Some(garbage_blob));

    let p_bad = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build4_str}"),
        Some(&t10_key),
        &[],
        b"",
    );
    assert_eq!(p_bad.status, 500, "{}", p_bad.body);
    assert_eq!(p_bad.error(), Some("invalid_build_receipt"));
}

// ---------------------------------------------------------------------------
// 3. Named cache, out-of-order completion safety, and tenant isolation
// ---------------------------------------------------------------------------

#[test]
fn named_cache_advances_monotonically_and_isolates_tenants() {
    let tenants = TenantRegistry::new();
    let k1 = add_tenant(&tenants, 1, "t1");
    let k2 = add_tenant(&tenants, 2, "t2");

    let stack = TestStack::new(|cfg, _, _| cfg.with_tenants(tenants));
    let tar = simple_context_tar();

    // Identical bytes uploaded by two tenants produce the same context id with two ownership records.
    let up1 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&k1),
        &[],
        &tar,
    );
    let up2 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&k2),
        &[],
        &tar,
    );
    assert_eq!(up1.status, 201, "{}", up1.body);
    assert_eq!(up2.status, 201, "{}", up2.body);
    let ctx = up1.field("context_id").unwrap().to_owned();
    assert_eq!(up2.field("context_id"), Some(ctx.as_str()));

    let submit_named = |key: &str| {
        let resp = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            Some(key),
            &[],
            format!(r#"{{"context_id":"{ctx}","name":"app-img"}}"#).as_bytes(),
        );
        assert_eq!(resp.status, 202, "{}", resp.body);
        parse_build_id_str(resp.field("id").unwrap())
    };
    let spec_of = |job_id: JobId| {
        let req = stack.log.query_job(job_id).create_request.unwrap();
        ImageBuildSpec::load(
            stack.store.as_ref(),
            &BlobId::new(req.blob_tag, req.spec_digest),
        )
        .unwrap()
    };

    // Build 1 for tenant 1 starts cold.
    let j1 = submit_named(&k1);
    assert_eq!(spec_of(j1).cache_index_blob, None);
    let (r1_id, r1) = store_receipt(&stack.store, b"r1", 0, 2, 1);
    record_placement(&stack.log, j1);
    record_exit(&stack.log, j1, ExitReason::Exited, 0, Some(r1_id));
    let p1 = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{}", format_build_id(j1)),
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(p1.status, 200, "{}", p1.body);

    // Build 2 and Build 3 for tenant 1 both pick up r1.build_index.
    let j2 = submit_named(&k1);
    let j3 = submit_named(&k1);
    assert_eq!(spec_of(j2).cache_index_blob, Some(r1.build_index));
    assert_eq!(spec_of(j3).cache_index_blob, Some(r1.build_index));
    assert!(j2 < j3);

    // Build 3 finishes and is polled BEFORE Build 2 finishes (out-of-order completion).
    let (r3_id, r3) = store_receipt(&stack.store, b"r3", 2, 0, 0);
    record_placement(&stack.log, j3);
    record_exit(&stack.log, j3, ExitReason::Exited, 0, Some(r3_id));
    let p3 = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{}", format_build_id(j3)),
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(p3.status, 200, "{}", p3.body);

    let (r2_id, _r2) = store_receipt(&stack.store, b"r2", 1, 1, 1);
    record_placement(&stack.log, j2);
    record_exit(&stack.log, j2, ExitReason::Exited, 0, Some(r2_id));
    let p2 = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{}", format_build_id(j2)),
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(p2.status, 200, "{}", p2.body);

    // Build 4 must carry r3.build_index (newer by JobId), not regress to r2.build_index.
    let j4 = submit_named(&k1);
    assert_eq!(spec_of(j4).cache_index_blob, Some(r3.build_index));

    // Tenant 2 submitting with the same name carries NO cache index.
    let j_t2 = submit_named(&k2);
    assert_eq!(spec_of(j_t2).cache_index_blob, None);
}

#[test]
fn named_submit_retry_is_idempotent_after_cache_advances() {
    let tenants = TenantRegistry::new();
    let k1 = add_tenant(&tenants, 1, "t1");
    let _k2 = add_tenant(&tenants, 2, "t2");
    let admin_key = "admin-retry-key";
    let stack = TestStack::new(|cfg, _, _| {
        cfg.with_tenants(tenants)
            .with_api_key(Some(admin_key.to_owned()))
    });
    let tar = simple_context_tar();

    // Exercise both a registered tenant key (known_request_job fast path) and the admin key
    // targeting DEFAULT_TENANT_ID (shard-log dedup path without known_requests).
    for (idx, key) in [Some(k1.as_str()), Some(admin_key)].into_iter().enumerate() {
        let up = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds/contexts",
            key,
            &[],
            &tar,
        );
        assert_eq!(up.status, 201, "upload case {idx}: {}", up.body);
        let ctx = up.field("context_id").unwrap().to_owned();

        let idem_key = format!("retry-idem-case-{idx}");
        let jobs_before = stack.log.list_jobs().len();
        let submit_body = format!(
            r#"{{"context_id":"{ctx}","name":"retry-img","dockerfile_path":"Dockerfile","vcpus":1.5}}"#
        );

        let sub1 = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            key,
            &[
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &idem_key),
            ],
            submit_body.as_bytes(),
        );
        assert_eq!(sub1.status, 202, "submit case {idx}: {}", sub1.body);
        let build1_str = sub1.field("id").unwrap().to_owned();
        let job1 = parse_build_id_str(&build1_str);
        assert_eq!(stack.log.list_jobs().len(), jobs_before + 1);

        // Complete and poll the build so the named cache advances.
        let (r1_id, r1) = store_receipt(&stack.store, format!("retry-{idx}").as_bytes(), 0, 1, 1);
        record_placement(&stack.log, job1);
        record_exit(&stack.log, job1, ExitReason::Exited, 0, Some(r1_id));
        let poll = send_request(
            stack.addr(),
            "GET",
            &format!("/v1/image-builds/{build1_str}"),
            key,
            &[],
            b"",
        );
        assert_eq!(poll.status, 200, "poll case {idx}: {}", poll.body);

        // Retry identical submit after cache advance: 202, same build id, no second log record.
        let retry = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            key,
            &[
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &idem_key),
            ],
            submit_body.as_bytes(),
        );
        assert_eq!(retry.status, 202, "retry case {idx}: {}", retry.body);
        assert_eq!(retry.field("id"), Some(build1_str.as_str()));
        assert_eq!(
            stack.log.list_jobs().len(),
            jobs_before + 1,
            "idempotent retry must not append a second create record on the log"
        );

        // Any change in caller-sent fields with the same Idempotency-Key still returns 409.
        let conflict_bodies = [
            format!(
                r#"{{"context_id":"{ctx}","name":"retry-img","dockerfile_path":"Dockerfile.alt","vcpus":1.5}}"#
            ),
            format!(
                r#"{{"context_id":"{ctx}","name":"other-img","dockerfile_path":"Dockerfile","vcpus":1.5}}"#
            ),
            format!(r#"{{"context_id":"{ctx}","dockerfile_path":"Dockerfile","vcpus":1.5}}"#),
            format!(
                r#"{{"context_id":"{ctx}","name":"retry-img","dockerfile_path":"Dockerfile","vcpus":2}}"#
            ),
            format!(
                r#"{{"context_id":"{ctx}","name":"retry-img","dockerfile_path":"Dockerfile","vcpus":1.5,"sensitive":true}}"#
            ),
        ];
        for bad in conflict_bodies {
            let conflict = send_request(
                stack.addr(),
                "POST",
                "/v1/image-builds",
                key,
                &[
                    ("Content-Type", "application/json"),
                    ("Idempotency-Key", &idem_key),
                ],
                bad.as_bytes(),
            );
            assert_eq!(
                conflict.status, 409,
                "case {idx} conflict body={bad}: {}",
                conflict.body
            );
            assert_eq!(conflict.error(), Some("request_id_conflict"));
        }
        assert_eq!(stack.log.list_jobs().len(), jobs_before + 1);

        // Idempotency keys are tenant-scoped: the admin key naming another tenant with the same
        // Idempotency-Key creates a distinct build for tenant 2 instead of returning tenant 1's build.
        let mut expected_jobs = jobs_before + 1;
        if key == Some(admin_key) {
            let up2 = send_request(
                stack.addr(),
                "POST",
                "/v1/image-builds/contexts?tenant_id=2",
                key,
                &[],
                &tar,
            );
            assert_eq!(up2.status, 201, "{}", up2.body);
            assert_eq!(up2.field("context_id"), Some(ctx.as_str()));
            let other = send_request(
                stack.addr(),
                "POST",
                "/v1/image-builds",
                key,
                &[
                    ("Content-Type", "application/json"),
                    ("Idempotency-Key", &idem_key),
                ],
                format!(
                    r#"{{"context_id":"{ctx}","name":"retry-img","dockerfile_path":"Dockerfile","vcpus":1.5,"tenant_id":2}}"#
                )
                .as_bytes(),
            );
            assert_eq!(other.status, 202, "{}", other.body);
            assert_ne!(other.field("id"), Some(build1_str.as_str()));
            expected_jobs += 1;
            assert_eq!(stack.log.list_jobs().len(), expected_jobs);
        }

        // Confirm the cache really did advance for a subsequent new Idempotency-Key.
        let fresh_idem_key = format!("fresh-idem-case-{idx}");
        let sub2 = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            key,
            &[
                ("Content-Type", "application/json"),
                ("Idempotency-Key", &fresh_idem_key),
            ],
            format!(
                r#"{{"context_id":"{ctx}","name":"retry-img","dockerfile_path":"Dockerfile","vcpus":1.5}}"#
            )
            .as_bytes(),
        );
        assert_eq!(sub2.status, 202, "fresh submit case {idx}: {}", sub2.body);
        let job2 = parse_build_id_str(sub2.field("id").unwrap());
        assert_ne!(job2, job1);
        let req2 = stack.log.query_job(job2).create_request.unwrap();
        let spec2 = ImageBuildSpec::load(
            stack.store.as_ref(),
            &BlobId::new(req2.blob_tag, req2.spec_digest),
        )
        .unwrap();
        assert_eq!(spec2.cache_index_blob, Some(r1.build_index));
        assert_eq!(stack.log.list_jobs().len(), expected_jobs + 1);
    }
}

// ---------------------------------------------------------------------------
// 4. Authorization matrix
// ---------------------------------------------------------------------------

#[test]
fn authorization_isolates_tenants_allows_admin_and_hides_sandboxes() {
    let tenants = TenantRegistry::new();
    let k1 = add_tenant(&tenants, 1, "t1");
    let k2 = add_tenant(&tenants, 2, "t2");
    let admin_key = "admin-secret-key-for-test";

    let stack = TestStack::new(|cfg, _, _| {
        cfg.with_tenants(tenants)
            .with_api_key(Some(admin_key.to_owned()))
    });
    let tar = simple_context_tar();

    // Unauthenticated requests refused with 401.
    let unauth_up = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[],
        &tar,
    );
    assert_eq!(unauth_up.status, 401);
    let unauth_sub = send_request(stack.addr(), "POST", "/v1/image-builds", None, &[], b"{}");
    assert_eq!(unauth_sub.status, 401);

    // Tenant 1 uploads context and submits build.
    let up = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&k1),
        &[],
        &tar,
    );
    assert_eq!(up.status, 201, "{}", up.body);
    let ctx = up.field("context_id").unwrap().to_owned();

    // Tenant 2 naming Tenant 1's context gets 404 context_not_found (same as unknown).
    let foreign_sub = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k2),
        &[],
        format!(r#"{{"context_id":"{ctx}"}}"#).as_bytes(),
    );
    assert_eq!(foreign_sub.status, 404, "{}", foreign_sub.body);
    assert_eq!(foreign_sub.error(), Some("context_not_found"));

    let unknown_ctx = format_build_context_id(&hash_data(b"never uploaded"));
    let unknown_sub = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k2),
        &[],
        format!(r#"{{"context_id":"{unknown_ctx}"}}"#).as_bytes(),
    );
    assert_eq!(unknown_sub.status, 404);
    assert_eq!(unknown_sub.error(), Some("context_not_found"));

    // Tenant 1 submits build.
    let sub1 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx}"}}"#).as_bytes(),
    );
    assert_eq!(sub1.status, 202, "{}", sub1.body);
    let build_str = sub1.field("id").unwrap().to_owned();

    // Tenant 2 cannot poll Tenant 1's build -> 404.
    let foreign_poll = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build_str}"),
        Some(&k2),
        &[],
        b"",
    );
    assert_eq!(foreign_poll.status, 404, "{}", foreign_poll.body);
    assert_eq!(foreign_poll.error(), Some("not_found"));

    // Admin key CAN poll Tenant 1's build -> 200.
    let admin_poll = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{build_str}"),
        Some(admin_key),
        &[],
        b"",
    );
    assert_eq!(admin_poll.status, 200, "{}", admin_poll.body);
    assert_eq!(admin_poll.field("id"), Some(build_str.as_str()));

    // Admin key can name a raw blob id in `base`, while a tenant key is refused.
    let raw_base = format_blob_id_hex(&stack.base_image);
    let tenant_raw = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx}","base":"{raw_base}"}}"#).as_bytes(),
    );
    assert_eq!(tenant_raw.status, 400, "{}", tenant_raw.body);
    assert_eq!(tenant_raw.error(), Some("invalid_request"));

    let admin_sub = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(admin_key),
        &[],
        format!(r#"{{"context_id":"{ctx}","tenant_id":1,"base":"{raw_base}"}}"#).as_bytes(),
    );
    assert_eq!(admin_sub.status, 202, "{}", admin_sub.body);

    // Tenant 1 creates a normal sandbox; polling its job_id on /v1/image-builds/<id> returns 400
    // (wrong prefix) and polling its re-encoded build-* id returns 404 (not an image build).
    let sb = send_request(
        stack.addr(),
        "POST",
        "/v1/sandboxes",
        Some(&k1),
        &[("Content-Type", "application/json")],
        br#"{"image":"alpine","command":["/bin/true"]}"#,
    );
    assert_eq!(sb.status, 201, "{}", sb.body);
    let sb_id = sb.field("job_id").unwrap().to_owned();
    let poll_sb_raw = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{sb_id}"),
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(poll_sb_raw.status, 400, "{}", poll_sb_raw.body);
    assert_eq!(poll_sb_raw.error(), Some("invalid_build_id"));

    let sb_job_id: JobId = sb_id.parse().expect("parse sandbox job_id");
    let poll_sb = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{}", format_build_id(sb_job_id)),
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(poll_sb.status, 404, "{}", poll_sb.body);
    assert_eq!(poll_sb.error(), Some("not_found"));

    // Tenant mismatch on submit and upload query.
    let mismatch_sub = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx}","tenant_id":2}}"#).as_bytes(),
    );
    assert_eq!(mismatch_sub.status, 403);
    assert_eq!(mismatch_sub.error(), Some("forbidden"));

    let mismatch_up = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts?tenant_id=2",
        Some(&k1),
        &[],
        &tar,
    );
    assert_eq!(mismatch_up.status, 403);
    assert_eq!(mismatch_up.error(), Some("forbidden"));
}

// ---------------------------------------------------------------------------
// 5. Context streaming: plain & gzip, Content-Length & chunked, truncated,
//    mid-stream byte & entry budget refusals before writer finishes
// ---------------------------------------------------------------------------

#[test]
fn context_upload_encodings_and_truncated_bodies() {
    let stack = TestStack::new(|cfg, _, _| cfg);
    let plain_tar = simple_context_tar();
    let gz_tar = gzip_stored(&plain_tar);

    let r_plain_cl = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[("Content-Type", "application/x-tar")],
        &plain_tar,
    );
    assert_eq!(r_plain_cl.status, 201, "{}", r_plain_cl.body);
    let expected_ctx = r_plain_cl.field("context_id").unwrap().to_owned();

    let mid = plain_tar.len() / 2;
    let r_plain_chunked = send_chunked_post(
        stack.addr(),
        "/v1/image-builds/contexts",
        None,
        &[&plain_tar[..mid], &plain_tar[mid..]],
        true,
    );
    assert_eq!(r_plain_chunked.status, 201, "{}", r_plain_chunked.body);
    assert_eq!(
        r_plain_chunked.field("context_id"),
        Some(expected_ctx.as_str())
    );

    let r_gz_cl = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[("Content-Type", "application/gzip")],
        &gz_tar,
    );
    assert_eq!(r_gz_cl.status, 201, "{}", r_gz_cl.body);
    assert_eq!(r_gz_cl.field("context_id"), Some(expected_ctx.as_str()));

    let gmid = gz_tar.len() / 2;
    let r_gz_chunked = send_chunked_post(
        stack.addr(),
        "/v1/image-builds/contexts",
        None,
        &[&gz_tar[..gmid], &gz_tar[gmid..]],
        true,
    );
    assert_eq!(r_gz_chunked.status, 201, "{}", r_gz_chunked.body);
    assert_eq!(
        r_gz_chunked.field("context_id"),
        Some(expected_ctx.as_str())
    );

    // Truncated Content-Length body (client closes early).
    {
        let mut s = TcpStream::connect(stack.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            stack.addr(),
            plain_tar.len() + 4096
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&plain_tar[..600]).unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let resp = read_response(s);
        assert_eq!(resp.status, 400, "truncated CL: {}", resp.body);
        assert_eq!(resp.error(), Some("truncated_body"));
    }

    // Truncated chunked body (missing final 0\r\n\r\n even after complete tar payload).
    let trunc_chunked = send_chunked_post(
        stack.addr(),
        "/v1/image-builds/contexts",
        None,
        &[&plain_tar],
        false,
    );
    assert_eq!(
        trunc_chunked.status, 400,
        "truncated chunked: {}",
        trunc_chunked.body
    );
    assert_eq!(trunc_chunked.error(), Some("truncated_body"));

    // Truncated gzip body cut mid-archive with exact Content-Length.
    let trunc_gz = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[("Content-Type", "application/gzip")],
        &gz_tar[..gz_tar.len() / 2],
    );
    assert_eq!(trunc_gz.status, 400, "truncated gz: {}", trunc_gz.body);
    assert_eq!(trunc_gz.error(), Some("truncated_body"));

    // Empty body and corrupt garbage.
    let empty = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[],
        b"",
    );
    assert_eq!(empty.status, 400);
    assert_eq!(empty.error(), Some("invalid_archive"));

    let empty_chunked =
        send_chunked_post(stack.addr(), "/v1/image-builds/contexts", None, &[], true);
    assert_eq!(empty_chunked.status, 400);
    assert_eq!(empty_chunked.error(), Some("invalid_archive"));
}

#[test]
fn context_byte_budget_refused_while_streaming_before_writer_finishes() {
    const BYTE_BUDGET: u64 = 32 * 1024;
    let stack = TestStack::new(|cfg, _, _| cfg.with_context_upload_limits(BYTE_BUDGET, 1000));

    let stream = TcpStream::connect(stack.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer_stream = stream.try_clone().expect("clone tcp stream");
    writer_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let stop_writer = Arc::new(AtomicBool::new(false));
    let writer_finished = Arc::new(AtomicBool::new(false));
    let chunks_sent = Arc::new(AtomicUsize::new(0));

    let stop_flag = Arc::clone(&stop_writer);
    let finished_flag = Arc::clone(&writer_finished);
    let sent_counter = Arc::clone(&chunks_sent);
    let addr = stack.addr();

    // Stream a single 32 MiB tar file in 8 KiB HTTP chunks; stop only when the socket fails or
    // the reader receives the refusal response.
    const TOTAL_CHUNKS: usize = 4096; // 32 MiB
    let writer = thread::spawn(move || {
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        if writer_stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let hdr = tar_header("big.bin", (TOTAL_CHUNKS * 8192) as u64);
        let prefix = format!("{:x}\r\n", hdr.len());
        if writer_stream.write_all(prefix.as_bytes()).is_err()
            || writer_stream.write_all(&hdr).is_err()
            || writer_stream.write_all(b"\r\n").is_err()
        {
            return;
        }

        let block = [b'A'; 8192];
        let chunk_prefix = format!("{:x}\r\n", block.len());
        for i in 0..TOTAL_CHUNKS {
            if stop_flag.load(Ordering::Acquire) {
                return;
            }
            if writer_stream.write_all(chunk_prefix.as_bytes()).is_err()
                || writer_stream.write_all(&block).is_err()
                || writer_stream.write_all(b"\r\n").is_err()
            {
                return;
            }
            sent_counter.store(i + 1, Ordering::Release);
            // Yield gently after passing the budget so the server thread gets scheduled before
            // the writer can saturate the entire 32 MiB stream.
            if i >= 16 {
                thread::yield_now();
            }
        }
        finished_flag.store(true, Ordering::Release);
    });

    let start = Instant::now();
    let resp = read_response(stream);
    let elapsed = start.elapsed();
    let finished_before_resp = writer_finished.load(Ordering::Acquire);
    stop_writer.store(true, Ordering::Release);
    let _ = writer.join();

    assert!(
        elapsed < Duration::from_secs(5),
        "refusal took too long: {elapsed:?}"
    );
    assert_eq!(resp.status, 413, "expected 413: {}", resp.body);
    assert_eq!(resp.error(), Some("context_too_large"));
    assert!(
        !finished_before_resp,
        "server read the entire 32 MiB stream instead of refusing while streaming"
    );
    assert!(
        chunks_sent.load(Ordering::Acquire) < TOTAL_CHUNKS,
        "writer sent all {TOTAL_CHUNKS} chunks"
    );
}

#[test]
fn context_uncompressed_budget_refused_while_streaming_gzip_before_writer_finishes() {
    const UNCOMPRESSED_BUDGET: u64 = 64 * 1024;
    const TOTAL_FILE_BYTES: usize = 4 * 1024 * 1024;
    const FIRST_PHASE_BYTES: usize = 256 * 1024;
    let stack =
        TestStack::new(|cfg, _, _| cfg.with_context_upload_limits(UNCOMPRESSED_BUDGET, 1000));

    let stream = TcpStream::connect(stack.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer_stream = stream.try_clone().expect("clone tcp stream");
    writer_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let writer_finished = Arc::new(AtomicBool::new(false));
    let wire_bytes_sent = Arc::new(AtomicUsize::new(0));

    let writer_stop = Arc::clone(&stop_signal);
    let finished_flag = Arc::clone(&writer_finished);
    let wire_counter = Arc::clone(&wire_bytes_sent);
    let addr = stack.addr();

    let writer = thread::spawn(move || {
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/gzip\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        if writer_stream.write_all(head.as_bytes()).is_err() {
            return;
        }

        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        let hdr = tar_header("zeros.bin", TOTAL_FILE_BYTES as u64);
        gz.write_all(&hdr).expect("gz tar header");
        let zero_block = [0u8; 32 * 1024];
        let mut written = 0usize;
        while written < FIRST_PHASE_BYTES {
            let step = zero_block.len().min(FIRST_PHASE_BYTES - written);
            gz.write_all(&zero_block[..step]).expect("gz zeros");
            written += step;
        }
        gz.flush().expect("gz sync flush");

        let first_chunk = std::mem::take(gz.get_mut());
        assert!(!first_chunk.is_empty());
        let prefix = format!("{:x}\r\n", first_chunk.len());
        let chunk_wire = prefix.len() + first_chunk.len() + 2;
        if writer_stream.write_all(prefix.as_bytes()).is_err()
            || writer_stream.write_all(&first_chunk).is_err()
            || writer_stream.write_all(b"\r\n").is_err()
        {
            return;
        }
        wire_counter.fetch_add(chunk_wire, Ordering::AcqRel);

        // Wait for the reader to observe 413 without sleeping; if the uncompressed budget were
        // disabled, the timeout expires and we send the rest of the tiny compressed stream so the
        // server returns 201 and fails the test cleanly.
        let (lock, cv) = &*writer_stop;
        let guard = lock.lock().unwrap();
        let (guard, _) = cv
            .wait_timeout_while(guard, Duration::from_secs(1), |done| !*done)
            .unwrap();
        if *guard {
            return;
        }
        drop(guard);

        while written < TOTAL_FILE_BYTES {
            let step = zero_block.len().min(TOTAL_FILE_BYTES - written);
            gz.write_all(&zero_block[..step]).expect("gz rest zeros");
            written += step;
        }
        gz.write_all(&[0u8; 1024]).expect("gz tar eof");
        let rest_chunk = gz.finish().expect("gz finish");
        let rest_prefix = format!("{:x}\r\n", rest_chunk.len());
        let rest_wire = rest_prefix.len() + rest_chunk.len() + 2 + 5;
        if writer_stream.write_all(rest_prefix.as_bytes()).is_err()
            || writer_stream.write_all(&rest_chunk).is_err()
            || writer_stream.write_all(b"\r\n0\r\n\r\n").is_err()
        {
            return;
        }
        wire_counter.fetch_add(rest_wire, Ordering::AcqRel);
        finished_flag.store(true, Ordering::Release);
    });

    let start = Instant::now();
    let resp = read_response(stream);
    let elapsed = start.elapsed();
    let finished_before_resp = writer_finished.load(Ordering::Acquire);
    {
        let (lock, cv) = &*stop_signal;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let _ = writer.join();

    assert!(
        elapsed < Duration::from_secs(5),
        "refusal took too long: {elapsed:?}"
    );
    assert_eq!(resp.status, 413, "expected 413: {}", resp.body);
    assert_eq!(resp.error(), Some("context_too_large"));
    assert!(
        !finished_before_resp,
        "server read the entire compressed stream instead of refusing on uncompressed budget"
    );
    let wire_sent = wire_bytes_sent.load(Ordering::Acquire);
    assert!(
        wire_sent > 0 && (wire_sent as u64) < UNCOMPRESSED_BUDGET,
        "expected compressed wire bytes ({wire_sent}) to stay far under archive wire budget"
    );
}

#[test]
fn context_entry_budget_refused_while_streaming_before_writer_finishes() {
    const ENTRY_BUDGET: usize = 16;
    let stack =
        TestStack::new(|cfg, _, _| cfg.with_context_upload_limits(64 * 1024 * 1024, ENTRY_BUDGET));

    let stream = TcpStream::connect(stack.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer_stream = stream.try_clone().expect("clone tcp stream");
    writer_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let stop_writer = Arc::new(AtomicBool::new(false));
    let writer_finished = Arc::new(AtomicBool::new(false));
    let entries_sent = Arc::new(AtomicUsize::new(0));

    let stop_flag = Arc::clone(&stop_writer);
    let finished_flag = Arc::clone(&writer_finished);
    let sent_counter = Arc::clone(&entries_sent);
    let addr = stack.addr();

    const TOTAL_ENTRIES: usize = 50_000;
    let writer = thread::spawn(move || {
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        if writer_stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        for i in 0..TOTAL_ENTRIES {
            if stop_flag.load(Ordering::Acquire) {
                return;
            }
            let mut entry = Vec::with_capacity(1024);
            append_tar_entry(&mut entry, &format!("f{i:06}.txt"), b"x");
            let prefix = format!("{:x}\r\n", entry.len());
            if writer_stream.write_all(prefix.as_bytes()).is_err()
                || writer_stream.write_all(&entry).is_err()
                || writer_stream.write_all(b"\r\n").is_err()
            {
                return;
            }
            sent_counter.store(i + 1, Ordering::Release);
            if i >= ENTRY_BUDGET + 4 {
                thread::yield_now();
            }
        }
        finished_flag.store(true, Ordering::Release);
    });

    let start = Instant::now();
    let resp = read_response(stream);
    let elapsed = start.elapsed();
    let finished_before_resp = writer_finished.load(Ordering::Acquire);
    stop_writer.store(true, Ordering::Release);
    let _ = writer.join();

    assert!(
        elapsed < Duration::from_secs(5),
        "refusal took too long: {elapsed:?}"
    );
    assert_eq!(resp.status, 413, "expected 413: {}", resp.body);
    assert_eq!(resp.error(), Some("context_too_many_entries"));
    assert!(
        !finished_before_resp,
        "server read all {TOTAL_ENTRIES} entries instead of refusing while streaming"
    );
    assert!(
        entries_sent.load(Ordering::Acquire) < TOTAL_ENTRIES,
        "writer sent all {TOTAL_ENTRIES} entries"
    );
}

#[test]
fn context_upload_total_deadline_enforced_despite_trickle() {
    let stack = TestStack::new(|cfg, _, _| {
        cfg.with_request_read_timeout(Duration::from_secs(5))
            .with_context_upload_deadline(Duration::from_millis(250))
    });

    let stream = TcpStream::connect(stack.addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut writer_stream = stream.try_clone().expect("clone tcp stream");
    writer_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let stop_writer = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_writer);
    let addr = stack.addr();

    let writer = thread::spawn(move || {
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n"
        );
        if writer_stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let hdr = tar_header("slow.bin", 1024 * 1024);
        let prefix = format!("{:x}\r\n", hdr.len());
        if writer_stream.write_all(prefix.as_bytes()).is_err()
            || writer_stream.write_all(&hdr).is_err()
            || writer_stream.write_all(b"\r\n").is_err()
        {
            return;
        }
        let trickle = b"10\r\n0123456789abcdef\r\n";
        while !stop_flag.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(30));
            if stop_flag.load(Ordering::Acquire) || writer_stream.write_all(trickle).is_err() {
                return;
            }
        }
    });

    let start = Instant::now();
    let mut reader = BufReader::new(stream);
    let resp = read_response_from_reader(&mut reader);
    let elapsed = start.elapsed();
    stop_writer.store(true, Ordering::Release);
    let _ = writer.join();

    assert!(
        elapsed < Duration::from_secs(2),
        "total deadline should fire well before 5s idle timeout, took {elapsed:?}"
    );
    assert_eq!(resp.status, 408, "expected 408: {}", resp.body);
    assert_eq!(resp.error(), Some("request_timeout"));
    assert_eq!(resp.header("connection"), Some("close"));
    assert_socket_closed(&mut reader);
}

#[test]
fn context_upload_chunked_extensions_and_framing_wire_budget() {
    const BYTE_BUDGET: u64 = 32 * 1024;
    let stack = TestStack::new(|cfg, _, _| cfg.with_context_upload_limits(BYTE_BUDGET, 1000));
    let addr = stack.addr();

    // 1. A chunk extension longer than the small extension bound is refused with 400.
    {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let long_ext = "x".repeat(512);
        let req = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n1;ext={long_ext}\r\na\r\n0\r\n\r\n"
        );
        let _ = s.write_all(req.as_bytes());
        let mut reader = BufReader::new(s);
        let resp = read_response_from_reader(&mut reader);
        assert_eq!(resp.status, 400, "long chunk extension: {}", resp.body);
        assert_eq!(resp.error(), Some("bad_request"));
        assert_eq!(resp.header("connection"), Some("close"));
        assert_socket_closed(&mut reader);
    }

    // 2. One-byte chunks with legal extensions still count framing bytes against the wire budget:
    //    only 2048 payload bytes (far under BYTE_BUDGET), but > 96 KiB total wire bytes -> 413.
    {
        let stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut writer_stream = stream.try_clone().expect("clone");
        writer_stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let stop_writer = Arc::new(AtomicBool::new(false));
        let chunks_sent = Arc::new(AtomicUsize::new(0));
        let stop_flag = Arc::clone(&stop_writer);
        let sent_counter = Arc::clone(&chunks_sent);

        let writer = thread::spawn(move || {
            let head = format!(
                "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            );
            if writer_stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            let ext = "e".repeat(200);
            let tar = build_tar(&[("a.bin", &[b'A'; 2048])]);
            for (i, &byte) in tar.iter().enumerate() {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                let prefix = format!("1;x={ext}\r\n");
                if writer_stream.write_all(prefix.as_bytes()).is_err()
                    || writer_stream.write_all(&[byte]).is_err()
                    || writer_stream.write_all(b"\r\n").is_err()
                {
                    return;
                }
                sent_counter.store(i + 1, Ordering::Release);
                if i >= 512 {
                    thread::yield_now();
                }
            }
            let _ = writer_stream.write_all(b"0\r\n\r\n");
        });

        let mut reader = BufReader::new(stream);
        let resp = read_response_from_reader(&mut reader);
        stop_writer.store(true, Ordering::Release);
        let _ = writer.join();

        assert_eq!(resp.status, 413, "framing wire budget: {}", resp.body);
        assert_eq!(resp.error(), Some("context_too_large"));
        assert_eq!(resp.header("connection"), Some("close"));
        assert_socket_closed(&mut reader);
    }
}

#[test]
fn context_upload_concurrency_slot_limit() {
    const LIMIT: usize = 2;
    let stack = TestStack::new(|cfg, _, _| cfg.with_max_concurrent_context_uploads(LIMIT));
    let addr = stack.addr();
    let tar = simple_context_tar();
    assert!(tar.len() > 512);

    let open_partial_upload = || -> (TcpStream, BufReader<TcpStream>) {
        let mut s = TcpStream::connect(addr).expect("connect holder");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nExpect: 100-continue\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        s.write_all(head.as_bytes()).expect("write holder head");

        let mut reader = BufReader::new(s.try_clone().expect("clone holder"));
        let mut status = String::new();
        reader.read_line(&mut status).expect("read 100 Continue");
        assert!(
            status.starts_with("HTTP/1.1 100 "),
            "expected 100 Continue for active upload slot, got {status:?}"
        );
        let mut blank = String::new();
        reader.read_line(&mut blank).expect("read 100 blank line");
        assert_eq!(blank, "\r\n");

        let part = &tar[..512];
        let prefix = format!("{:x}\r\n", part.len());
        s.write_all(prefix.as_bytes()).expect("chunk prefix");
        s.write_all(part).expect("partial body");
        s.write_all(b"\r\n").expect("chunk crlf");
        (s, reader)
    };

    let (mut h1, mut h1_reader) = open_partial_upload();
    let (mut h2, mut h2_reader) = open_partial_upload();
    assert_eq!(stack.server.active_context_uploads(), LIMIT);

    // Next upload over the limit must get 503 too_many_uploads with Retry-After: 1
    // immediately without 100 Continue or reading any body bytes, and close the connection.
    {
        let mut rejected = TcpStream::connect(addr).expect("connect rejected");
        rejected
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        rejected
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = format!(
            "POST /v1/image-builds/contexts HTTP/1.1\r\nHost: {addr}\r\nExpect: 100-continue\r\nContent-Length: 1048576\r\nConnection: keep-alive\r\n\r\n"
        );
        rejected.write_all(head.as_bytes()).expect("write head");
        let mut reader = BufReader::new(rejected);
        let resp = read_response_from_reader(&mut reader);
        assert_eq!(resp.status, 503, "expected 503: {}", resp.body);
        assert_eq!(resp.error(), Some("too_many_uploads"));
        assert_eq!(resp.header("retry-after"), Some("1"));
        assert_eq!(resp.header("connection"), Some("close"));
        assert_socket_closed(&mut reader);
    }

    // Release one active upload by finishing its body; its slot frees and the next upload succeeds.
    let rest = &tar[512..];
    let rest_prefix = format!("{:x}\r\n", rest.len());
    h1.write_all(rest_prefix.as_bytes()).expect("h1 rest len");
    h1.write_all(rest).expect("h1 rest body");
    h1.write_all(b"\r\n0\r\n\r\n").expect("h1 finish");
    let h1_resp = read_response_from_reader(&mut h1_reader);
    assert_eq!(h1_resp.status, 201, "holder 1: {}", h1_resp.body);
    drop(h1);
    drop(h1_reader);

    let deadline = Instant::now() + Duration::from_secs(5);
    while stack.server.active_context_uploads() != LIMIT - 1 && Instant::now() < deadline {
        thread::yield_now();
    }
    assert_eq!(stack.server.active_context_uploads(), LIMIT - 1);

    let next = send_request(
        addr,
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[("Content-Type", "application/x-tar")],
        &tar,
    );
    assert_eq!(next.status, 201, "upload after slot release: {}", next.body);

    // Finish holder 2 cleanly so active_context_uploads returns to 0.
    h2.write_all(rest_prefix.as_bytes()).expect("h2 rest len");
    h2.write_all(rest).expect("h2 rest body");
    h2.write_all(b"\r\n0\r\n\r\n").expect("h2 finish");
    let h2_resp = read_response_from_reader(&mut h2_reader);
    assert_eq!(h2_resp.status, 201, "holder 2: {}", h2_resp.body);
    drop(h2);
    drop(h2_reader);

    let deadline = Instant::now() + Duration::from_secs(5);
    while stack.server.active_context_uploads() != 0 && Instant::now() < deadline {
        thread::yield_now();
    }
    assert_eq!(stack.server.active_context_uploads(), 0);
}

// ---------------------------------------------------------------------------
// 6. Expiry via injected clock (no sleeping)
// ---------------------------------------------------------------------------

#[test]
fn unreferenced_context_expires_after_grace_while_referenced_persists() {
    let now_ms = Arc::new(AtomicU64::new(1_700_000_000_000));
    let clock = Arc::clone(&now_ms);
    let store = ImageBuildStore::new()
        .with_clock(Arc::new(move || clock.load(Ordering::Acquire)))
        .with_context_grace(Duration::from_secs(3600));

    let stack = TestStack::new(|cfg, _, _| cfg.with_image_builds(store));
    let tar_a = build_tar(&[("Dockerfile", b"FROM scratch\n"), ("a.txt", b"a")]);
    let tar_b = build_tar(&[("Dockerfile", b"FROM scratch\n"), ("b.txt", b"b")]);

    let up_a = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[],
        &tar_a,
    );
    let up_b = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[],
        &tar_b,
    );
    assert_eq!(up_a.status, 201);
    assert_eq!(up_b.status, 201);
    let ctx_a = up_a.field("context_id").unwrap().to_owned();
    let ctx_b = up_b.field("context_id").unwrap().to_owned();

    // Reference context A before expiry.
    let sub_a1 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[],
        format!(r#"{{"context_id":"{ctx_a}"}}"#).as_bytes(),
    );
    assert_eq!(sub_a1.status, 202, "{}", sub_a1.body);

    // Advance injected clock by exactly 1 hour (3_600_000 ms).
    now_ms.fetch_add(3_600_000, Ordering::AcqRel);

    // Unreferenced context B is now expired (409 context_expired).
    let sub_b_exp = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[],
        format!(r#"{{"context_id":"{ctx_b}"}}"#).as_bytes(),
    );
    assert_eq!(sub_b_exp.status, 409, "{}", sub_b_exp.body);
    assert_eq!(sub_b_exp.error(), Some("context_expired"));

    // Context A was already referenced so it stays usable.
    let sub_a2 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[],
        format!(r#"{{"context_id":"{ctx_a}"}}"#).as_bytes(),
    );
    assert_eq!(sub_a2.status, 202, "{}", sub_a2.body);

    // Re-uploading context B refreshes its upload timestamp and makes it usable again.
    let up_b2 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[],
        &tar_b,
    );
    assert_eq!(up_b2.status, 201);
    let sub_b_ok = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[],
        format!(r#"{{"context_id":"{ctx_b}"}}"#).as_bytes(),
    );
    assert_eq!(sub_b_ok.status, 202, "{}", sub_b_ok.body);
}

// ---------------------------------------------------------------------------
// 7. Every refusal: no blob store, aliases, OCI refs, unknown/invalid fields,
//    quotas, store caps, and HTTP methods
// ---------------------------------------------------------------------------

#[test]
fn refuses_when_no_blob_store_configured() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let server = ApiServer::start(ApiConfig::new(listen, ApiBackend::EmbeddedLog(log)))
        .expect("start ApiServer without blob store");
    let tar = simple_context_tar();

    let up = send_request(
        server.local_addr(),
        "POST",
        "/v1/image-builds/contexts",
        None,
        &[],
        &tar,
    );
    assert_eq!(up.status, 501, "{}", up.body);
    assert_eq!(up.error(), Some("blob_store_unavailable"));

    let fake_ctx = format_build_context_id(&hash_data(b"ctx"));
    let sub = send_request(
        server.local_addr(),
        "POST",
        "/v1/image-builds",
        None,
        &[],
        format!(r#"{{"context_id":"{fake_ctx}"}}"#).as_bytes(),
    );
    assert_eq!(sub.status, 501, "{}", sub.body);
    assert_eq!(sub.error(), Some("blob_store_unavailable"));
}

#[test]
fn refuses_invalid_fields_aliases_oci_refs_quotas_and_store_caps() {
    let tenants = TenantRegistry::new();
    let mut rec = TenantRecord::new(1, "quota-tenant", TenantQuotaMode::HomeShard);
    rec.spot = TierQuota::new(1, 100, 2048).with_burst(100);
    rec.on_demand = TierQuota::new(1, 100, 2048).with_burst(100);
    tenants.create_tenant(rec).unwrap();
    let k1 = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;

    let store = ImageBuildStore::new()
        .with_max_contexts_per_tenant(2)
        .with_max_build_names_per_tenant(1);
    let stack = TestStack::new(|cfg, _, _| cfg.with_tenants(tenants).with_image_builds(store));
    let tar1 = build_tar(&[("Dockerfile", b"FROM scratch\n"), ("f1", b"1")]);
    let tar2 = build_tar(&[("Dockerfile", b"FROM scratch\n"), ("f2", b"2")]);
    let tar3 = build_tar(&[("Dockerfile", b"FROM scratch\n"), ("f3", b"3")]);

    let up1 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&k1),
        &[],
        &tar1,
    );
    assert_eq!(up1.status, 201, "{}", up1.body);
    let ctx1 = up1.field("context_id").unwrap().to_owned();

    let up2 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&k1),
        &[],
        &tar2,
    );
    assert_eq!(up2.status, 201, "{}", up2.body);

    // Third distinct context hits per-tenant context cap (429 too_many_contexts).
    let up3 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/contexts",
        Some(&k1),
        &[],
        &tar3,
    );
    assert_eq!(up3.status, 429, "{}", up3.body);
    assert_eq!(up3.error(), Some("too_many_contexts"));

    // Unknown and removed top-level and platform fields.
    for (body, expected_field) in [
        (
            format!(r#"{{"context_id":"{ctx1}","mystery":true}}"#),
            "mystery",
        ),
        (format!(r#"{{"context":"{ctx1}"}}"#), "context"),
        (
            format!(r#"{{"context_id":"{ctx1}","request_id":"11111111111111111111111111111111"}}"#),
            "request_id",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","shape_class":1}}"#),
            "shape_class",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","policy_id":1}}"#),
            "policy_id",
        ),
    ] {
        let unknown_top = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            Some(&k1),
            &[],
            body.as_bytes(),
        );
        assert_eq!(unknown_top.status, 400, "body={body}: {}", unknown_top.body);
        assert_eq!(unknown_top.error(), Some("invalid_request"));
        assert!(
            unknown_top.message().unwrap_or("").contains(expected_field),
            "expected `{expected_field}` in {:?}",
            unknown_top.message()
        );
    }

    let unknown_plat = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx1}","platform":{{"bogus":"x"}}}}"#).as_bytes(),
    );
    assert_eq!(unknown_plat.status, 400, "{}", unknown_plat.body);
    assert_eq!(unknown_plat.error(), Some("invalid_request"));
    assert!(
        unknown_plat
            .message()
            .unwrap_or("")
            .contains("platform.bogus")
    );

    // Unknown alias and configured alias whose blob is absent.
    for alias in ["no-such-alias", "gone"] {
        let resp = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            Some(&k1),
            &[],
            format!(r#"{{"context_id":"{ctx1}","base":"{alias}"}}"#).as_bytes(),
        );
        assert_eq!(resp.status, 400, "alias={alias}: {}", resp.body);
        assert_eq!(resp.error(), Some("unknown_alias"));
    }

    // Remote OCI references refused with 501 oci_ref_unsupported.
    for base_json in [
        r#""alpine:3.19""#,
        r#""docker.io/library/alpine""#,
        r#""ghcr.io/org/img@sha256:0000""#,
        r#"{"oci_ref":"alpine:3.19"}"#,
    ] {
        let resp = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            Some(&k1),
            &[],
            format!(r#"{{"context_id":"{ctx1}","base":{base_json}}}"#).as_bytes(),
        );
        assert_eq!(resp.status, 501, "base={base_json}: {}", resp.body);
        assert_eq!(resp.error(), Some("oci_ref_unsupported"));
    }

    // Invalid fields (each must name the offending field).
    let invalid_cases = [
        (r#"{}"#.to_owned(), "context_id"),
        (r#"{"context_id":"not-opaque"}"#.to_owned(), "context_id"),
        (
            format!(r#"{{"context_id":"{ctx1}","dockerfile_path":"../escape"}}"#),
            "dockerfile_path",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","build_args":{{"A":123}}}}"#),
            "build_args",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","target_stage":""}}"#),
            "target_stage",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","no_cache":"yes"}}"#),
            "no_cache",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","platform":{{"os":"darwin"}}}}"#),
            "platform.os",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","platform":{{"architecture":"mips"}}}}"#),
            "platform.architecture",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","name":"bad/name"}}"#),
            "name",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","cpu_millis":0}}"#),
            "cpu_millis",
        ),
        (
            format!(r#"{{"context_id":"{ctx1}","memory_mib":0}}"#),
            "memory_mib",
        ),
    ];
    for (body, expected_field) in invalid_cases {
        let resp = send_request(
            stack.addr(),
            "POST",
            "/v1/image-builds",
            Some(&k1),
            &[],
            body.as_bytes(),
        );
        assert_eq!(resp.status, 400, "body={body}: {}", resp.body);
        assert_eq!(resp.error(), Some("invalid_request"));
        assert!(
            resp.message().unwrap_or("").contains(expected_field),
            "expected `{expected_field}` in message {:?}",
            resp.message()
        );
    }

    // Wrong HTTP methods return 405.
    let m1 = send_request(stack.addr(), "GET", "/v1/image-builds", Some(&k1), &[], b"");
    assert_eq!(m1.status, 405);
    let m2 = send_request(
        stack.addr(),
        "GET",
        "/v1/image-builds/contexts",
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(m2.status, 405);
    let m3 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds/0:1",
        Some(&k1),
        &[],
        b"{}",
    );
    assert_eq!(m3.status, 405);

    // Quota enforcement (max_concurrent_jobs = 1) + per-tenant build name cap (= 1).
    let ok1 = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx1}","name":"n1"}}"#).as_bytes(),
    );
    assert_eq!(ok1.status, 202, "{}", ok1.body);
    let j1 = parse_build_id_str(ok1.field("id").unwrap());

    // Second concurrent spot build exceeds quota -> 403 quota_exceeded.
    let q_denied = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx1}","name":"n1"}}"#).as_bytes(),
    );
    assert_eq!(q_denied.status, 403, "{}", q_denied.body);
    assert_eq!(q_denied.error(), Some("quota_exceeded"));

    // Finish j1 so quota frees and named cache entry "n1" is recorded (filling max_build_names=1).
    let (r1_id, _) = store_receipt(&stack.store, b"cap", 0, 1, 0);
    record_placement(&stack.log, j1);
    record_exit(&stack.log, j1, ExitReason::Exited, 0, Some(r1_id));
    let p1 = send_request(
        stack.addr(),
        "GET",
        &format!("/v1/image-builds/{}", format_build_id(j1)),
        Some(&k1),
        &[],
        b"",
    );
    assert_eq!(p1.status, 200, "{}", p1.body);

    // A second distinct build name hits max_build_names_per_tenant -> 429 too_many_build_names.
    let name_cap = send_request(
        stack.addr(),
        "POST",
        "/v1/image-builds",
        Some(&k1),
        &[],
        format!(r#"{{"context_id":"{ctx1}","name":"n2"}}"#).as_bytes(),
    );
    assert_eq!(name_cap.status, 429, "{}", name_cap.body);
    assert_eq!(name_cap.error(), Some("too_many_build_names"));
}

// ---------------------------------------------------------------------------
// 8. End-to-end test with real rvisor-infra-scheduler and rvisor-worker (Linux)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod real_e2e {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::OnceLock;

    use super::*;

    /// Terminates and reaps the exact spawned child PID on drop.
    struct ChildGuard(Child);

    impl ChildGuard {
        fn spawn(cmd: &mut Command) -> Self {
            Self(
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .expect("spawn stack process"),
            )
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-TERM", &self.0.id().to_string()])
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && matches!(self.0.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn ensure_sibling_bins() -> (PathBuf, PathBuf) {
        static BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
        BINS.get_or_init(|| {
            let api_bin = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-infra-api"));
            let bin_dir = api_bin.parent().expect("profile dir").to_path_buf();
            let sched = bin_dir.join("rvisor-infra-scheduler");
            let worker = bin_dir.join("rvisor-worker");
            if !sched.is_file() || !worker.is_file() {
                let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                let mut cmd = Command::new(env!("CARGO"));
                cmd.current_dir(root).args([
                    "build",
                    "-p",
                    "rvisor-infra-scheduler",
                    "-p",
                    "rvisor-worker",
                ]);
                if bin_dir.file_name().is_some_and(|n| n == "release") {
                    cmd.arg("--release");
                }
                let status = cmd
                    .status()
                    .expect("build rvisor-infra-scheduler and rvisor-worker");
                assert!(
                    status.success(),
                    "failed to build scheduler/worker binaries: {status}"
                );
            }
            assert!(sched.is_file(), "missing {}", sched.display());
            assert!(worker.is_file(), "missing {}", worker.display());
            (sched, worker)
        })
        .clone()
    }

    fn wait_for_addr_file(path: &Path) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(s) = fs::read_to_string(path)
                && let Ok(addr) = s.trim().parse()
            {
                return addr;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("{} was not written in time", path.display());
    }

    fn poll_until_exited(addr: SocketAddr, key: &str, job_id: &str) -> Resp {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let resp = send_request(
                addr,
                "GET",
                &format!("/v1/image-builds/{job_id}"),
                Some(key),
                &[],
                b"",
            );
            assert_eq!(resp.status, 200, "poll {job_id}: {}", resp.body);
            if resp.field("state") == Some("exited") {
                return resp;
            }
            assert!(
                Instant::now() < deadline,
                "image build {job_id} did not exit within 30s; last response: {}",
                resp.body
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn end_to_end_real_scheduler_and_worker_builds_and_caches() {
        let (sched_bin, worker_bin) = ensure_sibling_bins();

        let tmp = temp_dir("e2e-real");
        let sched_dir = tmp.path().join("sched");
        let blob_dir = tmp.path().join("blobs");
        let journal_dir = tmp.path().join("journal");
        fs::create_dir_all(&sched_dir).expect("mkdir sched");
        fs::create_dir_all(&blob_dir).expect("mkdir blobs");
        fs::create_dir_all(&journal_dir).expect("mkdir journal");

        let sched_addr_file = tmp.path().join("sched.addr");
        let _scheduler = ChildGuard::spawn(
            Command::new(&sched_bin)
                .args(["--listen", "127.0.0.1:0", "--lease-duration-ms", "60000"])
                .arg("--state-dir")
                .arg(&sched_dir)
                .arg("--addr-file")
                .arg(&sched_addr_file),
        );
        let sched_addr = wait_for_addr_file(&sched_addr_file);

        let _worker = ChildGuard::spawn(
            Command::new(&worker_bin)
                .args(["--control-plane", &sched_addr.to_string()])
                .args(["--listen", "127.0.0.1:0"])
                .arg("--blob-dir")
                .arg(&blob_dir)
                .arg("--journal-dir")
                .arg(&journal_dir)
                .arg("--warden-bin")
                .arg(tmp.path().join("no-warden")),
        );

        let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
        let tenants = TenantRegistry::new();
        let tenant_key = add_tenant(&tenants, 42, "builder");
        let admin_key = "e2e-admin-key";

        let api = ApiServer::start(
            ApiConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                ApiBackend::RemoteLog(sched_addr),
            )
            .with_api_key(Some(admin_key.to_owned()))
            .with_tenants(tenants)
            .with_spec_store(SpecStore::new(Arc::clone(&store) as Arc<dyn BlobStore>)),
        )
        .expect("start ApiServer");

        // Wait for the real worker to join the real scheduler.
        let join_deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let w = send_request(
                api.internal_addr(),
                "GET",
                "/internal/v1/workers",
                Some(admin_key),
                &[],
                b"",
            );
            if w.status == 200 && w.body.contains("worker_id") {
                break;
            }
            assert!(
                Instant::now() < join_deadline,
                "worker did not join scheduler within 20s; last /internal/v1/workers: {}",
                w.body
            );
            thread::sleep(Duration::from_millis(50));
        }

        // Upload a RUN-free build context tar.
        let ctx_tar = build_tar(&[
            (
                "Dockerfile",
                b"FROM scratch\nCOPY hello.txt /app/hello.txt\n",
            ),
            ("hello.txt", b"hello-from-api-e2e"),
        ]);
        let up = send_request(
            api.local_addr(),
            "POST",
            "/v1/image-builds/contexts",
            Some(&tenant_key),
            &[("Content-Type", "application/x-tar")],
            &ctx_tar,
        );
        assert_eq!(up.status, 201, "upload context: {}", up.body);
        let ctx_id = up.field("context_id").expect("context_id").to_owned();

        // First named build: executes on the real worker and produces the built image + cache.
        let submit_body = format!(r#"{{"context_id":"{ctx_id}","name":"e2e-app"}}"#);
        let sub1 = send_request(
            api.local_addr(),
            "POST",
            "/v1/image-builds",
            Some(&tenant_key),
            &[("Content-Type", "application/json")],
            submit_body.as_bytes(),
        );
        assert_eq!(sub1.status, 202, "submit 1: {}", sub1.body);
        let build1 = sub1.field("id").expect("build id 1").to_owned();

        let done1 = poll_until_exited(api.local_addr(), &tenant_key, &build1);
        assert_eq!(done1.field("reason"), Some("exited"), "{}", done1.body);
        assert_eq!(done1.u64_field("exit_code"), Some(0), "{}", done1.body);
        let image1_id = done1.field("image_id").expect("built image_id").to_owned();
        assert!(
            image1_id.starts_with("image-"),
            "expected image-* id: {image1_id}"
        );
        assert!(done1.field("image").is_none());
        assert!(done1.field("result").is_none());
        assert!(
            done1.u64_field("cache_misses").unwrap_or(0) > 0,
            "cold build should have cache misses: {}",
            done1.body
        );

        // Second unchanged submit with the same name: must hit cache on every step.
        let sub2 = send_request(
            api.local_addr(),
            "POST",
            "/v1/image-builds",
            Some(&tenant_key),
            &[("Content-Type", "application/json")],
            submit_body.as_bytes(),
        );
        assert_eq!(sub2.status, 202, "submit 2: {}", sub2.body);
        let build2 = sub2.field("id").expect("build id 2").to_owned();

        let done2 = poll_until_exited(api.local_addr(), &tenant_key, &build2);
        assert_eq!(done2.field("reason"), Some("exited"), "{}", done2.body);
        assert_eq!(done2.u64_field("exit_code"), Some(0), "{}", done2.body);
        assert_eq!(
            done2.field("image_id"),
            Some(image1_id.as_str()),
            "cached build should produce the same image_id: {}",
            done2.body
        );
        assert!(
            done2.u64_field("cache_hits").unwrap_or(0) > 0,
            "second build should report cache hits: {}",
            done2.body
        );
        assert_eq!(
            done2.u64_field("cache_misses"),
            Some(0),
            "unchanged second build should report zero cache misses: {}",
            done2.body
        );
    }
}
