#![forbid(unsafe_code)]

//! Integration tests for `rvisor_image::registry` (OCI Distribution v1.1 pull client):
//! - Local `MockOciRegistry` + separate-origin CDN server bound on `127.0.0.1:0`
//! - `WWW-Authenticate: Bearer` challenge -> token fetch -> per-scope token caching
//! - Private repository Basic auth sent to Bearer token endpoint
//! - Multi-platform OCI Image Index (`linux/amd64`, `linux/arm64/v8`, attestation skipping,
//!   missing platform error)
//! - Cross-origin `302` layer redirect verifying `Authorization` is stripped
//! - HTTP `Transfer-Encoding: chunked` and `Content-Length` responses
//! - SHA-256 manifest, config, and layer digest verification & tamper rejection
//! - Shared base-layer dedupe across 2 images (both warm client cache and cold client + warm store)
//! - Optional live HTTPS Docker Hub pull test (`RVISOR_LIVE_REGISTRY_TEST=1`)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, LocalDirStore, hex_decode_32, hex_encode};
use rvisor_image::{
    HttpRegistryTransport, ImageError, ImageReader, ImageRef, OciRegistryClient, PullOptions,
    RegistryAuth, RegistryHttpTransport, RegistryRequest, RegistryResponse, TargetPlatform,
    pull_oci_image,
};
use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};

#[path = "support/whiteout_cases.rs"]
mod whiteout_cases;
use whiteout_cases::{WhiteoutCase, whiteout_cases};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-oci-reg-test-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sha256_oci(bytes: &[u8]) -> String {
    let d: [u8; 32] = Sha256::digest(bytes).into();
    format!("sha256:{}", hex_encode(&d))
}

fn build_gzip_layer(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    {
        let mut tar = Builder::new(&mut gz);
        for &(path, data, mode) in files {
            let mut hdr = Header::new_ustar();
            hdr.set_entry_type(EntryType::Regular);
            hdr.set_size(data.len() as u64);
            hdr.set_mode(mode);
            hdr.set_uid(0);
            hdr.set_gid(0);
            hdr.set_mtime(1_700_000_000);
            hdr.set_cksum();
            tar.append_data(&mut hdr, path, data).expect("append tar");
        }
        tar.finish().expect("finish tar");
    }
    gz.finish().expect("finish gz")
}

fn build_raw_tar_layer(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut raw = Vec::new();
    {
        let mut tar = Builder::new(&mut raw);
        for &(path, data, mode) in files {
            let mut hdr = Header::new_ustar();
            hdr.set_entry_type(EntryType::Regular);
            hdr.set_size(data.len() as u64);
            hdr.set_mode(mode);
            hdr.set_uid(0);
            hdr.set_gid(0);
            hdr.set_mtime(1_700_000_000);
            hdr.set_cksum();
            tar.append_data(&mut hdr, path, data).expect("append tar");
        }
        tar.finish().expect("finish tar");
    }
    raw
}

// ---------------------------------------------------------------------------
// Local Mock OCI Distribution v1.1 Server + Separate-Origin CDN Blob Server
// ---------------------------------------------------------------------------

struct MockRegistryState {
    /// Expected Bearer token string.
    valid_token: String,
    /// Optional required Basic auth header value on `/token` (e.g. `"Basic dXNlcjpwYXNz"`).
    required_basic_on_token: Option<String>,
    /// `manifests[(repo, ref_or_digest)] = (content_type, bytes)`
    manifests: HashMap<(String, String), (String, Vec<u8>)>,
    /// `blobs[digest] = bytes`
    blobs: HashMap<String, Vec<u8>>,
    /// If true, serve manifests using HTTP `Transfer-Encoding: chunked`.
    chunked_manifests: bool,
    /// Redirect blob downloads to the separate CDN origin (`cdn_addr`) via `302 Found`.
    redirect_blobs_to_cdn: bool,
    cdn_addr: SocketAddr,
    /// Counters for assertions.
    token_requests: AtomicU64,
    cdn_blob_requests: Mutex<Vec<String>>,
    cdn_saw_auth_header: AtomicBool,
}

struct MockOciRegistry {
    registry_addr: SocketAddr,
    state: Arc<MockRegistryState>,
    stop: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
}

struct MockOciRegistryBuilder {
    valid_token: String,
    required_basic_on_token: Option<String>,
    manifests: HashMap<(String, String), (String, Vec<u8>)>,
    blobs: HashMap<String, Vec<u8>>,
    chunked_manifests: bool,
    redirect_blobs_to_cdn: bool,
}

impl MockOciRegistryBuilder {
    fn new(valid_token: &str) -> Self {
        Self {
            valid_token: valid_token.to_owned(),
            required_basic_on_token: None,
            manifests: HashMap::new(),
            blobs: HashMap::new(),
            chunked_manifests: true,
            redirect_blobs_to_cdn: true,
        }
    }

    fn require_basic_on_token(mut self, header_val: &str) -> Self {
        self.required_basic_on_token = Some(header_val.to_owned());
        self
    }

    fn add_blob(&mut self, digest: impl Into<String>, bytes: Vec<u8>) {
        self.blobs.insert(digest.into(), bytes);
    }

    fn add_manifest(
        &mut self,
        repo: &str,
        reference: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> String {
        let digest = sha256_oci(&bytes);
        self.manifests.insert(
            (repo.to_owned(), reference.to_owned()),
            (media_type.to_owned(), bytes.clone()),
        );
        self.manifests.insert(
            (repo.to_owned(), digest.clone()),
            (media_type.to_owned(), bytes),
        );
        digest
    }

    fn add_raw_manifest_override(
        &mut self,
        repo: &str,
        reference: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) {
        self.manifests.insert(
            (repo.to_owned(), reference.to_owned()),
            (media_type.to_owned(), bytes),
        );
    }

    fn start(self) -> MockOciRegistry {
        let reg_listener = TcpListener::bind("127.0.0.1:0").expect("bind registry");
        reg_listener
            .set_nonblocking(true)
            .expect("nonblocking registry");
        let registry_addr = reg_listener.local_addr().expect("reg addr");

        let cdn_listener = TcpListener::bind("127.0.0.1:0").expect("bind cdn");
        cdn_listener.set_nonblocking(true).expect("nonblocking cdn");
        let cdn_addr = cdn_listener.local_addr().expect("cdn addr");

        let state = Arc::new(MockRegistryState {
            valid_token: self.valid_token,
            required_basic_on_token: self.required_basic_on_token,
            manifests: self.manifests,
            blobs: self.blobs,
            chunked_manifests: self.chunked_manifests,
            redirect_blobs_to_cdn: self.redirect_blobs_to_cdn,
            cdn_addr,
            token_requests: AtomicU64::new(0),
            cdn_blob_requests: Mutex::new(Vec::new()),
            cdn_saw_auth_header: AtomicBool::new(false),
        });
        let stop = Arc::new(AtomicBool::new(false));

        let reg_state = Arc::clone(&state);
        let reg_stop = Arc::clone(&stop);
        let reg_thread = thread::spawn(move || {
            accept_loop(reg_listener, reg_stop, move |stream| {
                handle_registry_conn(stream, &reg_state, registry_addr);
            });
        });

        let cdn_state = Arc::clone(&state);
        let cdn_stop = Arc::clone(&stop);
        let cdn_thread = thread::spawn(move || {
            accept_loop(cdn_listener, cdn_stop, move |stream| {
                handle_cdn_conn(stream, &cdn_state);
            });
        });

        MockOciRegistry {
            registry_addr,
            state,
            stop,
            threads: vec![reg_thread, cdn_thread],
        }
    }
}

impl Drop for MockOciRegistry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn accept_loop<F>(listener: TcpListener, stop: Arc<AtomicBool>, handler: F)
where
    F: Fn(TcpStream),
{
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                handler(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok()? == 0 {
        return None;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Some((method, target, headers))
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, String)],
    body: &[u8],
    chunked: bool,
) {
    let _ = write!(stream, "HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        let _ = write!(stream, "{k}: {v}\r\n");
    }
    let _ = write!(stream, "Connection: close\r\n");
    if chunked {
        let _ = write!(stream, "Transfer-Encoding: chunked\r\n\r\n");
        for chunk in body.chunks(64) {
            let _ = write!(stream, "{:x}\r\n", chunk.len());
            let _ = stream.write_all(chunk);
            let _ = stream.write_all(b"\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let _ = write!(stream, "Content-Length: {}\r\n\r\n", body.len());
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn handle_registry_conn(mut stream: TcpStream, state: &MockRegistryState, reg_addr: SocketAddr) {
    let Some((_method, target, headers)) = read_request(&mut stream) else {
        return;
    };

    // Token endpoint: `/token?...`
    if target.starts_with("/token") {
        state.token_requests.fetch_add(1, Ordering::SeqCst);
        if let Some(req_basic) = &state.required_basic_on_token
            && headers.get("authorization").map(String::as_str) != Some(req_basic.as_str())
        {
            write_response(
                &mut stream,
                401,
                "Unauthorized",
                &[("Content-Type", "application/json".into())],
                br#"{"error":"invalid credentials"}"#,
                false,
            );
            return;
        }
        let body = format!(r#"{{"token":"{}","expires_in":300}}"#, state.valid_token);
        write_response(
            &mut stream,
            200,
            "OK",
            &[("Content-Type", "application/json".into())],
            body.as_bytes(),
            false,
        );
        return;
    }

    // Parse `/v2/<repo>/manifests/<ref>` or `/v2/<repo>/blobs/<digest>`
    let Some(after_v2) = target.strip_prefix("/v2/") else {
        write_response(&mut stream, 404, "Not Found", &[], b"not found", false);
        return;
    };

    let (repo, kind, item) = if let Some((r, tail)) = after_v2.rsplit_once("/manifests/") {
        (r, "manifests", tail)
    } else if let Some((r, tail)) = after_v2.rsplit_once("/blobs/") {
        (r, "blobs", tail)
    } else {
        write_response(&mut stream, 404, "Not Found", &[], b"not found", false);
        return;
    };

    let expected_auth = format!("Bearer {}", state.valid_token);
    if headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str()) {
        let challenge = format!(
            r#"Bearer realm="http://{reg_addr}/token",service="mock-registry",scope="repository:{repo}:pull""#
        );
        write_response(
            &mut stream,
            401,
            "Unauthorized",
            &[("WWW-Authenticate", challenge)],
            b"unauthorized",
            false,
        );
        return;
    }

    match kind {
        "manifests" => {
            if let Some((ct, bytes)) = state.manifests.get(&(repo.to_owned(), item.to_owned())) {
                let digest = sha256_oci(bytes);
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    &[
                        ("Content-Type", ct.clone()),
                        ("Docker-Content-Digest", digest),
                    ],
                    bytes,
                    state.chunked_manifests,
                );
            } else {
                write_response(
                    &mut stream,
                    404,
                    "Not Found",
                    &[],
                    b"manifest not found",
                    false,
                );
            }
        }
        "blobs" => {
            if !state.blobs.contains_key(item) {
                write_response(&mut stream, 404, "Not Found", &[], b"blob not found", false);
                return;
            }
            if state.redirect_blobs_to_cdn {
                let loc = format!("http://{}/cdn-blobs/{item}?sig=signed-url", state.cdn_addr);
                write_response(&mut stream, 302, "Found", &[("Location", loc)], b"", false);
            } else {
                let bytes = &state.blobs[item];
                write_response(
                    &mut stream,
                    200,
                    "OK",
                    &[("Content-Type", "application/octet-stream".into())],
                    bytes,
                    false,
                );
            }
        }
        _ => write_response(&mut stream, 404, "Not Found", &[], b"not found", false),
    }
}

fn handle_cdn_conn(mut stream: TcpStream, state: &MockRegistryState) {
    let Some((_method, target, headers)) = read_request(&mut stream) else {
        return;
    };

    // CRITICAL: verify that Authorization header was stripped across origin boundary!
    if headers.contains_key("authorization") {
        state.cdn_saw_auth_header.store(true, Ordering::SeqCst);
        write_response(
            &mut stream,
            400,
            "Bad Request",
            &[],
            b"Authorization header MUST NOT be sent to cross-origin CDN!",
            false,
        );
        return;
    }

    let path_only = target.split('?').next().unwrap_or("");
    let Some(digest) = path_only.strip_prefix("/cdn-blobs/") else {
        write_response(&mut stream, 404, "Not Found", &[], b"bad cdn path", false);
        return;
    };
    state
        .cdn_blob_requests
        .lock()
        .unwrap()
        .push(digest.to_owned());

    if let Some(bytes) = state.blobs.get(digest) {
        write_response(
            &mut stream,
            200,
            "OK",
            &[("Content-Type", "application/octet-stream".into())],
            bytes,
            false,
        );
    } else {
        write_response(
            &mut stream,
            404,
            "Not Found",
            &[],
            b"cdn blob not found",
            false,
        );
    }
}

fn make_image_manifest(
    config_digest: &str,
    config_len: usize,
    layers: &[(&str, usize, &str)],
) -> Vec<u8> {
    let layers_json: Vec<String> = layers
        .iter()
        .map(|(digest, size, mt)| {
            format!(r#"{{"mediaType":"{mt}","size":{size},"digest":"{digest}"}}"#)
        })
        .collect();
    format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","size":{config_len},"digest":"{config_digest}"}},"layers":[{}]}}"#,
        layers_json.join(",")
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Integration Tests
// ---------------------------------------------------------------------------

#[test]
fn mock_registry_multiplatform_bearer_redirect_and_auth_stripping() {
    let mut b = MockOciRegistryBuilder::new("secret-registry-jwt-token")
        .require_basic_on_token("Basic ZGV2OnMzY3JldA=="); // dev:s3cret

    // Shared base layer (gzip) + arch-specific upper layers (raw tar).
    let base_layer = build_gzip_layer(&[
        ("etc/os-release", b"NAME=rvisor-test\n", 0o644),
        ("bin/common", b"common-payload-bytes", 0o755),
    ]);
    let base_digest = sha256_oci(&base_layer);
    b.add_blob(&base_digest, base_layer.clone());

    let amd64_layer = build_raw_tar_layer(&[("bin/arch", b"x86_64-elf-binary", 0o755)]);
    let amd64_layer_digest = sha256_oci(&amd64_layer);
    b.add_blob(&amd64_layer_digest, amd64_layer.clone());

    let arm64_layer = build_gzip_layer(&[("bin/arch", b"aarch64-elf-binary", 0o755)]);
    let arm64_layer_digest = sha256_oci(&arm64_layer);
    b.add_blob(&arm64_layer_digest, arm64_layer.clone());

    let cfg_amd64 = br#"{"architecture":"amd64","os":"linux","config":{"Entrypoint":["/bin/arch"],"Cmd":["--run"],"Env":["ARCH=amd64"],"WorkingDir":"/app","User":"1000:1000"}}"#.to_vec();
    let cfg_amd64_digest = sha256_oci(&cfg_amd64);
    b.add_blob(&cfg_amd64_digest, cfg_amd64.clone());

    let cfg_arm64 = br#"{"architecture":"arm64","os":"linux","config":{"Entrypoint":["/bin/arch"],"Env":["ARCH=arm64"],"WorkingDir":"/"}}"#.to_vec();
    let cfg_arm64_digest = sha256_oci(&cfg_arm64);
    b.add_blob(&cfg_arm64_digest, cfg_arm64.clone());

    let mf_amd64 = make_image_manifest(
        &cfg_amd64_digest,
        cfg_amd64.len(),
        &[
            (
                &base_digest,
                base_layer.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
            (
                &amd64_layer_digest,
                amd64_layer.len(),
                "application/vnd.oci.image.layer.v1.tar",
            ),
        ],
    );
    let mf_amd64_digest = b.add_manifest(
        "org/app",
        "amd64",
        "application/vnd.oci.image.manifest.v1+json",
        mf_amd64.clone(),
    );

    let mf_arm64 = make_image_manifest(
        &cfg_arm64_digest,
        cfg_arm64.len(),
        &[
            (
                &base_digest,
                base_layer.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
            (
                &arm64_layer_digest,
                arm64_layer.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
        ],
    );
    let mf_arm64_digest = b.add_manifest(
        "org/app",
        "arm64",
        "application/vnd.oci.image.manifest.v1+json",
        mf_arm64.clone(),
    );

    // Multi-platform OCI Image Index with attestation manifest + amd64 + arm64/v8.
    let index_bytes = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[
            {{"mediaType":"application/vnd.oci.image.manifest.v1+json","size":10,"digest":"sha256:{att}","annotations":{{"vnd.docker.reference.type":"attestation-manifest"}},"platform":{{"architecture":"unknown","os":"unknown"}}}},
            {{"mediaType":"application/vnd.oci.image.manifest.v1+json","size":{amd_sz},"digest":"{mf_amd64_digest}","platform":{{"architecture":"amd64","os":"linux"}}}},
            {{"mediaType":"application/vnd.oci.image.manifest.v1+json","size":{arm_sz},"digest":"{mf_arm64_digest}","platform":{{"architecture":"arm64","os":"linux","variant":"v8"}}}}
        ]}}"#,
        att = "0".repeat(64),
        amd_sz = mf_amd64.len(),
        arm_sz = mf_arm64.len(),
    )
    .into_bytes();
    let index_digest = b.add_manifest(
        "org/app",
        "v1",
        "application/vnd.oci.image.index.v1+json",
        index_bytes,
    );

    let server = b.start();
    let tmp = TempDir::new("multiplatform");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let client = OciRegistryClient::new();

    let ref_str = format!("{}/org/app:v1", server.registry_addr);
    let image_ref = ImageRef::parse(&ref_str).expect("parse ref");

    // 1. Pull linux/amd64 with Basic credentials -> Bearer token exchange + cross-origin redirect!
    let opts_amd64 = PullOptions::default()
        .with_platform(TargetPlatform::parse("linux/amd64").unwrap())
        .with_auth(RegistryAuth::Basic {
            username: "dev".into(),
            password: "s3cret".into(),
        })
        .with_insecure_http(true);

    let res_amd64 = client
        .pull_image(&store, &image_ref, &opts_amd64)
        .expect("pull amd64");
    assert_eq!(res_amd64.manifest_digest, mf_amd64_digest);
    assert_eq!(
        res_amd64.index_digest.as_deref(),
        Some(index_digest.as_str())
    );
    assert_eq!(res_amd64.config.entrypoint, vec!["/bin/arch"]);
    assert_eq!(res_amd64.config.cmd, vec!["--run"]);
    assert_eq!(res_amd64.config.working_dir, "/app");
    assert_eq!(res_amd64.config.user, "1000:1000");
    assert_eq!(res_amd64.pull_stats.layers_total, 2);
    assert_eq!(res_amd64.pull_stats.layers_cached, 0);
    assert!(res_amd64.pull_stats.blobs_written >= 2);
    assert_eq!(res_amd64.pull_stats.blobs_reused, 0);

    // Verify CDN NEVER received Authorization header!
    assert!(!server.state.cdn_saw_auth_header.load(Ordering::SeqCst));
    // Verify token endpoint called ONLY ONCE (token cached for subsequent manifest/config/layer calls!).
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 1);

    let reader_amd64 = ImageReader::load(&store, &res_amd64.image_id).expect("load amd64");
    let arch_ino = reader_amd64.resolve_path("/bin/arch").unwrap().unwrap();
    assert_eq!(
        reader_amd64.read_file(&store, arch_ino).unwrap(),
        b"x86_64-elf-binary"
    );

    // 2. Pull linux/arm64 (variant omitted -> matches arm64/v8!) with SAME client ->
    //    shared base layer hits layer cache (0 CDN download for base_layer!), token STILL cached!
    let opts_arm64 = PullOptions::default()
        .with_platform(TargetPlatform::parse("linux/arm64").unwrap())
        .with_auth(RegistryAuth::Basic {
            username: "dev".into(),
            password: "s3cret".into(),
        })
        .with_insecure_http(true);

    let res_arm64 = client
        .pull_image(&store, &image_ref, &opts_arm64)
        .expect("pull arm64");
    assert_eq!(res_arm64.manifest_digest, mf_arm64_digest);
    assert_eq!(res_arm64.pull_stats.layers_total, 2);
    assert_eq!(res_arm64.pull_stats.layers_cached, 1);
    assert!(res_arm64.pull_stats.blobs_reused >= 1);
    assert_eq!(res_arm64.pull_stats.blobs_written, 1);
    // Token still cached -> still only 1 token request total!
    assert_eq!(server.state.token_requests.load(Ordering::SeqCst), 1);
    // Base layer was only downloaded ONCE from CDN across both pulls!
    let base_downloads = server
        .state
        .cdn_blob_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|d| d.as_str() == base_digest.as_str())
        .count();
    assert_eq!(base_downloads, 1);

    let reader_arm64 = ImageReader::load(&store, &res_arm64.image_id).expect("load arm64");
    let arm_ino = reader_arm64.resolve_path("/bin/arch").unwrap().unwrap();
    assert_eq!(
        reader_arm64.read_file(&store, arm_ino).unwrap(),
        b"aarch64-elf-binary"
    );

    // Verify GC envelope refs cover every extent of both images!
    for img_id in [res_amd64.image_id, res_arm64.image_id] {
        let raw_idx = store.get(&img_id).unwrap();
        let (_, refs) = IndexEnvelope::parse_refs(&raw_idx).unwrap();
        let ref_set: HashSet<_> = refs.into_iter().collect();
        let rdr = ImageReader::load(&store, &img_id).unwrap();
        for ino in 1..=(rdr.inode_count() as u32) {
            let id = rvisor_image::ImageInodeId(ino);
            if rdr.getattr(id).unwrap().kind.is_regular() {
                for ext in rdr.file_extents(id).unwrap() {
                    assert!(ref_set.contains(&ext.blob_id));
                }
            }
        }
    }

    // 3. Unsupported platform returns PlatformNotFound listing available platforms.
    let opts_missing = PullOptions::default()
        .with_platform(TargetPlatform::parse("linux/s390x").unwrap())
        .with_auth(RegistryAuth::Basic {
            username: "dev".into(),
            password: "s3cret".into(),
        })
        .with_insecure_http(true);
    let err = client
        .pull_image(&store, &image_ref, &opts_missing)
        .unwrap_err();
    assert!(
        matches!(err, ImageError::PlatformNotFound { ref available, .. } if available.len() == 2)
    );
}

#[test]
fn shared_base_layer_dedupes_even_with_cold_client_and_warm_blob_store() {
    let mut b = MockOciRegistryBuilder::new("tok-dedupe");

    let shared_base = build_gzip_layer(&[
        ("lib/libc.so", &[0xAB; 128 * 1024], 0o755), // > 64 KiB (split_fixed)
        ("etc/hostname", b"base-host\n", 0o644),     // small packed file
    ]);
    let base_digest = sha256_oci(&shared_base);
    b.add_blob(&base_digest, shared_base.clone());

    let app1_layer = build_gzip_layer(&[("app/main", b"app-one-v1", 0o755)]);
    let app1_digest = sha256_oci(&app1_layer);
    b.add_blob(&app1_digest, app1_layer.clone());

    let app2_layer = build_gzip_layer(&[("app/main", b"app-two-v1", 0o755)]);
    let app2_digest = sha256_oci(&app2_layer);
    b.add_blob(&app2_digest, app2_layer.clone());

    let cfg = br#"{"config":{"WorkingDir":"/app"}}"#.to_vec();
    let cfg_digest = sha256_oci(&cfg);
    b.add_blob(&cfg_digest, cfg.clone());

    let mf1 = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[
            (
                &base_digest,
                shared_base.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
            (
                &app1_digest,
                app1_layer.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
        ],
    );
    b.add_manifest(
        "repo/app1",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf1,
    );

    let mf2 = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[
            (
                &base_digest,
                shared_base.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
            (
                &app2_digest,
                app2_layer.len(),
                "application/vnd.oci.image.layer.v1.tar+gzip",
            ),
        ],
    );
    b.add_manifest(
        "repo/app2",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf2,
    );

    let server = b.start();
    let tmp = TempDir::new("cold-client-dedupe");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let opts = PullOptions::default().with_insecure_http(true);

    // Pull app1 with one-shot `pull_oci_image` (fresh client #1).
    let ref1 = format!("{}/repo/app1:v1", server.registry_addr);
    let r1 = pull_oci_image(&store, &ref1, &opts).expect("pull app1");
    assert_eq!(r1.pull_stats.blobs_written, 3); // libc.so + base small pack + app1 small pack
    assert_eq!(r1.pull_stats.blobs_reused, 0);

    // Pull app2 with a BRAND NEW client (`pull_oci_image` #2) into the SAME `store`!
    // Even with a cold layer cache, `store.head` MUST detect and skip writing BOTH base blobs!
    let ref2 = format!("{}/repo/app2:v1", server.registry_addr);
    let r2 = pull_oci_image(&store, &ref2, &opts).expect("pull app2");
    assert_eq!(r2.pull_stats.layers_cached, 0);
    assert_eq!(r2.pull_stats.blobs_reused, 2); // libc.so + base small pack reused!
    assert_eq!(r2.pull_stats.blobs_written, 1); // ONLY app2's new blob written!

    // Verify contents of both images.
    let rdr1 = ImageReader::load(&store, &r1.image_id).unwrap();
    let rdr2 = ImageReader::load(&store, &r2.image_id).unwrap();
    assert_eq!(
        rdr1.read_file(&store, rdr1.resolve_path("/app/main").unwrap().unwrap())
            .unwrap(),
        b"app-one-v1"
    );
    assert_eq!(
        rdr2.read_file(&store, rdr2.resolve_path("/app/main").unwrap().unwrap())
            .unwrap(),
        b"app-two-v1"
    );
}

#[test]
fn rejects_tampered_manifest_config_and_layer_digests() {
    let mut b = MockOciRegistryBuilder::new("tok-tamper");

    let good_layer = build_gzip_layer(&[("hello.txt", b"authentic", 0o644)]);
    let good_layer_digest = sha256_oci(&good_layer);
    // Same-length tampered layer tests SHA-256 digest mismatch even when byte count matches.
    let mut tampered_layer = good_layer.clone();
    let mid = tampered_layer.len() / 2;
    tampered_layer[mid] ^= 0x01;
    // Oversized tampered layer tests manifest descriptor `size` enforcement during streaming.
    let mut oversized_layer = good_layer.clone();
    oversized_layer.extend_from_slice(b"extra-trailing-bytes");
    let oversized_digest = format!("sha256:{}", "d".repeat(64));

    let good_cfg = br#"{"config":{}}"#.to_vec();
    let good_cfg_digest = sha256_oci(&good_cfg);
    let tampered_cfg = br#"{"config":{"User":"root"}}"#.to_vec();

    // Case 1: Tampered layer served under good_layer_digest!
    b.add_blob(&good_cfg_digest, good_cfg.clone());
    b.add_blob(&good_layer_digest, tampered_layer);
    let mf_bad_layer = make_image_manifest(
        &good_cfg_digest,
        good_cfg.len(),
        &[(
            &good_layer_digest,
            good_layer.len(),
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "tamper/badlayer",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf_bad_layer,
    );

    // Case 1b: Oversized layer exceeding manifest declared descriptor size!
    b.add_blob(&oversized_digest, oversized_layer);
    let mf_oversized_layer = make_image_manifest(
        &good_cfg_digest,
        good_cfg.len(),
        &[(
            &oversized_digest,
            good_layer.len(),
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "tamper/oversizedlayer",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf_oversized_layer,
    );

    // Case 2: Tampered config served under fake digest!
    let fake_cfg_digest = format!("sha256:{}", "b".repeat(64));
    b.add_blob(&fake_cfg_digest, tampered_cfg);
    let mf_bad_cfg = make_image_manifest(&fake_cfg_digest, 10, &[]);
    b.add_manifest(
        "tamper/badcfg",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf_bad_cfg,
    );

    // Case 3: Pull by pinned @sha256:... where server returns different manifest bytes!
    let pinned_digest = format!("sha256:{}", "c".repeat(64));
    b.add_raw_manifest_override(
        "tamper/badmf",
        &pinned_digest,
        "application/vnd.oci.image.manifest.v1+json",
        b"{}".to_vec(),
    );

    let server = b.start();
    let tmp = TempDir::new("tamper");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let opts = PullOptions::default().with_insecure_http(true);

    let e1 = pull_oci_image(
        &store,
        &format!("{}/tamper/badlayer:v1", server.registry_addr),
        &opts,
    )
    .unwrap_err();
    assert!(
        matches!(e1, ImageError::DigestMismatch { .. }),
        "got {e1:?}"
    );
    // Tampered layer MUST NOT have written any blobs to the store!
    assert!(store.list(None).unwrap().is_empty());

    let e1b = pull_oci_image(
        &store,
        &format!("{}/tamper/oversizedlayer:v1", server.registry_addr),
        &opts,
    )
    .unwrap_err();
    assert!(
        matches!(e1b, ImageError::Registry { ref message, .. } if message.contains("declared size")),
        "expected declared size rejection, got {e1b:?}"
    );
    assert!(store.list(None).unwrap().is_empty());

    let e2 = pull_oci_image(
        &store,
        &format!("{}/tamper/badcfg:v1", server.registry_addr),
        &opts,
    )
    .unwrap_err();
    assert!(
        matches!(e2, ImageError::DigestMismatch { .. }),
        "got {e2:?}"
    );

    let e3 = pull_oci_image(
        &store,
        &format!("{}/tamper/badmf@{pinned_digest}", server.registry_addr),
        &opts,
    )
    .unwrap_err();
    assert!(
        matches!(e3, ImageError::DigestMismatch { .. }),
        "got {e3:?}"
    );
}

#[test]
fn regression_cross_credential_token_isolation_and_bearer_override() {
    // Blocking #3:
    // 1. Caller A with Basic auth pulls private repo -> token cached under Basic fingerprint.
    // 2. Caller B with Anonymous auth on the SAME client MUST NOT reuse Caller A's token!
    // 3. Caller C with explicit static BearerToken MUST send that explicit token (never stale cache).
    let mut b = MockOciRegistryBuilder::new("priv-jwt-token")
        .require_basic_on_token("Basic ZGV2OnMzY3JldA==");

    let layer = build_gzip_layer(&[("secret.txt", b"classified", 0o600)]);
    let layer_digest = sha256_oci(&layer);
    b.add_blob(&layer_digest, layer.clone());
    let cfg = br#"{"config":{}}"#.to_vec();
    let cfg_digest = sha256_oci(&cfg);
    b.add_blob(&cfg_digest, cfg.clone());
    let mf = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[(
            &layer_digest,
            layer.len(),
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "private/app",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf,
    );

    let server = b.start();
    let tmp = TempDir::new("cred-isolation");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let client = OciRegistryClient::new();
    let image_ref = ImageRef::parse(&format!("{}/private/app:v1", server.registry_addr)).unwrap();

    // Caller A: valid Basic creds -> succeeds & caches token under Basic fingerprint.
    let opts_basic = PullOptions::default()
        .with_auth(RegistryAuth::Basic {
            username: "dev".into(),
            password: "s3cret".into(),
        })
        .with_insecure_http(true);
    client
        .pull_image(&store, &image_ref, &opts_basic)
        .expect("authorized Basic pull succeeds");

    // Caller B: Anonymous on the SAME client -> MUST NOT reuse Caller A's cached token!
    let opts_anon = PullOptions::default()
        .with_auth(RegistryAuth::Anonymous)
        .with_insecure_http(true);
    let anon_err = client
        .pull_image(&store, &image_ref, &opts_anon)
        .unwrap_err();
    assert!(
        matches!(
            anon_err,
            ImageError::Registry {
                status: Some(401),
                ..
            }
        ),
        "Anonymous pull must fail with 401, got {anon_err:?}"
    );

    // Caller C: Explicit static BearerToken with a WRONG token -> MUST NOT fall back to Caller A's
    // cached token, and explicit valid BearerToken succeeds directly without token exchange!
    let opts_bad_bearer = PullOptions::default()
        .with_auth(RegistryAuth::BearerToken("wrong-static-token".into()))
        .with_insecure_http(true);
    let bad_bearer_err = client
        .pull_image(&store, &image_ref, &opts_bad_bearer)
        .unwrap_err();
    assert!(
        matches!(
            bad_bearer_err,
            ImageError::Registry {
                status: Some(401),
                ..
            }
        ),
        "Wrong explicit BearerToken must fail with 401, got {bad_bearer_err:?}"
    );

    let token_reqs_before = server.state.token_requests.load(Ordering::SeqCst);
    let opts_good_bearer = PullOptions::default()
        .with_auth(RegistryAuth::BearerToken("priv-jwt-token".into()))
        .with_insecure_http(true);
    client
        .pull_image(&store, &image_ref, &opts_good_bearer)
        .expect("explicit valid BearerToken succeeds");
    assert_eq!(
        server.state.token_requests.load(Ordering::SeqCst),
        token_reqs_before,
        "explicit static BearerToken should authenticate directly without calling /token"
    );
}

#[test]
fn regression_rejects_https_to_http_downgrade_on_realm_and_redirect() {
    // Blocking #4: When `insecure_http == false`, reject non-HTTPS Bearer token realms AND
    // HTTPS->HTTP redirects before ever transmitting credentials or fetching downgraded targets!
    struct DowngradeTransport {
        mode: &'static str,
        saw_http_request: AtomicBool,
    }

    impl RegistryHttpTransport for DowngradeTransport {
        fn send(&self, req: RegistryRequest) -> Result<RegistryResponse, ImageError> {
            if req.url.starts_with("http://") {
                self.saw_http_request.store(true, Ordering::SeqCst);
            }
            match self.mode {
                "http_realm" => Ok(RegistryResponse {
                    status: 401,
                    headers: vec![(
                        "www-authenticate".into(),
                        r#"Bearer realm="http://evil.example/token",service="reg",scope="repository:org/app:pull""#
                            .into(),
                    )],
                    body: Box::new(std::io::empty()),
                }),
                "http_redirect" => Ok(RegistryResponse {
                    status: 302,
                    headers: vec![(
                        "location".into(),
                        "http://downgraded.example/v2/org/app/manifests/v1".into(),
                    )],
                    body: Box::new(std::io::empty()),
                }),
                _ => unreachable!(),
            }
        }
    }

    let tmp = TempDir::new("https-downgrade");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let image_ref = ImageRef::parse("registry.example/org/app:v1").unwrap();
    let opts = PullOptions::default().with_auth(RegistryAuth::Basic {
        username: "alice".into(),
        password: "secret".into(),
    }); // insecure_http == false!

    let t1 = Arc::new(DowngradeTransport {
        mode: "http_realm",
        saw_http_request: AtomicBool::new(false),
    });
    let c1 = OciRegistryClient::with_transport(Arc::clone(&t1) as Arc<dyn RegistryHttpTransport>);
    let e1 = c1.pull_image(&store, &image_ref, &opts).unwrap_err();
    assert!(matches!(e1, ImageError::Registry { .. }), "got {e1:?}");
    assert!(
        !t1.saw_http_request.load(Ordering::SeqCst),
        "must never send credentials to http:// realm"
    );

    let t2 = Arc::new(DowngradeTransport {
        mode: "http_redirect",
        saw_http_request: AtomicBool::new(false),
    });
    let c2 = OciRegistryClient::with_transport(Arc::clone(&t2) as Arc<dyn RegistryHttpTransport>);
    let e2 = c2.pull_image(&store, &image_ref, &opts).unwrap_err();
    assert!(matches!(e2, ImageError::Registry { .. }), "got {e2:?}");
    assert!(
        !t2.saw_http_request.load(Ordering::SeqCst),
        "must never follow HTTPS->HTTP downgrade redirect"
    );
}

#[test]
fn regression_layer_zip_bomb_entry_cap_compressed_cap_and_sha512_upfront_rejection() {
    // Blocking #5 + Minor #9:
    // 1. Gzip zip bomb (1 MiB of zeros compressing to ~1 KiB) rejected by `max_layer_uncompressed_bytes`.
    // 2. Entry-count bomb (30 files) rejected by `max_layer_entries`.
    // 3. Compressed download cap enforced by `max_layer_compressed_bytes`.
    // 4. Unsupported `sha512:...` layer digest rejected BEFORE downloading from CDN!
    let mut b = MockOciRegistryBuilder::new("tok-limits");

    let cfg = br#"{"config":{}}"#.to_vec();
    let cfg_digest = sha256_oci(&cfg);
    b.add_blob(&cfg_digest, cfg.clone());

    // 1. Gzip zip bomb: 1 MiB of zeros -> compresses to ~1.2 KiB!
    let big_zeros = vec![0u8; 1024 * 1024];
    let zip_bomb = build_gzip_layer(&[("zeros.bin", &big_zeros, 0o644)]);
    let zip_bomb_digest = sha256_oci(&zip_bomb);
    assert!(zip_bomb.len() < 8 * 1024);
    b.add_blob(&zip_bomb_digest, zip_bomb.clone());
    let mf_bomb = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[(
            &zip_bomb_digest,
            zip_bomb.len(),
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "lim/bomb",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf_bomb,
    );

    // 2. Many-entries layer (30 files).
    let names: Vec<String> = (0..30).map(|i| format!("f{i}.txt")).collect();
    let entries: Vec<(&str, &[u8], u32)> = names
        .iter()
        .map(|n| (n.as_str(), b"x".as_slice(), 0o644))
        .collect();
    let many_layer = build_gzip_layer(&entries);
    let many_digest = sha256_oci(&many_layer);
    b.add_blob(&many_digest, many_layer.clone());
    let mf_many = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[(
            &many_digest,
            many_layer.len(),
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "lim/many",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf_many,
    );

    // 3. Unsupported sha512 layer digest.
    let sha512_digest = format!("sha512:{}", "a".repeat(128));
    b.add_blob(&sha512_digest, b"should-never-be-fetched".to_vec());
    let mf_sha512 = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[(
            &sha512_digest,
            23,
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "lim/sha512",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        mf_sha512,
    );

    let server = b.start();
    let tmp = TempDir::new("layer-limits");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let client = OciRegistryClient::new();

    // 1a. Uncompressed zip-bomb limit triggers `InvalidArchive` cleanly!
    let e_bomb = client
        .pull_image(
            &store,
            &ImageRef::parse(&format!("{}/lim/bomb:v1", server.registry_addr)).unwrap(),
            &PullOptions::default()
                .with_insecure_http(true)
                .with_max_layer_uncompressed_bytes(64 * 1024),
        )
        .unwrap_err();
    assert!(
        matches!(e_bomb, ImageError::InvalidArchive(_)),
        "zip bomb should trigger InvalidArchive, got {e_bomb:?}"
    );

    // 1b. Compressed byte cap triggers `Registry` error!
    let e_comp = client
        .pull_image(
            &store,
            &ImageRef::parse(&format!("{}/lim/bomb:v1", server.registry_addr)).unwrap(),
            &PullOptions::default()
                .with_insecure_http(true)
                .with_max_layer_compressed_bytes(128),
        )
        .unwrap_err();
    assert!(
        matches!(e_comp, ImageError::Registry { .. }),
        "compressed cap should trigger Registry error, got {e_comp:?}"
    );

    // 2. Entry count cap triggers `InvalidArchive`!
    let e_entries = client
        .pull_image(
            &store,
            &ImageRef::parse(&format!("{}/lim/many:v1", server.registry_addr)).unwrap(),
            &PullOptions::default()
                .with_insecure_http(true)
                .with_max_layer_entries(10),
        )
        .unwrap_err();
    assert!(
        matches!(e_entries, ImageError::InvalidArchive(_)),
        "entry cap should trigger InvalidArchive, got {e_entries:?}"
    );

    // 3. Unsupported sha512 rejected upfront BEFORE touching CDN!
    let e_sha512 = client
        .pull_image(
            &store,
            &ImageRef::parse(&format!("{}/lim/sha512:v1", server.registry_addr)).unwrap(),
            &PullOptions::default().with_insecure_http(true),
        )
        .unwrap_err();
    assert!(
        matches!(e_sha512, ImageError::Registry { .. }),
        "sha512 should be rejected upfront as unsupported, got {e_sha512:?}"
    );
    assert!(
        !server
            .state
            .cdn_blob_requests
            .lock()
            .unwrap()
            .contains(&sha512_digest),
        "sha512 blob must never be downloaded"
    );
}

#[test]
fn regression_http_transport_bounds_1xx_trailers_and_duplicate_content_length() {
    // Blocking #6 + Minor #5: verify raw TCP HTTP/1.1 defenses against:
    // 1. Infinite / >8 `100 Continue` interim responses
    // 2. Infinite / >256 chunked trailer lines
    // 3. Conflicting duplicate `Content-Length` headers
    fn spawn_raw_http(payload: Vec<u8>) -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = read_request(&mut stream);
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });
        (addr, handle)
    }

    let transport = HttpRegistryTransport::default();

    // 1. Too many `100 Continue` interim responses (> 8).
    let mut interim_spam = Vec::new();
    for _ in 0..12 {
        interim_spam.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    interim_spam.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let (addr1, h1) = spawn_raw_http(interim_spam);
    let e1 = transport
        .send(RegistryRequest {
            method: "GET".into(),
            url: format!("http://{addr1}/test"),
            headers: vec![],
        })
        .err()
        .expect("excessive 1xx must fail");
    assert!(matches!(e1, ImageError::Registry { .. }), "got {e1:?}");
    let _ = h1.join();

    // 2. Excessive chunked trailer lines (> 256).
    let mut trailer_spam =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n".to_vec();
    for i in 0..300 {
        trailer_spam.extend_from_slice(format!("X-Trailer-{i}: spam\r\n").as_bytes());
    }
    trailer_spam.extend_from_slice(b"\r\n");
    let (addr2, h2) = spawn_raw_http(trailer_spam);
    let mut resp2 = transport
        .send(RegistryRequest {
            method: "GET".into(),
            url: format!("http://{addr2}/test"),
            headers: vec![],
        })
        .expect("response headers ok");
    let e2 = resp2.read_body_limited(1024).unwrap_err();
    assert!(
        matches!(e2, ImageError::Io(_)),
        "excessive trailers must fail, got {e2:?}"
    );
    let _ = h2.join();

    // 3. Conflicting duplicate Content-Length headers.
    let dup_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\nhello".to_vec();
    let (addr3, h3) = spawn_raw_http(dup_cl);
    let e3 = transport
        .send(RegistryRequest {
            method: "GET".into(),
            url: format!("http://{addr3}/test"),
            headers: vec![],
        })
        .err()
        .expect("conflicting duplicate Content-Length must fail");
    assert!(matches!(e3, ImageError::Registry { .. }), "got {e3:?}");
    let _ = h3.join();
}

#[test]
fn cli_pull_writes_the_image_and_a_spec_for_it() {
    let mut b = MockOciRegistryBuilder::new("tok-cli");
    let layer = build_gzip_layer(&[("bin/app", b"app-bytes", 0o755)]);
    let layer_digest = sha256_oci(&layer);
    b.add_blob(&layer_digest, layer.clone());
    let cfg = br#"{"config":{"Cmd":["/bin/app"]}}"#.to_vec();
    let cfg_digest = sha256_oci(&cfg);
    b.add_blob(&cfg_digest, cfg.clone());
    let manifest = make_image_manifest(
        &cfg_digest,
        cfg.len(),
        &[(
            &layer_digest,
            layer.len(),
            "application/vnd.oci.image.layer.v1.tar+gzip",
        )],
    );
    b.add_manifest(
        "repo/app",
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        manifest,
    );
    let server = b.start();
    let tmp = TempDir::new("cli-pull");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rvisor-image"))
        .arg("pull")
        .arg(format!("{}/repo/app:v1", server.registry_addr))
        .arg("--blob-dir")
        .arg(tmp.path())
        .args(["--insecure-http", "--", "/bin/app", "x"])
        .output()
        .expect("run rvisor-image");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let value = |key: &str| {
        let line = stdout.lines().find(|l| l.starts_with(key)).expect(key);
        hex_decode_32(&line[line.len() - 64..]).unwrap()
    };

    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let library = pull_oci_image(
        &store,
        &format!("{}/repo/app:v1", server.registry_addr),
        &PullOptions::default().with_insecure_http(true),
    )
    .unwrap();
    assert_eq!(value("image_digest="), library.image_id.digest);
    assert_eq!(value("image_id="), library.image_id.digest);
    let spec = store
        .get_cold_boot_spec(&BlobId::new(library.image_id.tag, value("spec_digest=")))
        .unwrap();
    assert_eq!(spec.image, library.image_id);
    assert_eq!(spec.argv, ["/bin/app", "x"]);
}

fn add_image(b: &mut MockOciRegistryBuilder, repo: &str, layers: &[Vec<u8>]) {
    let cfg = br#"{"config":{"Cmd":["/g"]}}"#.to_vec();
    let cfg_digest = sha256_oci(&cfg);
    b.add_blob(&cfg_digest, cfg.clone());
    let descs: Vec<(String, usize)> = layers
        .iter()
        .map(|layer| {
            let digest = sha256_oci(layer);
            b.add_blob(&digest, layer.clone());
            (digest, layer.len())
        })
        .collect();
    let gz = "application/vnd.oci.image.layer.v1.tar+gzip";
    let descs: Vec<(&str, usize, &str)> = descs.iter().map(|(d, n)| (d.as_str(), *n, gz)).collect();
    let manifest = make_image_manifest(&cfg_digest, cfg.len(), &descs);
    b.add_manifest(
        repo,
        "v1",
        "application/vnd.oci.image.manifest.v1+json",
        manifest,
    );
}

#[test]
fn pull_refuses_a_tree_deeper_than_path_max_and_walks_a_deep_one_on_a_small_stack() {
    let too_deep = format!("{}/f", vec!["d"; 6000].join("/"));
    let deep = vec!["d"; 2000].join("/");
    let mut links = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Link);
    header.set_size(0);
    links
        .append_link(&mut header, format!("{deep}/h"), format!("{deep}/g"))
        .unwrap();
    let links = links.into_inner().unwrap();
    let mut b = MockOciRegistryBuilder::new("tok-deep");
    add_image(
        &mut b,
        "deep/refused",
        &[build_gzip_layer(&[(&too_deep, b"f", 0o644)])],
    );
    add_image(
        &mut b,
        "deep/ok",
        &[
            build_gzip_layer(&[(&format!("{deep}/f"), b"f", 0o644)]),
            build_gzip_layer(&[
                (&format!("{deep}/g"), b"g", 0o644),
                (".wh..wh..opq", b"", 0o644),
            ]),
            links,
        ],
    );
    let server = b.start();
    let tmp = TempDir::new("pull-deep");
    let blobs = tmp.path().to_path_buf();
    let addr = server.registry_addr;
    let opts = PullOptions::default().with_insecure_http(true);

    let store = LocalDirStore::open(&blobs).expect("open store");
    let err = pull_oci_image(&store, &format!("{addr}/deep/refused:v1"), &opts).unwrap_err();
    assert!(matches!(err, ImageError::InvalidPath(_)), "{err:?}");

    thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            let store = LocalDirStore::open(&blobs).expect("open store");
            let pulled = pull_oci_image(&store, &format!("{addr}/deep/ok:v1"), &opts).unwrap();
            let reader = ImageReader::load(&store, &pulled.image_id).unwrap();
            assert!(
                reader
                    .resolve_path(&format!("/{deep}/f"))
                    .unwrap()
                    .is_none()
            );
            let g = reader.resolve_path(&format!("/{deep}/g")).unwrap().unwrap();
            let h = reader.resolve_path(&format!("/{deep}/h")).unwrap().unwrap();
            assert_eq!((g, reader.getattr(g).unwrap().nlink), (h, 2));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn pull_measures_whiteouts_by_their_target() {
    let mut b = MockOciRegistryBuilder::new("tok-wh");
    let cases = whiteout_cases();
    let layer = |paths: &[String]| {
        let files: Vec<(&str, &[u8], u32)> = paths
            .iter()
            .map(|p| (p.as_str(), &b""[..], 0o644))
            .collect();
        build_gzip_layer(&files)
    };
    for (i, case) in cases.iter().enumerate() {
        add_image(
            &mut b,
            &format!("wh/case{i}"),
            &[layer(&case.lower), layer(&case.upper)],
        );
    }
    let server = b.start();
    let tmp = TempDir::new("pull-whiteouts");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let opts = PullOptions::default().with_insecure_http(true);
    for (i, WhiteoutCase { upper, outcome, .. }) in cases.into_iter().enumerate() {
        let what = format!("case {i}, an upper layer of a {}-byte path", upper[0].len());
        let res = pull_oci_image(
            &store,
            &format!("{}/wh/case{i}:v1", server.registry_addr),
            &opts,
        );
        let Some((absent, present)) = outcome else {
            assert!(
                matches!(res, Err(ImageError::InvalidPath(_))),
                "{what}: {res:?}"
            );
            continue;
        };
        let reader = ImageReader::load(&store, &res.expect(&what).image_id).unwrap();
        for p in absent {
            assert!(
                reader.resolve_path(&format!("/{p}")).unwrap().is_none(),
                "{what}"
            );
        }
        for p in present {
            assert!(
                reader.resolve_path(&format!("/{p}")).unwrap().is_some(),
                "{what}"
            );
        }
    }
}

#[test]
fn pull_refuses_a_multi_megabyte_path_before_splitting_it() {
    let huge = format!("{}f", "a/".repeat(16 * 1024 * 1024));
    let layer = build_gzip_layer(&[(&huge, b"x", 0o644)]);
    drop(huge);
    let mut b = MockOciRegistryBuilder::new("tok-huge");
    add_image(&mut b, "huge/path", &[layer]);
    let server = b.start();
    let tmp = TempDir::new("pull-huge-path");

    // 512 MiB of address space: the 32 MB path split into 16M one-byte `Vec`s needs about 900 MB.
    let out = std::process::Command::new("sh")
        .args(["-c", "ulimit -v 524288 && exec \"$@\"", "sh"])
        .arg(env!("CARGO_BIN_EXE_rvisor-image"))
        .arg("pull")
        .arg(format!("{}/huge/path:v1", server.registry_addr))
        .arg("--blob-dir")
        .arg(tmp.path())
        .args(["--insecure-http", "--", "/f"])
        .env("MALLOC_ARENA_MAX", "2")
        .output()
        .expect("run rvisor-image");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("invalid path"), "{stderr}");
}

/// Optional live HTTPS pull verification against Docker Hub (`registry-1.docker.io`).
///
/// Gated behind `RVISOR_LIVE_REGISTRY_TEST=1` so offline `cargo xtask test rvisor-image` runs stay
/// deterministic while allowing explicit end-to-end verification against real Docker Hub TLS,
/// Bearer token exchange, multi-platform index resolution, and Cloudflare CDN redirects.
#[test]
#[ignore = "live-network: set RVISOR_LIVE_REGISTRY_TEST=1 to run against registry-1.docker.io"]
fn live_pull_busybox_from_docker_hub_https() {
    if std::env::var("RVISOR_LIVE_REGISTRY_TEST").is_err() {
        eprintln!(
            "skipping live_pull_busybox_from_docker_hub_https (set RVISOR_LIVE_REGISTRY_TEST=1 to run)"
        );
        return;
    }

    let tmp = TempDir::new("live-docker-hub");
    let store = LocalDirStore::open(tmp.path()).expect("open store");
    let client = OciRegistryClient::new();
    let image_ref = ImageRef::parse("busybox:1.36").expect("parse busybox:1.36");
    let opts = PullOptions::default().with_platform(TargetPlatform::host_linux());

    let res = client
        .pull_image(&store, &image_ref, &opts)
        .expect("live HTTPS pull of busybox:1.36");
    eprintln!(
        "LIVE PULL busybox:1.36 ({}) -> image_id={}, manifest_digest={}, index_digest={:?}, \
         inodes={}, files={}, logical_bytes={}, layers_total={}, bytes_downloaded={}, \
         blobs_written={}, blobs_reused={}",
        opts.platform,
        hex_encode(&res.image_id.digest),
        res.manifest_digest,
        res.index_digest,
        res.ingest_stats.inode_count,
        res.ingest_stats.file_count,
        res.ingest_stats.logical_bytes,
        res.pull_stats.layers_total,
        res.pull_stats.bytes_downloaded,
        res.pull_stats.blobs_written,
        res.pull_stats.blobs_reused,
    );

    assert!(res.manifest_digest.starts_with("sha256:"));
    assert!(res.ingest_stats.inode_count > 10);
    let reader = ImageReader::load(&store, &res.image_id).expect("load busybox reader");
    let busybox_ino = reader
        .resolve_path_follow("/bin/busybox", true)
        .expect("resolve /bin/busybox")
        .expect("/bin/busybox exists");
    let elf_magic = reader
        .read_file_range(&store, busybox_ino, 0, 4)
        .expect("read ELF header");
    assert_eq!(elf_magic, b"\x7fELF");

    // Re-pulling the same image with the same client hits 100% of layers in cache!
    let res2 = client
        .pull_image(&store, &image_ref, &opts)
        .expect("second cached pull");
    assert_eq!(res2.image_id, res.image_id);
    assert_eq!(res2.pull_stats.layers_cached, res.pull_stats.layers_total);
    assert_eq!(res2.pull_stats.blobs_written, 0);
}
