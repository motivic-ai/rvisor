#![forbid(unsafe_code)]

//! Reproducible head-to-head real S3 (`rustfs/rustfs:latest`, `rustfs 1.0.7` in ephemeral local
//! Docker) vs embedded `MockS3Server` benchmark and protocol verification suite (Issues #62 & #139).
//!
//! Run in release mode (3 back-to-back runs in one invocation):
//! ```sh
//! cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `bench_0_three_columns_mock_rustfs_aws` runs one workload against `MockS3Server`, local
//! rustfs and real AWS S3 and prints them as three columns with per-API request counts. The AWS
//! column runs only when `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`,
//! `RVISOR_S3_BUCKET_VERSIONED` and `RVISOR_S3_BUCKET_UNVERSIONED` are set (`AWS_SESSION_TOKEN`
//! optional; a bucket variable set without the rest fails before any column runs). It never
//! creates buckets or changes bucket settings, writes only under a random
//! `rvisor-bench/<hex>/` prefix, deletes it all and verifies nothing is left. Credentials,
//! bucket names, endpoints and request ids are never printed. `RVISOR_S3_BENCH_OBJECTS` sets
//! the listing scale (default 1000).
//!
//! Marked `#[ignore]` so default `cargo test --workspace` stays offline and fast.
//! - Under `cfg!(debug_assertions)`: if Docker is unavailable, prints a clear skip message and
//!   returns cleanly; when Docker is available, scales counts down so `cargo xtask test` verifies
//!   every path quickly.
//! - Under `--release` (`!cfg!(debug_assertions)`): requires Docker so benchmarks never silently
//!   skip.
//!
//! Isolation guarantees:
//! - Every temp directory is unique (`PID + atomic counter`) and removed on `Drop`.
//! - Every Docker container uses a unique `--name rvisor-s3-bench-<label>-<pid>-<seq>`, binds
//!   `-p 127.0.0.1:0:9000` (ephemeral port), runs as the current user's `uid:gid`, and is forced
//!   removed (`docker rm -f <id>`) in an RAII `Drop` guard so panics never leak containers.
//! - Every subprocess, server readiness wait, and HTTP request enforces an explicit timeout.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, BlobTag, HashAlgorithm, HttpRequest, HttpResponse,
    HttpTransport, IndexEnvelope, IndexKind, MockS3Server, PlainHttpTransport, RustlsHttpTransport,
    S3Api, S3Config, S3RequestCounter, S3RequestCounts, S3Store, hash_data,
};
use rvisor_infra_registry::{
    FreshnessExistenceCache, GarbageCollector, GcConfig, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, ManifestRegistry, ManualClock, RegistryError, S3StagingTier,
    StagingBlobStore, StagingGarbageCollector, StagingGcConfig, StoreStagingTier, SystemClock,
    upload_with_dedupe,
};

const RUSTFS_IMAGE: &str = "rustfs/rustfs:latest";
const ACCESS_KEY: &str = "benchak123";
const SECRET_KEY: &str = "benchsk123456";
const REGION: &str = "us-east-1";

// -----------------------------------------------------------------------------
// Isolation, Subprocess Timeout & Ephemeral RustFS Docker Harness
// -----------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-s3-bench-{label}-{pid}-{seq}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique temp dir");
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

fn run_cmd_timeout(program: &str, args: &[&str], timeout: Duration) -> Result<Output, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn `{program}`: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .map_err(|e| format!("failed reading output of `{program}`: {e}"));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "command `{program} {}` timed out after {timeout:?}",
                        args.join(" ")
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("try_wait failed for `{program}`: {e}"));
            }
        }
    }
}

fn docker_available() -> bool {
    match run_cmd_timeout("docker", &["info"], Duration::from_secs(10)) {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

fn ensure_docker_or_skip(test_name: &str) -> bool {
    if docker_available() {
        return true;
    }
    if cfg!(debug_assertions) {
        eprintln!(
            "[SKIP {test_name}] docker daemon unavailable in debug mode; run on a Docker-enabled host"
        );
        false
    } else {
        panic!("Docker daemon is required for --release real S3 benchmarks (`docker info` failed)");
    }
}

fn rustfs_image_digest() -> String {
    run_cmd_timeout(
        "docker",
        &[
            "inspect",
            "--format",
            "{{index .RepoDigests 0}}",
            RUSTFS_IMAGE,
        ],
        Duration::from_secs(10),
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "unknown".into())
}

struct GeneratedTlsMaterial {
    ca_cert_pem: Vec<u8>,
    wrong_ca_cert_pem: Vec<u8>,
    certs_dir: PathBuf,
}

fn generate_tls_chain(base_dir: &Path) -> GeneratedTlsMaterial {
    let certs_dir = base_dir.join("certs");
    fs::create_dir_all(&certs_dir).expect("create certs dir");

    let ca_key = base_dir.join("ca_key.pem");
    let ca_cert = base_dir.join("ca_cert.pem");
    let leaf_csr = base_dir.join("leaf.csr");
    let leaf_ext = base_dir.join("leaf_ext.cnf");
    let server_key = certs_dir.join("rustfs_key.pem");
    let server_cert = certs_dir.join("rustfs_cert.pem");
    let wrong_ca_key = base_dir.join("wrong_ca_key.pem");
    let wrong_ca_cert = base_dir.join("wrong_ca_cert.pem");

    let run_openssl = |args: &[&str]| {
        let out = run_cmd_timeout("openssl", args, Duration::from_secs(15)).expect("spawn openssl");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // 1. Trusted private Root CA (`CA:TRUE`).
    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_cert.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=rvisor-s3-bench-ca",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);

    // 2. Server leaf key + CSR.
    run_openssl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        server_key.to_str().unwrap(),
        "-out",
        leaf_csr.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);

    // 3. Sign server leaf cert with strict X.509 v3 extensions (`CA:FALSE`, `serverAuth`, SAN).
    fs::write(
        &leaf_ext,
        "basicConstraints=critical,CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth\n\
         subjectAltName=IP:127.0.0.1,DNS:localhost\n",
    )
    .expect("write leaf_ext.cnf");

    run_openssl(&[
        "x509",
        "-req",
        "-in",
        leaf_csr.to_str().unwrap(),
        "-CA",
        ca_cert.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-out",
        server_cert.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        leaf_ext.to_str().unwrap(),
    ]);

    // 4. Separate untrusted CA for negative peer-verification testing.
    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        wrong_ca_key.to_str().unwrap(),
        "-out",
        wrong_ca_cert.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=rvisor-s3-bench-wrong-ca",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);

    GeneratedTlsMaterial {
        ca_cert_pem: fs::read(&ca_cert).expect("read ca_cert.pem"),
        wrong_ca_cert_pem: fs::read(&wrong_ca_cert).expect("read wrong_ca_cert.pem"),
        certs_dir,
    }
}

/// Immediate RAII guard that force-removes a Docker container on `Drop`.
///
/// Constructed immediately after `docker run -d` returns a container ID so panics during
/// `docker port` or readiness polling never leak containers.
struct ContainerGuard {
    container_id: String,
}

impl ContainerGuard {
    fn new(container_id: String) -> Self {
        Self { container_id }
    }

    fn id(&self) -> &str {
        &self.container_id
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = run_cmd_timeout(
            "docker",
            &["rm", "-f", &self.container_id],
            Duration::from_secs(15),
        );
    }
}

/// RAII wrapper around an ephemeral local `rustfs/rustfs:latest` Docker container.
///
/// Field declaration order matters: `container` is dropped (stopping and removing the Docker
/// container) strictly before `_temp_dir` cleans up mounted host volumes.
struct RustFsContainer {
    container: ContainerGuard,
    endpoint: String,
    port: u16,
    ca_cert_pem: Option<Vec<u8>>,
    wrong_ca_cert_pem: Option<Vec<u8>>,
    _temp_dir: TempDir,
}

impl RustFsContainer {
    fn start_http(label: &str) -> Self {
        Self::start_inner(label, false)
    }

    fn start_https(label: &str) -> Self {
        Self::start_inner(label, true)
    }

    fn start_inner(label: &str, tls: bool) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let cname = format!("rvisor-s3-bench-{label}-{pid}-{seq}");
        let temp_dir = TempDir::new(&format!("rustfs-{label}"));
        let data_dir = temp_dir.path().join("data");
        let logs_dir = temp_dir.path().join("logs");
        fs::create_dir_all(&data_dir).expect("create data dir");
        fs::create_dir_all(&logs_dir).expect("create logs dir");

        let meta = fs::metadata(&data_dir).expect("stat data dir");
        let user_spec = format!("{}:{}", meta.uid(), meta.gid());

        let tls_mat = if tls {
            Some(generate_tls_chain(temp_dir.path()))
        } else {
            None
        };

        let data_mount = format!("{}:/data", data_dir.display());
        let logs_mount = format!("{}:/logs", logs_dir.display());
        let certs_mount = tls_mat
            .as_ref()
            .map(|m| format!("{}:/certs:ro", m.certs_dir.display()));

        let mut args: Vec<&str> = vec![
            "run",
            "-d",
            "--name",
            &cname,
            "--user",
            &user_spec,
            "-p",
            "127.0.0.1:0:9000",
            "-v",
            &data_mount,
            "-v",
            &logs_mount,
            "-e",
            "RUSTFS_OBS_LOG_DIRECTORY=/logs",
            "-e",
            "RUSTFS_OBS_LOGGER_LEVEL=error",
        ];
        if let Some(ref cm) = certs_mount {
            args.push("-v");
            args.push(cm);
        }
        args.extend([
            "--entrypoint",
            "/usr/bin/rustfs",
            RUSTFS_IMAGE,
            "server",
            "/data",
            "--address",
            ":9000",
            "--access-key",
            ACCESS_KEY,
            "--secret-key",
            SECRET_KEY,
        ]);
        if tls {
            args.extend(["--tls-path", "/certs"]);
        }

        let out = run_cmd_timeout("docker", &args, Duration::from_secs(30))
            .expect("spawn docker run rustfs");
        assert!(
            out.status.success(),
            "docker run rustfs failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let container_id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        assert!(!container_id.is_empty(), "empty container ID");
        // Wrap container_id in RAII ContainerGuard immediately before any fallible step
        // (such as `docker port` or readiness checks) so panics can never leak a container.
        let container_guard = ContainerGuard::new(container_id);

        // Discover ephemeral host port bound to container port 9000.
        let port_out = run_cmd_timeout(
            "docker",
            &["port", container_guard.id(), "9000"],
            Duration::from_secs(10),
        )
        .expect("docker port");
        assert!(
            port_out.status.success(),
            "docker port failed: {}",
            String::from_utf8_lossy(&port_out.stderr)
        );
        let port_text = String::from_utf8_lossy(&port_out.stdout);
        let port_line = port_text
            .lines()
            .find(|l| !l.trim().is_empty())
            .expect("missing docker port mapping");
        let port: u16 = port_line
            .trim()
            .rsplit_once(':')
            .expect("host:port format")
            .1
            .parse()
            .expect("parse host port");

        let scheme = if tls { "https" } else { "http" };
        let endpoint = format!("{scheme}://127.0.0.1:{port}");
        let ca_cert_pem = tls_mat.as_ref().map(|m| m.ca_cert_pem.clone());
        let wrong_ca_cert_pem = tls_mat.as_ref().map(|m| m.wrong_ca_cert_pem.clone());

        let container = Self {
            container: container_guard,
            endpoint,
            port,
            ca_cert_pem,
            wrong_ca_cert_pem,
            _temp_dir: temp_dir,
        };
        container.wait_ready(Duration::from_secs(20));
        container
    }

    fn wait_ready(&self, timeout: Duration) {
        let transport: Arc<dyn HttpTransport> = if let Some(ref pem) = self.ca_cert_pem {
            Arc::new(
                RustlsHttpTransport::with_custom_root_certs_pem(
                    Duration::from_secs(2),
                    Duration::from_secs(2),
                    pem,
                )
                .expect("build RustlsHttpTransport for health check"),
            )
        } else {
            Arc::new(PlainHttpTransport::new(
                Duration::from_secs(2),
                Duration::from_secs(2),
            ))
        };

        let scheme = if self.ca_cert_pem.is_some() {
            "https"
        } else {
            "http"
        };
        let host = format!("127.0.0.1:{}", self.port);
        let deadline = Instant::now() + timeout;
        let mut last_err = String::new();

        while Instant::now() < deadline {
            let req = HttpRequest {
                scheme: scheme.into(),
                method: "GET".into(),
                url_host: host.clone(),
                host_header: host.clone(),
                target: "/health/ready".into(),
                headers: Vec::new(),
                body: Vec::new(),
            };
            match transport.send(req) {
                Ok(resp) if resp.status == 200 => return,
                Ok(resp) => last_err = format!("HTTP {}", resp.status),
                Err(e) => last_err = e.to_string(),
            }
            thread::sleep(Duration::from_millis(100));
        }

        let logs = run_cmd_timeout(
            "docker",
            &["logs", "--tail", "40", self.container.id()],
            Duration::from_secs(5),
        )
        .map(|o| {
            format!(
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )
        })
        .unwrap_or_default();
        panic!(
            "rustfs container {} ({}) not ready within {timeout:?} (last_err={last_err}):\n{logs}",
            self.container.id(),
            self.endpoint
        );
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn ca_cert_pem(&self) -> &[u8] {
        self.ca_cert_pem.as_deref().expect("not a TLS container")
    }

    fn wrong_ca_cert_pem(&self) -> &[u8] {
        self.wrong_ca_cert_pem
            .as_deref()
            .expect("not a TLS container")
    }
}

// -----------------------------------------------------------------------------
// Counting & Latency-Injecting Transport + Helpers
// -----------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Default)]
struct TransportStats {
    total_reqs: u64,
    list_reqs: u64,
    get_reqs: u64,
    head_reqs: u64,
    put_reqs: u64,
    copy_reqs: u64,
    delete_reqs: u64,
    tx_bytes: u64,
    rx_bytes: u64,
}

impl TransportStats {
    fn add(self, other: Self) -> Self {
        Self {
            total_reqs: self.total_reqs + other.total_reqs,
            list_reqs: self.list_reqs + other.list_reqs,
            get_reqs: self.get_reqs + other.get_reqs,
            head_reqs: self.head_reqs + other.head_reqs,
            put_reqs: self.put_reqs + other.put_reqs,
            copy_reqs: self.copy_reqs + other.copy_reqs,
            delete_reqs: self.delete_reqs + other.delete_reqs,
            tx_bytes: self.tx_bytes + other.tx_bytes,
            rx_bytes: self.rx_bytes + other.rx_bytes,
        }
    }

    fn wire_mib(self) -> f64 {
        ((self.tx_bytes + self.rx_bytes) as f64) / (1024.0 * 1024.0)
    }
}

struct CountingTransport {
    inner: Arc<dyn HttpTransport>,
    rtt_us: AtomicU64,
    total_reqs: AtomicU64,
    list_reqs: AtomicU64,
    get_reqs: AtomicU64,
    head_reqs: AtomicU64,
    put_reqs: AtomicU64,
    copy_reqs: AtomicU64,
    delete_reqs: AtomicU64,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
}

impl CountingTransport {
    fn plain() -> Self {
        Self::wrap(Arc::new(PlainHttpTransport::new(
            Duration::from_secs(10),
            Duration::from_secs(30),
        )))
    }

    fn wrap(inner: Arc<dyn HttpTransport>) -> Self {
        Self {
            inner,
            rtt_us: AtomicU64::new(0),
            total_reqs: AtomicU64::new(0),
            list_reqs: AtomicU64::new(0),
            get_reqs: AtomicU64::new(0),
            head_reqs: AtomicU64::new(0),
            put_reqs: AtomicU64::new(0),
            copy_reqs: AtomicU64::new(0),
            delete_reqs: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
        }
    }

    fn set_rtt_us(&self, us: u64) {
        self.rtt_us.store(us, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.total_reqs.store(0, Ordering::Relaxed);
        self.list_reqs.store(0, Ordering::Relaxed);
        self.get_reqs.store(0, Ordering::Relaxed);
        self.head_reqs.store(0, Ordering::Relaxed);
        self.put_reqs.store(0, Ordering::Relaxed);
        self.copy_reqs.store(0, Ordering::Relaxed);
        self.delete_reqs.store(0, Ordering::Relaxed);
        self.tx_bytes.store(0, Ordering::Relaxed);
        self.rx_bytes.store(0, Ordering::Relaxed);
    }

    fn snapshot(&self) -> TransportStats {
        TransportStats {
            total_reqs: self.total_reqs.load(Ordering::Relaxed),
            list_reqs: self.list_reqs.load(Ordering::Relaxed),
            get_reqs: self.get_reqs.load(Ordering::Relaxed),
            head_reqs: self.head_reqs.load(Ordering::Relaxed),
            put_reqs: self.put_reqs.load(Ordering::Relaxed),
            copy_reqs: self.copy_reqs.load(Ordering::Relaxed),
            delete_reqs: self.delete_reqs.load(Ordering::Relaxed),
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
        }
    }
}

impl HttpTransport for CountingTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        let rtt = self.rtt_us.load(Ordering::Relaxed);
        if rtt > 0 {
            thread::sleep(Duration::from_micros(rtt));
        }
        self.total_reqs.fetch_add(1, Ordering::Relaxed);
        match req.method.as_str() {
            "GET" => {
                if req.target.contains("list-type=2") || req.target.contains("versions") {
                    self.list_reqs.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.get_reqs.fetch_add(1, Ordering::Relaxed);
                }
            }
            "HEAD" => {
                self.head_reqs.fetch_add(1, Ordering::Relaxed);
            }
            "PUT" => {
                if req
                    .headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-amz-copy-source"))
                {
                    self.copy_reqs.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.put_reqs.fetch_add(1, Ordering::Relaxed);
                }
            }
            "DELETE" => {
                self.delete_reqs.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        let tx = req.body.len() as u64;
        let resp = self.inner.send(req)?;
        let rx = resp.body.len() as u64;
        self.tx_bytes.fetch_add(tx, Ordering::Relaxed);
        self.rx_bytes.fetch_add(rx, Ordering::Relaxed);
        Ok(resp)
    }
}

fn repeats() -> usize {
    if cfg!(debug_assertions) { 1 } else { 3 }
}

fn mode_label() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

fn make_blob_payload(seed: u64, size: usize) -> Vec<u8> {
    let mut buf = vec![0u8; size];
    let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
    let (chunks, rem) = buf.as_chunks_mut::<8>();
    for chunk in chunks {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        *chunk = z.to_le_bytes();
    }
    let tail = s.to_le_bytes();
    for (dst, &src) in rem.iter_mut().zip(tail.iter()) {
        *dst = src;
    }
    buf
}

fn spread_ms(samples: &[Duration]) -> (f64, f64, f64) {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    (ms[0], ms[ms.len() / 2], ms[ms.len() - 1])
}

fn spread_us_per_op(samples: &[Duration], ops: usize) -> (f64, f64, f64) {
    let denom = ops.max(1) as f64;
    let mut us: Vec<f64> = samples
        .iter()
        .map(|d| (d.as_secs_f64() * 1_000_000.0) / denom)
        .collect();
    us.sort_by(f64::total_cmp);
    (us[0], us[us.len() / 2], us[us.len() - 1])
}

fn make_s3_store(
    endpoint: &str,
    bucket: &str,
    prefix: Option<&str>,
    versioned: bool,
    transport: Arc<dyn HttpTransport>,
) -> Arc<S3Store> {
    let mut cfg = S3Config::new(endpoint, REGION, bucket, ACCESS_KEY, SECRET_KEY);
    cfg.prefix = prefix.map(str::to_owned);
    cfg.versioned = versioned;
    cfg.connect_timeout = Duration::from_secs(10);
    cfg.io_timeout = Duration::from_secs(30);
    Arc::new(S3Store::with_transport(cfg, transport).expect("create S3Store"))
}

fn setup_bucket(store: &S3Store, versioned: bool) {
    store.create_bucket().expect("create_bucket");
    if versioned {
        store
            .put_bucket_versioning(true)
            .expect("put_bucket_versioning(true)");
    }
}

fn parallel_put_blobs(store: &Arc<S3Store>, blobs: &[(BlobId, Vec<u8>)], workers: usize) {
    let n = blobs.len();
    if n == 0 {
        return;
    }
    let threads = workers.clamp(1, n);
    let next_idx = AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..threads {
            let store = Arc::clone(store);
            let next_idx = &next_idx;
            s.spawn(move || {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let (id, bytes) = &blobs[i];
                    store.put(id, bytes).expect("parallel put blob");
                }
            });
        }
    });
}

fn populate_live_and_dead_parallel(
    store: &Arc<S3Store>,
    live_blobs: &[(BlobId, Vec<u8>)],
    dead_blobs: &[(BlobId, Vec<u8>)],
) -> BlobId {
    parallel_put_blobs(store, live_blobs, 16);
    parallel_put_blobs(store, dead_blobs, 16);
    let live_ids: Vec<BlobId> = live_blobs.iter().map(|(id, _)| *id).collect();
    let env = IndexEnvelope::new(IndexKind::Manifest, live_ids, b"real-s3-bench".to_vec());
    let (manifest_id, _) = store.put_index(&env).expect("put manifest");
    manifest_id
}

fn current_vm_rss_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let num = rest.split_whitespace().next()?;
            return num.parse().ok();
        }
    }
    None
}

// -----------------------------------------------------------------------------
// Dimension 1: Sweep Cost (MockS3Server vs real rustfs 1.0.7 — Current vs
// StoreStagingTier GET+PUT vs S3StagingTier Server-Side CopyObject)
// -----------------------------------------------------------------------------

#[test]
#[ignore = "bench-docker: run via cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_1_real_s3_vs_mock_sweep_cost() {
    if !ensure_docker_or_skip("bench_1_real_s3_vs_mock_sweep_cost") {
        return;
    }

    let runs = repeats();
    let (live_64k, dead_64k) = if cfg!(debug_assertions) {
        (12usize, 8usize)
    } else {
        (500usize, 250usize)
    };
    let (live_1m, dead_1m) = if cfg!(debug_assertions) {
        (4usize, 4usize)
    } else {
        (100usize, 100usize)
    };
    let rtt_values: &[u64] = if cfg!(debug_assertions) {
        &[0]
    } else {
        &[0, 2_000]
    };

    let mock = MockS3Server::start().expect("start MockS3Server");
    let rustfs = RustFsContainer::start_http("dim1");

    println!(
        "\n=== REAL S3 ({RUSTFS_IMAGE}, {}) vs MockS3Server — DIMENSION 1: SWEEP COST ({}, {} runs) ===",
        rustfs_image_digest(),
        mode_label(),
        runs
    );

    let live_blobs_64k: Vec<(BlobId, Vec<u8>)> = (0..live_64k)
        .map(|i| {
            let b = make_blob_payload(100_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let dead_blobs_64k: Vec<(BlobId, Vec<u8>)> = (0..dead_64k)
        .map(|i| {
            let b = make_blob_payload(200_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let live_blobs_1m: Vec<(BlobId, Vec<u8>)> = (0..live_1m)
        .map(|i| {
            let b = make_blob_payload(300_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let dead_blobs_1m: Vec<(BlobId, Vec<u8>)> = (0..dead_1m)
        .map(|i| {
            let b = make_blob_payload(400_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();

    let transport = Arc::new(CountingTransport::plain());
    let endpoints = [
        ("MockS3Server", mock.endpoint()),
        ("RustFS 1.0.7", rustfs.endpoint().to_owned()),
    ];

    for (sz_tag, size_label, live_set, dead_set) in [
        (
            "64k",
            format!("{live_64k} live + {dead_64k} dead x 64 KiB"),
            &live_blobs_64k,
            &dead_blobs_64k,
        ),
        (
            "1m",
            format!("{live_1m} live + {dead_1m} dead x 1 MiB"),
            &live_blobs_1m,
            &dead_blobs_1m,
        ),
    ] {
        for &rtt_us in rtt_values {
            for (backend_name, endpoint) in &endpoints {
                println!(
                    "\n--- 1. {backend_name} ({size_label}, RTT={} ms) ---",
                    rtt_us / 1_000
                );
                println!(
                    "{:<42} | {:>28} | {:>6} | {:>24} | {:>8}",
                    "collector / tier / phase",
                    "wall ms (min / med / max)",
                    "reqs",
                    "L/  G/   H/  P/  C/   D",
                    "wire MiB"
                );

                for versioned in [true, false] {
                    let vtag = if versioned { "ver" } else { "unv" };

                    // A. Current GarbageCollector
                    let mut cur_durs = Vec::with_capacity(runs);
                    let mut cur_st = TransportStats::default();
                    for r in 0..runs {
                        let bkt = format!("d1-cur-{vtag}-{sz_tag}-{rtt_us}-{r}");
                        let s3 = make_s3_store(
                            endpoint,
                            &bkt,
                            Some("main"),
                            versioned,
                            transport.clone(),
                        );
                        transport.set_rtt_us(0);
                        setup_bucket(&s3, versioned);
                        let manifest = populate_live_and_dead_parallel(&s3, live_set, dead_set);
                        let now = SystemClock::current_unix_ms() + 100_000;
                        let clock = Arc::new(ManualClock::new(now));
                        let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                        reg.register_template("t", manifest, 1).unwrap();
                        let gc = GarbageCollector::new(
                            GcConfig::new(10_000, 5_000, 1_000, 20_000).unwrap(),
                            reg,
                            s3,
                            Arc::new(InMemoryLiveRootSource::new()),
                            Arc::new(InMemoryVolumeRootSource::new()),
                            clock,
                        )
                        .unwrap();

                        transport.reset();
                        transport.set_rtt_us(rtt_us);
                        let t0 = Instant::now();
                        let rep = gc.collect().unwrap();
                        cur_durs.push(t0.elapsed());
                        cur_st = transport.snapshot();
                        transport.set_rtt_us(0);
                        assert_eq!(rep.deleted_count, dead_set.len());
                    }
                    print_sweep_row(&format!("current GC ({vtag})"), &cur_durs, cur_st);

                    // B. Staging GC — StoreStagingTier (client-side GET+PUT) vs S3StagingTier (server-side CopyObject)
                    for use_copy_object in [false, true] {
                        let tier_tag = if use_copy_object {
                            "S3CopyObj"
                        } else {
                            "StoreGetPut"
                        };
                        let mut p1_durs = Vec::with_capacity(runs);
                        let mut p2_durs = Vec::with_capacity(runs);
                        let mut tot_durs = Vec::with_capacity(runs);
                        let mut p1_st = TransportStats::default();
                        let mut p2_st = TransportStats::default();

                        for r in 0..runs {
                            let bkt = format!(
                                "d1-{}-{vtag}-{sz_tag}-{rtt_us}-{r}",
                                if use_copy_object { "cpy" } else { "gp" }
                            );
                            let s3_m = make_s3_store(
                                endpoint,
                                &bkt,
                                Some("main"),
                                versioned,
                                transport.clone(),
                            );
                            let s3_s = make_s3_store(
                                endpoint,
                                &bkt,
                                Some("staging"),
                                versioned,
                                transport.clone(),
                            );
                            transport.set_rtt_us(0);
                            setup_bucket(&s3_m, versioned);
                            let manifest =
                                populate_live_and_dead_parallel(&s3_m, live_set, dead_set);
                            let now = SystemClock::current_unix_ms() + 100_000;
                            let clock = Arc::new(ManualClock::new(now));
                            let tier: Arc<dyn rvisor_infra_registry::StagingTier> =
                                if use_copy_object {
                                    Arc::new(S3StagingTier::new(s3_m, s3_s))
                                } else {
                                    Arc::new(StoreStagingTier::new(s3_m, s3_s))
                                };
                            let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
                            reg.register_template("t", manifest, 1).unwrap();
                            let cfg = StagingGcConfig::new(0, 5_000, 1_000, 0, 10_000).unwrap();
                            let gc = StagingGarbageCollector::new(
                                cfg.clone(),
                                reg,
                                tier,
                                Arc::new(InMemoryLiveRootSource::new()),
                                Arc::new(InMemoryVolumeRootSource::new()),
                                clock.clone(),
                            )
                            .unwrap();

                            transport.reset();
                            transport.set_rtt_us(rtt_us);
                            let t1 = Instant::now();
                            let r1 = gc.collect().unwrap();
                            let d1 = t1.elapsed();
                            p1_st = transport.snapshot();
                            assert_eq!(r1.condemned_count, dead_set.len());
                            if use_copy_object {
                                assert_eq!(
                                    p1_st.tx_bytes, 0,
                                    "S3StagingTier P1 condemn must send 0 payload bytes"
                                );
                            }

                            clock.advance(cfg.staging_grace_ms + 5_000);
                            transport.reset();
                            let t2 = Instant::now();
                            let r2 = gc.collect().unwrap();
                            let d2 = t2.elapsed();
                            p2_st = transport.snapshot();
                            transport.set_rtt_us(0);
                            assert_eq!(r2.purged_count, dead_set.len());

                            p1_durs.push(d1);
                            p2_durs.push(d2);
                            tot_durs.push(d1 + d2);
                        }

                        let tot_st = p1_st.add(p2_st);
                        print_sweep_row(
                            &format!("staging {tier_tag} ({vtag}) P1 condemn"),
                            &p1_durs,
                            p1_st,
                        );
                        print_sweep_row(
                            &format!("staging {tier_tag} ({vtag}) P2 purge"),
                            &p2_durs,
                            p2_st,
                        );
                        print_sweep_row(
                            &format!("staging {tier_tag} ({vtag}) TOTAL P1+P2"),
                            &tot_durs,
                            tot_st,
                        );
                    }
                }
            }
        }
    }
}

fn print_sweep_row(label: &str, durs: &[Duration], st: TransportStats) {
    let (mn, md, mx) = spread_ms(durs);
    println!(
        "{label:<42} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {:>6} | {:>2}/{:>3}/{:>4}/{:>3}/{:>3}/{:>4} | {:>8.2}",
        st.total_reqs,
        st.list_reqs,
        st.get_reqs,
        st.head_reqs,
        st.put_reqs,
        st.copy_reqs,
        st.delete_reqs,
        st.wire_mib()
    );
}

// -----------------------------------------------------------------------------
// Dimension 2: Upload / Dedupe Path Cost (MockS3Server vs real rustfs 1.0.7)
// -----------------------------------------------------------------------------

#[test]
#[ignore = "bench-docker: run via cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_2_real_s3_vs_mock_upload_dedupe_cost() {
    if !ensure_docker_or_skip("bench_2_real_s3_vs_mock_upload_dedupe_cost") {
        return;
    }

    let runs = repeats();
    let (n_hits, n_cold, n_stg_64k, n_stg_1m) = if cfg!(debug_assertions) {
        (8usize, 8usize, 4usize, 2usize)
    } else {
        (250usize, 250usize, 100usize, 50usize)
    };
    let rtt_values: &[u64] = if cfg!(debug_assertions) {
        &[0]
    } else {
        &[0, 2_000]
    };

    let mock = MockS3Server::start().expect("start MockS3Server");
    let rustfs = RustFsContainer::start_http("dim2");
    let transport = Arc::new(CountingTransport::plain());

    println!(
        "\n=== REAL S3 ({RUSTFS_IMAGE}) vs MockS3Server — DIMENSION 2: UPLOAD / DEDUPE COST ({}, {} runs) ===",
        mode_label(),
        runs
    );

    let hit_blobs: Vec<(BlobId, Vec<u8>)> = (0..n_hits)
        .map(|i| {
            let b = make_blob_payload(700_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let cold_blobs: Vec<(BlobId, Vec<u8>)> = (0..n_cold)
        .map(|i| {
            let b = make_blob_payload(800_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let stg_64k: Vec<(BlobId, Vec<u8>)> = (0..n_stg_64k)
        .map(|i| {
            let b = make_blob_payload(900_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let stg_1m: Vec<(BlobId, Vec<u8>)> = (0..n_stg_1m)
        .map(|i| {
            let b = make_blob_payload(950_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();

    let endpoints = [
        ("MockS3Server", mock.endpoint()),
        ("RustFS 1.0.7", rustfs.endpoint().to_owned()),
    ];

    for &rtt_us in rtt_values {
        for (backend_name, endpoint) in &endpoints {
            println!(
                "\n--- 2. {backend_name} Uploader ({n_hits} main hits + {n_cold} cold x 64 KiB, RTT={} ms) ---",
                rtt_us / 1_000
            );
            println!(
                "{:<48} | {:>28} | {:>6} | {:>8}",
                "uploader strategy", "wall ms (min / med / max)", "reqs", "wire MiB"
            );

            let mut d_ver = Vec::with_capacity(runs);
            let mut d_unv = Vec::with_capacity(runs);
            let mut d_stga_gp = Vec::with_capacity(runs);
            let mut d_stga_cp = Vec::with_capacity(runs);
            let mut d_stgb = Vec::with_capacity(runs);
            let mut d_sh64_gp = Vec::with_capacity(runs);
            let mut d_sh64_cp = Vec::with_capacity(runs);
            let mut d_sh64_b = Vec::with_capacity(runs);
            let mut d_sh1m_gp = Vec::with_capacity(runs);
            let mut d_sh1m_cp = Vec::with_capacity(runs);
            let mut d_sh1m_b = Vec::with_capacity(runs);

            let mut s_ver = TransportStats::default();
            let mut s_unv = TransportStats::default();
            let mut s_stga_gp = TransportStats::default();
            let mut s_stga_cp = TransportStats::default();
            let mut s_stgb = TransportStats::default();
            let mut s_sh64_gp = TransportStats::default();
            let mut s_sh64_cp = TransportStats::default();
            let mut s_sh64_b = TransportStats::default();
            let mut s_sh1m_gp = TransportStats::default();
            let mut s_sh1m_cp = TransportStats::default();
            let mut s_sh1m_b = TransportStats::default();

            for r in 0..runs {
                // 1. Current versioned (upload_with_dedupe)
                {
                    let bkt = format!("d2-ver-{rtt_us}-{r}");
                    let s3 = make_s3_store(endpoint, &bkt, Some("main"), true, transport.clone());
                    transport.set_rtt_us(0);
                    setup_bucket(&s3, true);
                    parallel_put_blobs(&s3, &hit_blobs, 16);
                    let clock = SystemClock;
                    let cache = FreshnessExistenceCache::new(15 * 60 * 1000);
                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                        upload_with_dedupe(&*s3, &cache, &clock, id, bytes).unwrap();
                    }
                    d_ver.push(t0.elapsed());
                    s_ver = transport.snapshot();
                    transport.set_rtt_us(0);
                }

                // 2. Current unversioned (batch-50 reservations + head + put)
                {
                    let bkt = format!("d2-unv-{rtt_us}-{r}");
                    let s3 = make_s3_store(endpoint, &bkt, Some("main"), false, transport.clone());
                    transport.set_rtt_us(0);
                    setup_bucket(&s3, false);
                    parallel_put_blobs(&s3, &hit_blobs, 16);
                    let reg = ManifestRegistry::in_memory(Arc::new(SystemClock));
                    let all: Vec<&(BlobId, Vec<u8>)> =
                        hit_blobs.iter().chain(cold_blobs.iter()).collect();
                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    for chunk in all.chunks(50) {
                        let ids: Vec<BlobId> = chunk.iter().map(|(id, _)| *id).collect();
                        let res = reg.reserve_blobs(&ids, 60_000).unwrap();
                        for (id, bytes) in chunk {
                            if s3.head(id).unwrap().is_none() {
                                s3.put(id, bytes).unwrap();
                            }
                        }
                        reg.release_reservation(res).unwrap();
                    }
                    d_unv.push(t0.elapsed());
                    s_unv = transport.snapshot();
                    transport.set_rtt_us(0);
                }

                // 3. Staging Strategy A [StoreStagingTier GET+PUT]
                {
                    let bkt = format!("d2-stga-gp-{rtt_us}-{r}");
                    let m = make_s3_store(endpoint, &bkt, Some("main"), false, transport.clone());
                    let s =
                        make_s3_store(endpoint, &bkt, Some("staging"), false, transport.clone());
                    transport.set_rtt_us(0);
                    setup_bucket(&m, false);
                    parallel_put_blobs(&m, &hit_blobs, 16);
                    let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(m, s)));
                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                        store.upload_with_staging_check(id, bytes).unwrap();
                    }
                    d_stga_gp.push(t0.elapsed());
                    s_stga_gp = transport.snapshot();
                    transport.set_rtt_us(0);
                }

                // 4. Staging Strategy A [S3StagingTier CopyObject]
                {
                    let bkt = format!("d2-stga-cp-{rtt_us}-{r}");
                    let m = make_s3_store(endpoint, &bkt, Some("main"), false, transport.clone());
                    let s =
                        make_s3_store(endpoint, &bkt, Some("staging"), false, transport.clone());
                    transport.set_rtt_us(0);
                    setup_bucket(&m, false);
                    parallel_put_blobs(&m, &hit_blobs, 16);
                    let store = StagingBlobStore::new(Arc::new(S3StagingTier::new(m, s)));
                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                        store.upload_with_staging_check(id, bytes).unwrap();
                    }
                    d_stga_cp.push(t0.elapsed());
                    s_stga_cp = transport.snapshot();
                    transport.set_rtt_us(0);
                }

                // 5. Staging Strategy B (main-only check, direct put)
                {
                    let bkt = format!("d2-stgb-{rtt_us}-{r}");
                    let m = make_s3_store(endpoint, &bkt, Some("main"), false, transport.clone());
                    let s =
                        make_s3_store(endpoint, &bkt, Some("staging"), false, transport.clone());
                    transport.set_rtt_us(0);
                    setup_bucket(&m, false);
                    parallel_put_blobs(&m, &hit_blobs, 16);
                    let store = StagingBlobStore::new(Arc::new(S3StagingTier::new(m, s)));
                    transport.reset();
                    transport.set_rtt_us(rtt_us);
                    let t0 = Instant::now();
                    for (id, bytes) in hit_blobs.iter().chain(cold_blobs.iter()) {
                        store.upload_direct_on_main_miss(id, bytes).unwrap();
                    }
                    d_stgb.push(t0.elapsed());
                    s_stgb = transport.snapshot();
                    transport.set_rtt_us(0);
                }

                // 6. Staging-hit-only (64 KiB & 1 MiB): StoreGetPut vs S3CopyObj vs Strategy B
                for (tag, set, d_gp, s_gp, d_cp, s_cp, d_b, s_b) in [
                    (
                        "64k",
                        &stg_64k,
                        &mut d_sh64_gp,
                        &mut s_sh64_gp,
                        &mut d_sh64_cp,
                        &mut s_sh64_cp,
                        &mut d_sh64_b,
                        &mut s_sh64_b,
                    ),
                    (
                        "1m",
                        &stg_1m,
                        &mut d_sh1m_gp,
                        &mut s_sh1m_gp,
                        &mut d_sh1m_cp,
                        &mut s_sh1m_cp,
                        &mut d_sh1m_b,
                        &mut s_sh1m_b,
                    ),
                ] {
                    // Strategy A StoreStagingTier (GET+PUT)
                    {
                        let bkt = format!("d2-shgp-{tag}-{rtt_us}-{r}");
                        let m =
                            make_s3_store(endpoint, &bkt, Some("main"), true, transport.clone());
                        let s =
                            make_s3_store(endpoint, &bkt, Some("staging"), true, transport.clone());
                        transport.set_rtt_us(0);
                        setup_bucket(&m, true);
                        parallel_put_blobs(&s, set, 16);
                        let store = StagingBlobStore::new(Arc::new(StoreStagingTier::new(m, s)));
                        transport.reset();
                        transport.set_rtt_us(rtt_us);
                        let t0 = Instant::now();
                        for (id, bytes) in set {
                            store.upload_with_staging_check(id, bytes).unwrap();
                        }
                        d_gp.push(t0.elapsed());
                        *s_gp = transport.snapshot();
                        transport.set_rtt_us(0);
                    }
                    // Strategy A S3StagingTier (CopyObject — ZERO payload bytes!)
                    {
                        let bkt = format!("d2-shcp-{tag}-{rtt_us}-{r}");
                        let m =
                            make_s3_store(endpoint, &bkt, Some("main"), true, transport.clone());
                        let s =
                            make_s3_store(endpoint, &bkt, Some("staging"), true, transport.clone());
                        transport.set_rtt_us(0);
                        setup_bucket(&m, true);
                        parallel_put_blobs(&s, set, 16);
                        let store = StagingBlobStore::new(Arc::new(S3StagingTier::new(m, s)));
                        transport.reset();
                        transport.set_rtt_us(rtt_us);
                        let t0 = Instant::now();
                        for (id, bytes) in set {
                            store.upload_with_staging_check(id, bytes).unwrap();
                        }
                        d_cp.push(t0.elapsed());
                        *s_cp = transport.snapshot();
                        assert_eq!(s_cp.tx_bytes, 0, "CopyObject resurrect sends 0 tx bytes");
                        transport.set_rtt_us(0);
                    }
                    // Strategy B direct PUT
                    {
                        let bkt = format!("d2-shb-{tag}-{rtt_us}-{r}");
                        let m =
                            make_s3_store(endpoint, &bkt, Some("main"), true, transport.clone());
                        let s =
                            make_s3_store(endpoint, &bkt, Some("staging"), true, transport.clone());
                        transport.set_rtt_us(0);
                        setup_bucket(&m, true);
                        parallel_put_blobs(&s, set, 16);
                        let store = StagingBlobStore::new(Arc::new(S3StagingTier::new(m, s)));
                        transport.reset();
                        transport.set_rtt_us(rtt_us);
                        let t0 = Instant::now();
                        for (id, bytes) in set {
                            store.upload_direct_on_main_miss(id, bytes).unwrap();
                        }
                        d_b.push(t0.elapsed());
                        *s_b = transport.snapshot();
                        transport.set_rtt_us(0);
                    }
                }
            }

            for (name, durs, st) in [
                ("current S3 ver (upload_with_dedupe)", &d_ver, s_ver),
                ("current S3 unv (batch-50 res + head + put)", &d_unv, s_unv),
                ("staging Strategy A [StoreGetPut]", &d_stga_gp, s_stga_gp),
                ("staging Strategy A [S3CopyObj]", &d_stga_cp, s_stga_cp),
                (
                    "staging Strategy B (main-only, direct put)",
                    &d_stgb,
                    s_stgb,
                ),
                (
                    &format!("stg-hit 64KiB ({n_stg_64k}): Strat A [StoreGetPut]"),
                    &d_sh64_gp,
                    s_sh64_gp,
                ),
                (
                    &format!("stg-hit 64KiB ({n_stg_64k}): Strat A [S3CopyObj]"),
                    &d_sh64_cp,
                    s_sh64_cp,
                ),
                (
                    &format!("stg-hit 64KiB ({n_stg_64k}): Strat B direct put"),
                    &d_sh64_b,
                    s_sh64_b,
                ),
                (
                    &format!("stg-hit 1MiB ({n_stg_1m}): Strat A [StoreGetPut]"),
                    &d_sh1m_gp,
                    s_sh1m_gp,
                ),
                (
                    &format!("stg-hit 1MiB ({n_stg_1m}): Strat A [S3CopyObj]"),
                    &d_sh1m_cp,
                    s_sh1m_cp,
                ),
                (
                    &format!("stg-hit 1MiB ({n_stg_1m}): Strat B direct put"),
                    &d_sh1m_b,
                    s_sh1m_b,
                ),
            ] {
                let (mn, md, mx) = spread_ms(durs);
                println!(
                    "{name:<48} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {:>6} | {:>8.2}",
                    st.total_reqs,
                    st.wire_mib()
                );
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Dimension 3: Read Path Cost + Real TLS Overhead (MockS3Server vs RustFS HTTP vs RustFS TLS)
// -----------------------------------------------------------------------------

#[test]
#[ignore = "bench-docker: run via cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_3_real_s3_vs_mock_read_and_tls_cost() {
    if !ensure_docker_or_skip("bench_3_real_s3_vs_mock_read_and_tls_cost") {
        return;
    }

    let runs = repeats();
    let (lookups, res_64k, res_1m) = if cfg!(debug_assertions) {
        (10usize, 4usize, 2usize)
    } else {
        (250usize, 100usize, 50usize)
    };
    let rtt_values: &[u64] = if cfg!(debug_assertions) {
        &[0]
    } else {
        &[0, 2_000]
    };

    let mock = MockS3Server::start().expect("start MockS3Server");
    let rustfs_http = RustFsContainer::start_http("dim3-http");
    let rustfs_tls = RustFsContainer::start_https("dim3-tls");

    println!(
        "\n=== REAL S3 ({RUSTFS_IMAGE}, HTTP & TLS) vs MockS3Server — DIMENSION 3: READ & TLS COST ({}, {} runs) ===",
        mode_label(),
        runs
    );

    let blobs_64k: Vec<(BlobId, Vec<u8>)> = (0..lookups)
        .map(|i| {
            let b = make_blob_payload(500_000 + i as u64, 64 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let blobs_1m: Vec<(BlobId, Vec<u8>)> = (0..res_1m)
        .map(|i| {
            let b = make_blob_payload(600_000 + i as u64, 1024 * 1024);
            (hash_data(&b), b)
        })
        .collect();
    let missing_ids: Vec<BlobId> = (0..lookups)
        .map(|i| hash_data(format!("definitely-absent-real-s3-{i}").as_bytes()))
        .collect();

    let plain_transport = Arc::new(CountingTransport::plain());
    let endpoints = [
        ("MockS3Server", mock.endpoint()),
        ("RustFS 1.0.7 HTTP", rustfs_http.endpoint().to_owned()),
    ];

    for &rtt_us in rtt_values {
        for (backend_name, endpoint) in &endpoints {
            println!(
                "\n--- 3a. {backend_name} Fetch Latency (RTT={} ms) ---",
                rtt_us / 1_000
            );
            println!(
                "{:<48} | {:>28} | {:>9} | {:>6} | {:>8}",
                "operation", "total ms (min / med / max)", "med us/op", "reqs", "wire MiB"
            );

            let bkt_hot = format!("d3-hot-{rtt_us}");
            let s3_m = make_s3_store(
                endpoint,
                &bkt_hot,
                Some("main"),
                true,
                plain_transport.clone(),
            );
            let s3_s = make_s3_store(
                endpoint,
                &bkt_hot,
                Some("staging"),
                true,
                plain_transport.clone(),
            );
            plain_transport.set_rtt_us(0);
            setup_bucket(&s3_m, true);
            parallel_put_blobs(&s3_m, &blobs_64k, 16);
            let stg_store = StagingBlobStore::new(Arc::new(S3StagingTier::new(s3_m.clone(), s3_s)));

            let mut d_dir_hit = Vec::with_capacity(runs);
            let mut d_stg_hit = Vec::with_capacity(runs);
            let mut d_dir_404 = Vec::with_capacity(runs);
            let mut d_stg_404 = Vec::with_capacity(runs);
            let mut st_dir_hit = TransportStats::default();
            let mut st_stg_hit = TransportStats::default();
            let mut st_dir_404 = TransportStats::default();
            let mut st_stg_404 = TransportStats::default();

            for _ in 0..runs {
                plain_transport.reset();
                plain_transport.set_rtt_us(rtt_us);
                let t0 = Instant::now();
                for (id, _) in &blobs_64k {
                    assert_eq!(s3_m.get(id).unwrap().len(), 64 * 1024);
                }
                d_dir_hit.push(t0.elapsed());
                st_dir_hit = plain_transport.snapshot();

                plain_transport.reset();
                let t0 = Instant::now();
                for (id, _) in &blobs_64k {
                    assert_eq!(stg_store.get(id).unwrap().len(), 64 * 1024);
                }
                d_stg_hit.push(t0.elapsed());
                st_stg_hit = plain_transport.snapshot();

                plain_transport.reset();
                let t0 = Instant::now();
                for id in &missing_ids {
                    assert!(matches!(s3_m.get(id), Err(BlobError::NotFound(_))));
                }
                d_dir_404.push(t0.elapsed());
                st_dir_404 = plain_transport.snapshot();

                plain_transport.reset();
                let t0 = Instant::now();
                for id in &missing_ids {
                    assert!(matches!(stg_store.get(id), Err(BlobError::NotFound(_))));
                }
                d_stg_404.push(t0.elapsed());
                st_stg_404 = plain_transport.snapshot();
                plain_transport.set_rtt_us(0);
            }

            print_fetch_row(
                &format!("main hit GET 64KiB direct ({lookups})"),
                &d_dir_hit,
                lookups,
                st_dir_hit,
            );
            print_fetch_row(
                &format!("main hit GET 64KiB staging ({lookups})"),
                &d_stg_hit,
                lookups,
                st_stg_hit,
            );
            print_fetch_row(
                &format!("true 404 GET direct ({lookups})"),
                &d_dir_404,
                lookups,
                st_dir_404,
            );
            print_fetch_row(
                &format!("true 404 GET staging ({lookups})"),
                &d_stg_404,
                lookups,
                st_stg_404,
            );

            // Cold staging hit + resurrection: 64 KiB GET, 1 MiB GET, and 4 KiB Range GET on 1 MiB
            for (label, set, range_only) in [
                (
                    format!("staging GET 64KiB ({res_64k})"),
                    &blobs_64k[..res_64k],
                    false,
                ),
                (
                    format!("staging GET 1MiB ({res_1m})"),
                    &blobs_1m[..res_1m],
                    false,
                ),
                (
                    format!("staging GET_RANGE 4KiB/1MiB ({res_1m})"),
                    &blobs_1m[..res_1m],
                    true,
                ),
            ] {
                for use_copy_obj in [false, true] {
                    let ttag = if use_copy_obj {
                        "S3CopyObj"
                    } else {
                        "StoreGetPut"
                    };
                    let mut durs = Vec::with_capacity(runs);
                    let mut st = TransportStats::default();
                    for r in 0..runs {
                        let bkt = format!(
                            "d3-res-{rtt_us}-{}-{}-{}-{r}",
                            if use_copy_obj { "cp" } else { "gp" },
                            if range_only { "rng" } else { "full" },
                            set[0].1.len()
                        );
                        let m = make_s3_store(
                            endpoint,
                            &bkt,
                            Some("main"),
                            true,
                            plain_transport.clone(),
                        );
                        let s = make_s3_store(
                            endpoint,
                            &bkt,
                            Some("staging"),
                            true,
                            plain_transport.clone(),
                        );
                        plain_transport.set_rtt_us(0);
                        setup_bucket(&m, true);
                        parallel_put_blobs(&s, set, 16);
                        let tier: Arc<dyn rvisor_infra_registry::StagingTier> = if use_copy_obj {
                            Arc::new(S3StagingTier::new(m, s))
                        } else {
                            Arc::new(StoreStagingTier::new(m, s))
                        };
                        let store = StagingBlobStore::new(tier);

                        plain_transport.reset();
                        plain_transport.set_rtt_us(rtt_us);
                        let t0 = Instant::now();
                        for (id, bytes) in set {
                            if range_only {
                                assert_eq!(store.get_range(id, 4096, 4096).unwrap().len(), 4096);
                            } else {
                                assert_eq!(store.get(id).unwrap().len(), bytes.len());
                            }
                        }
                        durs.push(t0.elapsed());
                        st = plain_transport.snapshot();
                        plain_transport.set_rtt_us(0);
                    }
                    print_fetch_row(&format!("{label} [{ttag}]"), &durs, set.len(), st);
                }
            }
        }
    }

    // --- 3b. Real TLS (RustlsHttpTransport) vs Plain (PlainHttpTransport) on real RustFS 1.0.7 ---
    println!(
        "\n--- 3b. Real RustFS 1.0.7: PlainHttpTransport (HTTP) vs RustlsHttpTransport (HTTPS/TLS, RTT=0 ms) ---"
    );
    println!(
        "{:<48} | {:>28} | {:>9} | {:>6} | {:>8}",
        "operation (transport)", "total ms (min / med / max)", "med us/op", "reqs", "wire MiB"
    );

    let tls_inner = Arc::new(
        RustlsHttpTransport::with_custom_root_certs_pem(
            Duration::from_secs(10),
            Duration::from_secs(30),
            rustfs_tls.ca_cert_pem(),
        )
        .expect("build RustlsHttpTransport with custom CA"),
    );
    let tls_transport = Arc::new(CountingTransport::wrap(tls_inner));

    for (tlabel, ep, tr) in [
        (
            "HTTP PlainHttpTransport",
            rustfs_http.endpoint(),
            plain_transport.clone(),
        ),
        (
            "HTTPS RustlsHttpTransport",
            rustfs_tls.endpoint(),
            tls_transport.clone(),
        ),
    ] {
        let bkt = "d3-tls-cmp";
        let m = make_s3_store(ep, bkt, Some("main"), true, tr.clone());
        let s = make_s3_store(ep, bkt, Some("staging"), true, tr.clone());
        tr.set_rtt_us(0);
        setup_bucket(&m, true);
        parallel_put_blobs(&m, &blobs_64k, 16);
        parallel_put_blobs(&m, &blobs_1m, 16);

        let mut d_head = Vec::with_capacity(runs);
        let mut d_get64 = Vec::with_capacity(runs);
        let mut d_get1m = Vec::with_capacity(runs);
        let mut d_copy1m = Vec::with_capacity(runs);
        let mut st_head = TransportStats::default();
        let mut st_get64 = TransportStats::default();
        let mut st_get1m = TransportStats::default();
        let mut st_copy1m = TransportStats::default();

        for _ in 0..runs {
            tr.reset();
            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert!(m.head(id).unwrap().is_some());
            }
            d_head.push(t0.elapsed());
            st_head = tr.snapshot();

            tr.reset();
            let t0 = Instant::now();
            for (id, _) in &blobs_64k {
                assert_eq!(m.get(id).unwrap().len(), 64 * 1024);
            }
            d_get64.push(t0.elapsed());
            st_get64 = tr.snapshot();

            tr.reset();
            let t0 = Instant::now();
            for (id, _) in &blobs_1m {
                assert_eq!(m.get(id).unwrap().len(), 1024 * 1024);
            }
            d_get1m.push(t0.elapsed());
            st_get1m = tr.snapshot();

            tr.reset();
            let t0 = Instant::now();
            for (id, _) in &blobs_1m {
                s.copy_blob_from(&m, id).unwrap();
            }
            d_copy1m.push(t0.elapsed());
            st_copy1m = tr.snapshot();
        }

        print_fetch_row(
            &format!("HEAD ({lookups}) [{tlabel}]"),
            &d_head,
            lookups,
            st_head,
        );
        print_fetch_row(
            &format!("GET 64KiB ({lookups}) [{tlabel}]"),
            &d_get64,
            lookups,
            st_get64,
        );
        print_fetch_row(
            &format!("GET 1MiB ({res_1m}) [{tlabel}]"),
            &d_get1m,
            res_1m,
            st_get1m,
        );
        print_fetch_row(
            &format!("CopyObject 1MiB ({res_1m}) [{tlabel}]"),
            &d_copy1m,
            res_1m,
            st_copy1m,
        );
    }
}

fn print_fetch_row(label: &str, durs: &[Duration], ops: usize, st: TransportStats) {
    let (mn, md, mx) = spread_ms(durs);
    let (_, umd, _) = spread_us_per_op(durs, ops);
    println!(
        "{label:<48} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {umd:>9.1} | {:>6} | {:>8.2}",
        st.total_reqs,
        st.wire_mib()
    );
}

// -----------------------------------------------------------------------------
// Dimension 4: Listing & Pagination Scaling (10^3, 10^4, 10^5 objects)
// -----------------------------------------------------------------------------

fn synthetic_blob_id(index: u64) -> BlobId {
    let mut digest = [0u8; 32];
    // Deterministic hash-like spread across key space so prefix/hex keys look realistic.
    let mut s = index.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for chunk in digest.as_chunks_mut::<8>().0 {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        *chunk = z.to_be_bytes();
    }
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        digest,
    )
}

#[test]
#[ignore = "bench-docker: run via cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_4_real_s3_vs_mock_listing_scaling() {
    if !ensure_docker_or_skip("bench_4_real_s3_vs_mock_listing_scaling") {
        return;
    }

    let runs = repeats();
    let scales: &[usize] = if cfg!(debug_assertions) {
        &[50, 200]
    } else {
        &[1_000, 10_000, 100_000]
    };

    let mock = MockS3Server::start().expect("start MockS3Server");
    let rustfs = RustFsContainer::start_http("dim4");
    let transport = Arc::new(CountingTransport::plain());

    println!(
        "\n=== REAL S3 ({RUSTFS_IMAGE}) vs MockS3Server — DIMENSION 4: LISTING & PAGINATION SCALING ({}, {} runs) ===",
        mode_label(),
        runs
    );
    println!(
        "{:<48} | {:>28} | {:>5} | {:>7} | {:>6} | {:>8} | {:>8}",
        "backend / scale / API",
        "wall ms (min / med / max)",
        "pages",
        "objects",
        "delmrk",
        "obj/sec",
        "xml MiB"
    );

    let tiny_payload = [0x33u8; 64];

    for &count in scales {
        let ids: Vec<BlobId> = (0..count as u64).map(synthetic_blob_id).collect();
        let churn_n = count / 10; // 10% overwritten (noncurrent versions) + 10% deleted (delete markers)

        // --- Populate MockS3Server (direct in-memory insert for fast setup) ---
        let mock_bkt = format!("d4-scale-{count}");
        mock.create_bucket(&mock_bkt, true);
        let t_pop_m = Instant::now();
        for id in &ids {
            let key = format!("main/{}", rvisor_blob::format_key(id).unwrap());
            mock.put_raw_object(&mock_bkt, key, tiny_payload.to_vec());
        }
        let pop_m_ms = t_pop_m.elapsed().as_secs_f64() * 1000.0;
        let mock_s3 = make_s3_store(
            &mock.endpoint(),
            &mock_bkt,
            Some("main"),
            true,
            transport.clone(),
        );

        // --- Populate real RustFS 1.0.7 via parallel HTTP PUTs ---
        let rf_bkt = format!("d4-scale-{count}");
        let rf_s3 = make_s3_store(
            rustfs.endpoint(),
            &rf_bkt,
            Some("main"),
            true,
            transport.clone(),
        );
        setup_bucket(&rf_s3, true);
        let t_pop_rf = Instant::now();
        let next_idx = AtomicUsize::new(0);
        let workers = if count >= 10_000 { 32 } else { 16 };
        thread::scope(|s| {
            for _ in 0..workers {
                let store = Arc::clone(&rf_s3);
                let ids = &ids;
                let next_idx = &next_idx;
                s.spawn(move || {
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= ids.len() {
                            break;
                        }
                        store.put(&ids[i], &tiny_payload).expect("populate rustfs");
                    }
                });
            }
        });
        let pop_rf_s = t_pop_rf.elapsed().as_secs_f64();
        println!(
            "# populated {count} objects: MockS3Server={pop_m_ms:.1} ms (in-mem), RustFS 1.0.7={pop_rf_s:.2} s ({:.0} put/s, {workers} threads)",
            (count as f64) / pop_rf_s.max(0.001)
        );

        // Clean state (1 version per key, 0 delete markers)
        for (bname, store) in [("MockS3", &mock_s3), ("RustFS", &rf_s3)] {
            measure_list_v2_and_versions(bname, count, "clean", store, runs);
        }

        // Churned state on RustFS (real noncurrent versions + real <DeleteMarker>s!) and MockS3 (noncurrent versions)
        let overwrite_payload = [0x77u8; 64];
        // MockS3 overwrites first churn_n keys
        for id in &ids[..churn_n] {
            let key = format!("main/{}", rvisor_blob::format_key(id).unwrap());
            mock.put_raw_object(&mock_bkt, key, overwrite_payload.to_vec());
        }
        // RustFS overwrites first churn_n keys AND unversioned-deletes next churn_n keys (creating real DeleteMarkers!)
        let t_churn = Instant::now();
        let next_c = AtomicUsize::new(0);
        thread::scope(|s| {
            for _ in 0..workers {
                let store = Arc::clone(&rf_s3);
                let ids = &ids;
                let next_c = &next_c;
                s.spawn(move || {
                    loop {
                        let i = next_c.fetch_add(1, Ordering::Relaxed);
                        if i >= churn_n * 2 {
                            break;
                        }
                        if i < churn_n {
                            store
                                .put(&ids[i], &overwrite_payload)
                                .expect("overwrite rustfs");
                        } else {
                            // Unversioned DELETE on a versioned bucket inserts a real <DeleteMarker>.
                            let _ = store.delete(&ids[i], None).expect("delete marker rustfs");
                        }
                    }
                });
            }
        });
        let churn_s = t_churn.elapsed().as_secs_f64();
        println!(
            "# churned {count} objects (+{churn_n} overwrites + {churn_n} delete markers on RustFS in {churn_s:.2} s)"
        );

        measure_list_v2_and_versions("MockS3", count, "churn", &mock_s3, runs);
        measure_list_v2_and_versions("RustFS", count, "churn", &rf_s3, runs);

        // Also measure materialized `S3Store::list(None)` RSS and wall time once at each scale on RustFS
        let rss_before = current_vm_rss_kib().unwrap_or(0);
        let t_mat = Instant::now();
        let listed = rf_s3.list(None).expect("materialized S3Store::list");
        let mat_ms = t_mat.elapsed().as_secs_f64() * 1000.0;
        let rss_after = current_vm_rss_kib().unwrap_or(0);
        let expected_live = count - churn_n;
        assert_eq!(
            listed.len(),
            expected_live,
            "S3Store::list on versioned RustFS must filter out DeleteMarkers and noncurrent versions"
        );
        println!(
            "# materialized S3Store::list(None) on RustFS ({count} churned -> {expected_live} live): {mat_ms:.2} ms, VmRSS {rss_before} -> {rss_after} KiB"
        );
        drop(listed);
    }
}

fn measure_list_v2_and_versions(
    backend: &str,
    scale: usize,
    state_tag: &str,
    store: &S3Store,
    runs: usize,
) {
    let prefix = "main/d/";

    // ListObjectsV2 (streaming, max-keys=1000)
    let mut v2_durs = Vec::with_capacity(runs);
    let mut v2_stats = rvisor_blob::ListPageStats::default();
    for _ in 0..runs {
        let t0 = Instant::now();
        v2_stats = store
            .list_objects_v2_paginated(prefix, Some(1000), |_page| Ok(()))
            .expect("list_objects_v2_paginated");
        v2_durs.push(t0.elapsed());
    }
    let (mn, md, mx) = spread_ms(&v2_durs);
    let obj_per_sec = (v2_stats.objects as f64) / (md / 1000.0).max(1e-6);
    println!(
        "{:<48} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {:>5} | {:>7} | {:>6} | {:>8.0} | {:>8.2}",
        format!("{backend} {scale} ({state_tag}) ListObjectsV2"),
        v2_stats.pages,
        v2_stats.objects,
        v2_stats.delete_markers,
        obj_per_sec,
        (v2_stats.xml_bytes as f64) / (1024.0 * 1024.0)
    );

    // ListObjectVersions (streaming, max-keys=1000)
    let mut ver_durs = Vec::with_capacity(runs);
    let mut ver_stats = rvisor_blob::ListPageStats::default();
    for _ in 0..runs {
        let t0 = Instant::now();
        ver_stats = store
            .list_versions_paginated(prefix, Some(1000), |_page, _dm| Ok(()))
            .expect("list_versions_paginated");
        ver_durs.push(t0.elapsed());
    }
    let (mn, md, mx) = spread_ms(&ver_durs);
    let entries = ver_stats.objects + ver_stats.delete_markers;
    let ent_per_sec = (entries as f64) / (md / 1000.0).max(1e-6);
    println!(
        "{:<48} | {mn:>7.2} / {md:>7.2} / {mx:>7.2} | {:>5} | {:>7} | {:>6} | {:>8.0} | {:>8.2}",
        format!("{backend} {scale} ({state_tag}) ListObjectVersions"),
        ver_stats.pages,
        ver_stats.objects,
        ver_stats.delete_markers,
        ent_per_sec,
        (ver_stats.xml_bytes as f64) / (1024.0 * 1024.0)
    );
}

// -----------------------------------------------------------------------------
// Dimension 5: Real Versioning, Server-Side CopyObject, Lifecycle & TLS Verification
// -----------------------------------------------------------------------------

#[test]
#[ignore = "bench-docker: run via cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_5_real_s3_versioning_copy_tls_and_lifecycle_verification() {
    if !ensure_docker_or_skip("bench_5_real_s3_versioning_copy_tls_and_lifecycle_verification") {
        return;
    }

    let rustfs_http = RustFsContainer::start_http("dim5-http");
    let rustfs_tls = RustFsContainer::start_https("dim5-tls");

    println!(
        "\n=== REAL S3 ({RUSTFS_IMAGE}, {}) — DIMENSION 5: VERSIONING, COPYOBJECT, LIFECYCLE & TLS VERIFICATION ===",
        rustfs_image_digest()
    );

    // 5a. Versioning + A:F12 dedupe-vs-delete serialization point on real RustFS 1.0.7
    let transport = Arc::new(CountingTransport::plain());
    let main_s3 = make_s3_store(
        rustfs_http.endpoint(),
        "dim5-verify",
        Some("main"),
        true,
        transport.clone(),
    );
    let stg_s3 = make_s3_store(
        rustfs_http.endpoint(),
        "dim5-verify",
        Some("staging"),
        true,
        transport.clone(),
    );
    setup_bucket(&main_s3, true);

    let payload = make_blob_payload(555_001, 1024 * 1024);
    let (id, m1) = main_s3.put_data(&payload).expect("put v1");
    let v1 = m1.version_id.clone().expect("real v1 version_id");
    let m2 = main_s3.put(&id, &payload).expect("put v2 overwrite");
    let v2 = m2.version_id.clone().expect("real v2 version_id");
    assert_ne!(
        v1, v2,
        "real S3 overwrite MUST allocate distinct x-amz-version-id"
    );

    // Conditional DELETE ?versionId=v1 leaves v2 intact!
    assert!(
        main_s3.delete(&id, Some(&v1)).expect("delete v1"),
        "deleting existing v1 must return true"
    );
    let after_v1 = main_s3
        .head(&id)
        .expect("head after v1 delete")
        .expect("v2 MUST survive conditional delete of v1");
    assert_eq!(after_v1.version_id.as_deref(), Some(v2.as_str()));
    assert_eq!(main_s3.get_verified(&id).expect("get_verified v2"), payload);

    // Stale/already-deleted versionId delete MUST return VersionMismatch (not silent Ok(true))!
    assert!(
        matches!(
            main_s3.delete(&id, Some(&v1)),
            Err(BlobError::VersionMismatch { .. })
        ),
        "re-deleting already-deleted v1 while v2 is current must report VersionMismatch"
    );
    println!(
        "  [PASS] 5a. Versioning: distinct UUIDs (v1={v1}, v2={v2}); DELETE ?versionId=v1 preserved v2; stale v1 -> VersionMismatch"
    );

    // 5b. Real server-side CopyObject (0-byte request body) + Range Resurrection
    let tier = Arc::new(S3StagingTier::new(main_s3.clone(), stg_s3.clone()));
    transport.reset();
    let copy_meta = stg_s3
        .copy_blob_from(&main_s3, &id)
        .expect("real CopyObject");
    let copy_st = transport.snapshot();
    assert_eq!(copy_st.copy_reqs, 1);
    assert_eq!(
        copy_st.tx_bytes, 0,
        "CopyObject must transmit 0 request body bytes"
    );
    let stg_vid = copy_meta
        .version_id
        .clone()
        .expect("CopyObject on versioned bucket returns x-amz-version-id");
    assert_ne!(stg_vid, v2);
    assert_eq!(
        stg_s3.get_verified(&id).expect("verify copied 1 MiB blob"),
        payload
    );

    // Delete v2 from main, verify range resurrection transfers only 4 KiB (not 1 MiB!)
    assert!(main_s3.delete(&id, Some(&v2)).expect("delete v2"));
    assert!(main_s3.head(&id).unwrap().is_none());
    let stg_blob_store = StagingBlobStore::new(tier.clone());
    transport.reset();
    let range_slice = stg_blob_store
        .get_range(&id, 65536, 4096)
        .expect("range resurrect on real RustFS");
    let rng_st = transport.snapshot();
    assert_eq!(range_slice, payload[65536..65536 + 4096]);
    assert_eq!(rng_st.copy_reqs, 1);
    assert_eq!(rng_st.tx_bytes, 0);
    assert!(
        rng_st.rx_bytes < 16 * 1024,
        "4 KiB range resurrection must not download 1 MiB blob (rx={})",
        rng_st.rx_bytes
    );
    assert!(main_s3.head(&id).unwrap().is_some());
    println!(
        "  [PASS] 5b. Server-side CopyObject: 1 MiB copy tx=0 B (stg_vid={stg_vid}), SHA-256 verified; 4 KiB range resurrect rx={} B",
        rng_st.rx_bytes
    );

    // 5c. Real S3 Bucket Lifecycle (?lifecycle) with Content-MD5 + x-amz-expiration verification
    assert_eq!(
        stg_s3.get_bucket_lifecycle().expect("get empty lifecycle"),
        None
    );
    tier.install_staging_expiration_lifecycle("rvisor-expire-staging", 1, Some(1))
        .expect("PUT ?lifecycle on real RustFS");
    let lc_xml = stg_s3
        .get_bucket_lifecycle()
        .expect("GET ?lifecycle")
        .expect("lifecycle config stored");
    assert!(lc_xml.contains("rvisor-expire-staging"));
    assert!(lc_xml.contains("staging/"));
    let stg_head = stg_s3
        .head_with_headers(&id)
        .expect("HEAD staging object")
        .expect("staging object present");
    let exp_hdr = stg_head
        .header("x-amz-expiration")
        .expect("real RustFS must attach x-amz-expiration header to staging/ objects");
    assert!(exp_hdr.contains("rvisor-expire-staging"));
    let main_head = main_s3
        .head_with_headers(&id)
        .expect("HEAD main object")
        .expect("main object present");
    assert!(
        main_head.header("x-amz-expiration").is_none(),
        "staging/ lifecycle rule must NOT match main/ objects"
    );
    println!(
        "  [PASS] 5c. Lifecycle (?lifecycle): PUT+GET round-trip OK; staging/ HEAD returned x-amz-expiration={exp_hdr:?}; main/ unaffected (note: 1-day wall-clock background expiry is not waited out)"
    );

    // 5d. Real X.509 TLS Peer Verification via RustlsHttpTransport against real RustFS --tls-path
    let trusted_tls = Arc::new(
        RustlsHttpTransport::with_custom_root_certs_pem(
            Duration::from_secs(10),
            Duration::from_secs(30),
            rustfs_tls.ca_cert_pem(),
        )
        .expect("build trusted RustlsHttpTransport"),
    );
    let tls_main = make_s3_store(
        rustfs_tls.endpoint(),
        "dim5-tls",
        Some("main"),
        true,
        trusted_tls.clone(),
    );
    let tls_stg = make_s3_store(
        rustfs_tls.endpoint(),
        "dim5-tls",
        Some("staging"),
        true,
        trusted_tls,
    );
    setup_bucket(&tls_main, true);
    let tls_payload = make_blob_payload(555_999, 64 * 1024);
    let (tls_id, _) = tls_main.put_data(&tls_payload).expect("PUT over real TLS");
    tls_stg
        .copy_blob_from(&tls_main, &tls_id)
        .expect("CopyObject over real TLS");
    assert_eq!(
        tls_stg.get_verified(&tls_id).expect("GET over real TLS"),
        tls_payload
    );

    // Negative test 1: Default WebPKI roots MUST reject the private CA cert.
    let webpki_tls = Arc::new(RustlsHttpTransport::default());
    let webpki_store = make_s3_store(
        rustfs_tls.endpoint(),
        "dim5-tls",
        Some("main"),
        true,
        webpki_tls,
    );
    let webpki_err = webpki_store
        .head(&tls_id)
        .expect_err("default WebPKI roots MUST reject self-signed private CA");

    // Negative test 2: Unrelated wrong private CA MUST reject the server cert.
    let wrong_ca_tls = Arc::new(
        RustlsHttpTransport::with_custom_root_certs_pem(
            Duration::from_secs(10),
            Duration::from_secs(30),
            rustfs_tls.wrong_ca_cert_pem(),
        )
        .expect("build wrong-CA RustlsHttpTransport"),
    );
    let wrong_ca_store = make_s3_store(
        rustfs_tls.endpoint(),
        "dim5-tls",
        Some("main"),
        true,
        wrong_ca_tls,
    );
    let wrong_ca_err = wrong_ca_store
        .head(&tls_id)
        .expect_err("wrong private CA MUST fail TLS handshake");

    // Negative test 3: PlainHttpTransport rejects https:// cleanly with InvalidConfig.
    let plain_https_store = make_s3_store(
        rustfs_tls.endpoint(),
        "dim5-tls",
        Some("main"),
        true,
        Arc::new(PlainHttpTransport::default()),
    );
    assert!(matches!(
        plain_https_store.head(&tls_id),
        Err(BlobError::InvalidConfig(_))
    ));

    println!("  [PASS] 5d. TLS Peer Verification (RustlsHttpTransport):");
    println!(
        "         - Trusted CA (2-cert ECDSA chain, SAN IP:127.0.0.1): PUT+CopyObject+GET verified"
    );
    println!("         - Default WebPKI roots rejected untrusted CA: {webpki_err}");
    println!("         - Wrong private CA rejected server cert: {wrong_ca_err}");
    println!("         - PlainHttpTransport rejected https:// with InvalidConfig");
}

// -----------------------------------------------------------------------------
// Three columns, one workload: MockS3Server | rustfs (local Docker) | AWS S3 (env)
// -----------------------------------------------------------------------------

const AWS_REQUIRED_ENV: [&str; 5] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_REGION",
    "RVISOR_S3_BUCKET_VERSIONED",
    "RVISOR_S3_BUCKET_UNVERSIONED",
];
const AWS_BUCKET_ENV: [&str; 2] = ["RVISOR_S3_BUCKET_VERSIONED", "RVISOR_S3_BUCKET_UNVERSIONED"];
const SCALE_ENV: &str = "RVISOR_S3_BENCH_OBJECTS";

/// One backend: a versioned and an unversioned bucket, and a counter shared by every store.
struct Target {
    versioned: S3Config,
    unversioned: S3Config,
    transport: Arc<dyn HttpTransport>,
    counter: Arc<S3RequestCounter>,
}

impl Target {
    fn local(endpoint: &str, ver_bucket: &str, unv_bucket: &str) -> Self {
        let cfg = |bucket: &str, versioned: bool| {
            let mut c = S3Config::new(endpoint, REGION, bucket, ACCESS_KEY, SECRET_KEY);
            c.versioned = versioned;
            c
        };
        Self {
            versioned: cfg(ver_bucket, true),
            unversioned: cfg(unv_bucket, false),
            transport: Arc::new(PlainHttpTransport::new(
                Duration::from_secs(10),
                Duration::from_secs(60),
            )),
            counter: Arc::default(),
        }
    }

    /// Everything from the environment; nothing about it is ever printed.
    fn aws() -> Result<Self, String> {
        let env = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let missing: Vec<&str> = AWS_REQUIRED_ENV
            .into_iter()
            .filter(|k| env(k).is_none())
            .collect();
        if !missing.is_empty() {
            return Err(format!("not run: {} unset", missing.join(", ")));
        }
        let cfg = |bucket_var: &str, versioned: bool| {
            let mut c = S3Config::aws(
                env("AWS_REGION").unwrap_or_default(),
                env(bucket_var).unwrap_or_default(),
                env("AWS_ACCESS_KEY_ID").unwrap_or_default(),
                env("AWS_SECRET_ACCESS_KEY").unwrap_or_default(),
            );
            c.session_token = env("AWS_SESSION_TOKEN");
            c.versioned = versioned;
            c
        };
        Ok(Self {
            versioned: cfg("RVISOR_S3_BUCKET_VERSIONED", true),
            unversioned: cfg("RVISOR_S3_BUCKET_UNVERSIONED", false),
            transport: Arc::new(RustlsHttpTransport::new(
                Duration::from_secs(10),
                Duration::from_secs(60),
            )),
            counter: Arc::default(),
        })
    }

    fn store(&self, versioned: bool, prefix: &str) -> Result<Arc<S3Store>, String> {
        let mut cfg = if versioned {
            self.versioned.clone()
        } else {
            self.unversioned.clone()
        };
        cfg.prefix = Some(prefix.to_owned());
        S3Store::with_transport(cfg, self.transport.clone())
            .map(|s| Arc::new(s.with_request_counter(self.counter.clone())))
            .map_err(|e| scrub(&e))
    }
}

/// Error text safe to print for a real account: no bucket, host, key id, account or request id.
fn scrub(e: &BlobError) -> String {
    match e {
        BlobError::HttpStatus { status, message } => {
            let code: String = message
                .rsplit('(')
                .next()
                .unwrap_or("")
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .take(64)
                .collect();
            format!("HTTP {status} {code}")
        }
        BlobError::Io(io) => format!("I/O error ({:?})", io.kind()),
        BlobError::NotFound(_) => "NotFound".into(),
        BlobError::VersionMismatch { .. } => "VersionMismatch".into(),
        BlobError::InvalidConfig(_) => "InvalidConfig (details withheld)".into(),
        _ => "BlobError (details withheld)".into(),
    }
}

fn scrub_registry(e: RegistryError) -> String {
    match e {
        RegistryError::Blob(b) => scrub(&b),
        other => format!("registry error: {other}"),
    }
}

#[test]
fn scrubbed_errors_carry_no_account_details() {
    let canary = "LeakCanary";
    let errors = [
        BlobError::HttpStatus {
            status: 403,
            message: format!("Forbidden (SignatureDoesNotMatch) {canary}"),
        },
        BlobError::HttpStatus {
            status: 301,
            message: format!("{canary}.s3.amazonaws.com (PermanentRedirect <{canary}>)"),
        },
        BlobError::Io(std::io::Error::other(format!("no host {canary}"))),
        BlobError::InvalidConfig(canary.into()),
        BlobError::InvalidFormat(canary.into()),
        BlobError::Unauthorized(canary.into()),
        BlobError::DurabilityNotMet(canary.into()),
        BlobError::ExternalNotFound {
            bucket: canary.into(),
            key: canary.into(),
        },
        BlobError::VersionMismatch {
            id: synthetic_blob_id(0),
            expected: canary.into(),
            actual: Some(canary.into()),
        },
    ];
    assert_eq!(scrub(&errors[0]), "HTTP 403 SignatureDoesNotMatch");
    assert_eq!(scrub(&errors[1]), "HTTP 301 PermanentRedirect");
    for e in errors {
        assert!(!scrub(&e).contains(canary), "{}", scrub(&e));
        let text = scrub_registry(RegistryError::Blob(e));
        assert!(!text.contains(canary), "{text}");
    }
}

fn bench_scale() -> usize {
    match std::env::var(SCALE_ENV) {
        Ok(v) => v
            .trim()
            .replace('_', "")
            .parse()
            .ok()
            .filter(|&n: &usize| n > 0)
            .unwrap_or_else(|| panic!("{SCALE_ENV} must be a positive integer")),
        Err(_) if cfg!(debug_assertions) => 200,
        Err(_) => 1_000,
    }
}

fn random_run_prefix() -> String {
    let mut bytes = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .expect("read /dev/urandom");
    format!("rvisor-bench/{}", rvisor_blob::hex_encode(&bytes))
}

/// Run `f(0..count)` on `workers` threads; stop at and return the first (scrubbed) error.
fn par_for(
    count: usize,
    workers: usize,
    f: impl Fn(usize) -> Result<(), BlobError> + Sync,
) -> Result<(), String> {
    let next = AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(None::<String>);
    thread::scope(|s| {
        for _ in 0..workers.clamp(1, count.max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    if let Err(e) = f(i) {
                        failed.lock().unwrap().get_or_insert(scrub(&e));
                        next.store(count, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
    });
    match failed.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[derive(Default)]
struct Acc {
    durs: Vec<Duration>,
    req: S3RequestCounts,
}

impl Acc {
    fn timed<T>(
        &mut self,
        counter: &S3RequestCounter,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let before = counter.snapshot();
        let t0 = Instant::now();
        let out = f()?;
        self.durs.push(t0.elapsed());
        self.req = self.req + counter.snapshot().since(&before);
        Ok(out)
    }

    fn cell(&self, note: &str) -> String {
        let (mn, md, mx) = spread_ms(&self.durs);
        let time = if self.durs.len() > 1 {
            format!("{md:.1} ms [{mn:.1}-{mx:.1}]")
        } else {
            format!("{md:.1} ms")
        };
        format!("{time} {} req{note}", self.req.total())
    }
}

fn api_breakdown(c: &S3RequestCounts) -> String {
    S3Api::ALL
        .into_iter()
        .filter(|&a| c.get(a) > 0)
        .map(|a| format!("{}={}", a.name(), c.get(a)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Purges the run prefix from both buckets if the column bails out before its own cleanup.
struct PurgeGuard {
    stores: [Arc<S3Store>; 2],
    prefix: String,
    armed: bool,
}

impl Drop for PurgeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for store in &self.stores {
            match purge_retrying(store) {
                Ok(n) => println!("  [cleanup guard] purged {n} objects under {}", self.prefix),
                Err(e) => println!(
                    "  [cleanup guard] purge under {} FAILED: {e}; purge it by hand (BENCHMARKS.md)",
                    self.prefix
                ),
            }
        }
    }
}

/// A purge is idempotent, so one transient S3 error must not leave a paid-for prefix behind.
/// The count is that of the pass that finished.
fn purge_retrying(store: &S3Store) -> Result<u64, String> {
    let mut last = String::new();
    for attempt in 0..4 {
        thread::sleep(Duration::from_secs(5 * attempt));
        match store.purge_prefix("") {
            Ok(n) => return Ok(n),
            Err(e) => last = scrub(&e),
        }
    }
    Err(last)
}

struct ColumnReport {
    rows: Vec<(String, String)>,
    counts: S3RequestCounts,
    leftover: String,
}

enum Column {
    NotRun(String),
    Failed(String),
    Done(ColumnReport),
}

type Blobs = Vec<(BlobId, Vec<u8>)>;

fn run_column(
    name: &str,
    t: &Target,
    run: &str,
    n: usize,
    (live, dead): (&Blobs, &Blobs),
    runs: usize,
) -> Result<ColumnReport, String> {
    let c = &*t.counter;
    let start = c.snapshot();
    let run_prefix = format!("{run}/");
    let ver_root = t.store(true, run)?;
    let unv_root = t.store(false, run)?;
    let mut guard = PurgeGuard {
        stores: [ver_root.clone(), unv_root.clone()],
        prefix: run_prefix.clone(),
        armed: true,
    };
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut push = |label: String, acc: &Acc, note: String| {
        println!(
            "  [{name}] {label}: {} | {}",
            acc.cell(&note),
            api_breakdown(&acc.req)
        );
        rows.push((label, acc.cell(&note)));
    };

    // Listing scale on the versioned bucket: N keys, then 10% overwrites + 10% deletes.
    let list = t.store(true, &format!("{run}/list"))?;
    let tiny = [0x33u8; 64];
    let mut acc = Acc::default();
    acc.timed(c, || {
        par_for(n, 32, |i| {
            list.put(&synthetic_blob_id(i as u64), &tiny).map(drop)
        })
    })?;
    push(
        format!("populate: PUT {n} x 64 B, 32 thr"),
        &acc,
        String::new(),
    );

    let churn = n / 10;
    let mut acc = Acc::default();
    acc.timed(c, || {
        par_for(2 * churn, 32, |i| {
            let id = synthetic_blob_id(i as u64);
            if i < churn {
                list.put(&id, &[0x77u8; 64]).map(drop)
            } else {
                list.delete(&id, None).map(drop)
            }
        })
    })?;
    push(
        format!("churn: {churn} overwrites + {churn} deletes"),
        &acc,
        String::new(),
    );

    let list_prefix = format!("{run}/list/d/");
    let mut acc = Acc::default();
    let mut st = rvisor_blob::ListPageStats::default();
    for _ in 0..runs {
        st = acc.timed(c, || {
            list.list_objects_v2_paginated(&list_prefix, Some(1000), |_| Ok(()))
                .map_err(|e| scrub(&e))
        })?;
    }
    push(
        format!("ListObjectsV2 full scan x{runs}"),
        &acc,
        format!(", {} keys", st.objects),
    );
    let mut acc = Acc::default();
    for _ in 0..runs {
        st = acc.timed(c, || {
            list.list_versions_paginated(&list_prefix, Some(1000), |_, _| Ok(()))
                .map_err(|e| scrub(&e))
        })?;
    }
    push(
        format!("ListObjectVersions full scan x{runs}"),
        &acc,
        format!(", {} ver + {} dm", st.objects, st.delete_markers),
    );

    // Current GarbageCollector on the versioned bucket (DELETE ?versionId=).
    let g = dead.len();
    let mut setup = Acc::default();
    let mut acc = Acc::default();
    for r in 0..runs {
        let s3 = t.store(true, &format!("{run}/gc-{r}"))?;
        let manifest = setup.timed(c, || put_gc_blobs(&s3, live, dead))?;
        let clock = Arc::new(ManualClock::new(SystemClock::current_unix_ms() + 100_000));
        let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        reg.register_template("t", manifest, 1)
            .map_err(scrub_registry)?;
        let gc = GarbageCollector::new(
            GcConfig::new(10_000, 5_000, 1_000, 20_000).map_err(scrub_registry)?,
            reg,
            s3,
            Arc::new(InMemoryLiveRootSource::new()),
            Arc::new(InMemoryVolumeRootSource::new()),
            clock,
        )
        .map_err(scrub_registry)?;
        let rep = acc.timed(c, || gc.collect().map_err(scrub_registry))?;
        if rep.deleted_count != g {
            return Err(format!("current GC deleted {} of {g}", rep.deleted_count));
        }
    }
    let gc_setup = format!("GC setup: PUT {}+{g} x 64 KiB + index", live.len());
    push(format!("ver {gc_setup}"), &setup, String::new());
    push(format!("ver current GC sweep x{runs}"), &acc, String::new());

    // S3StagingTier on the unversioned bucket (CopyObject condemn, then purge).
    let mut setup = Acc::default();
    let mut p1 = Acc::default();
    let mut p2 = Acc::default();
    for r in 0..runs {
        let main = t.store(false, &format!("{run}/stg-{r}/main"))?;
        let staging = t.store(false, &format!("{run}/stg-{r}/staging"))?;
        let manifest = setup.timed(c, || put_gc_blobs(&main, live, dead))?;
        let clock = Arc::new(ManualClock::new(SystemClock::current_unix_ms() + 100_000));
        let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
        reg.register_template("t", manifest, 1)
            .map_err(scrub_registry)?;
        let cfg = StagingGcConfig::new(0, 5_000, 1_000, 0, 10_000).map_err(scrub_registry)?;
        let gc = StagingGarbageCollector::new(
            cfg.clone(),
            reg,
            Arc::new(S3StagingTier::new(main, staging)),
            Arc::new(InMemoryLiveRootSource::new()),
            Arc::new(InMemoryVolumeRootSource::new()),
            clock.clone(),
        )
        .map_err(scrub_registry)?;
        let r1 = p1.timed(c, || gc.collect().map_err(scrub_registry))?;
        clock.advance(cfg.staging_grace_ms + 5_000);
        let r2 = p2.timed(c, || gc.collect().map_err(scrub_registry))?;
        if r1.condemned_count != g || r2.purged_count != g {
            return Err(format!(
                "staging GC condemned {} / purged {} of {g}",
                r1.condemned_count, r2.purged_count
            ));
        }
    }
    push(format!("unv {gc_setup}"), &setup, String::new());
    push(
        format!("unv staging P1 condemn x{runs}"),
        &p1,
        String::new(),
    );
    push(format!("unv staging P2 purge x{runs}"), &p2, String::new());

    // Delete everything this column wrote, then prove nothing is left.
    let mut acc = Acc::default();
    let purged = acc.timed(c, || {
        Ok(ver_root.purge_prefix("").map_err(|e| scrub(&e))?
            + unv_root.purge_prefix("").map_err(|e| scrub(&e))?)
    })?;
    push(
        "cleanup: list + DeleteObjects".into(),
        &acc,
        format!(", {purged} obj"),
    );

    let mut acc = Acc::default();
    let (left, leftover) = acc.timed(c, || {
        let count = |s: &S3Store| -> Result<[usize; 3], String> {
            let keys = s
                .list_objects_v2_paginated(&run_prefix, None, |_| Ok(()))
                .map_err(|e| scrub(&e))?;
            let ver = s
                .list_versions_paginated(&run_prefix, None, |_, _| Ok(()))
                .map_err(|e| scrub(&e))?;
            Ok([keys.objects, ver.objects, ver.delete_markers])
        };
        let ([vk, vv, vm], [uk, uv, um]) = (count(&ver_root)?, count(&unv_root)?);
        Ok((
            vk + vv + vm + uk + uv + um,
            format!("ver {vk}/{vv}/{vm}, unv {uk}/{uv}/{um} (keys/versions/markers)"),
        ))
    })?;
    push("verify: list run prefix".into(), &acc, String::new());
    println!("  [{name}] leftover under run prefix: {leftover}");
    if left != 0 {
        return Err(format!("leftover objects after cleanup: {leftover}"));
    }
    guard.armed = false;

    Ok(ColumnReport {
        rows,
        counts: c.snapshot().since(&start),
        leftover,
    })
}

fn put_gc_blobs(store: &Arc<S3Store>, live: &Blobs, dead: &Blobs) -> Result<BlobId, String> {
    let all: Vec<&(BlobId, Vec<u8>)> = live.iter().chain(dead).collect();
    par_for(all.len(), 16, |i| store.put(&all[i].0, &all[i].1).map(drop))?;
    let env = IndexEnvelope::new(
        IndexKind::Manifest,
        live.iter().map(|(id, _)| *id).collect(),
        b"three-column-bench".to_vec(),
    );
    store
        .put_index(&env)
        .map(|(id, _)| id)
        .map_err(|e| scrub(&e))
}

#[test]
#[ignore = "bench-s3: run via cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_0_three_columns_mock_rustfs_aws() {
    let aws = Target::aws();
    if let Err(reason) = &aws
        && AWS_BUCKET_ENV.iter().any(|k| std::env::var_os(k).is_some())
    {
        panic!("AWS column requested by {AWS_BUCKET_ENV:?} but {reason}");
    }
    let n = bench_scale();
    let runs = repeats();
    let (live_n, dead_n) = if cfg!(debug_assertions) {
        (10, 10)
    } else {
        (100, 100)
    };
    let blobs = |seed: u64, count: usize| -> Blobs {
        (0..count as u64)
            .map(|i| {
                let b = make_blob_payload(seed + i, 64 * 1024);
                (hash_data(&b), b)
            })
            .collect()
    };
    let (live, dead) = (blobs(700_000, live_n), blobs(800_000, dead_n));
    let run = random_run_prefix();

    let mock = MockS3Server::start().expect("start MockS3Server");
    mock.create_bucket("tc-ver", true);
    mock.create_bucket("tc-unv", false);
    // A rustfs that fails to start leaves its column empty; it must not cost the AWS column.
    let rustfs = if docker_available() {
        std::panic::catch_unwind(|| {
            let c = RustFsContainer::start_http("three-col");
            let t = Target::local(c.endpoint(), "tc-ver", "tc-unv");
            for versioned in [true, false] {
                let s = t.store(versioned, "setup").expect("rustfs setup store");
                setup_bucket(&s, versioned);
            }
            (c, t)
        })
        .map_err(|_| "not run: rustfs container did not start (see panic above)".to_owned())
    } else {
        Err("not run: docker unavailable".into())
    };
    let (rustfs, rustfs_target) = match rustfs {
        Ok((c, t)) => (Some(c), Ok(t)),
        Err(reason) => (None, Err(reason)),
    };

    let targets: [(&str, Result<Target, String>); 3] = [
        (
            "MockS3",
            Ok(Target::local(&mock.endpoint(), "tc-ver", "tc-unv")),
        ),
        ("rustfs (local)", rustfs_target),
        ("AWS S3", aws),
    ];

    println!(
        "\n=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 ({}, {SCALE_ENV}={n}, GC {live_n} live + {dead_n} dead x 64 KiB, {runs} runs, run prefix {run}/, rustfs image {}) ===",
        mode_label(),
        rustfs_image_digest()
    );
    let columns: Vec<(&str, Column)> = targets
        .into_iter()
        .map(|(name, target)| {
            let col = match target {
                Err(reason) => Column::NotRun(reason),
                Ok(t) => {
                    println!("--- {name} ---");
                    match run_column(name, &t, &run, n, (&live, &dead), runs) {
                        Ok(rep) => Column::Done(rep),
                        Err(e) => {
                            // Counter snapshot survives the failure, so the cost is still known.
                            println!(
                                "  [{name}] FAILED: {e}; requests sent: {}",
                                api_breakdown(&t.counter.snapshot())
                            );
                            Column::Failed(e)
                        }
                    }
                }
            };
            (name, col)
        })
        .collect();
    drop(rustfs);

    let labels: Vec<String> = columns
        .iter()
        .find_map(|(_, c)| match c {
            Column::Done(r) => Some(r.rows.iter().map(|(l, _)| l.clone()).collect()),
            _ => None,
        })
        .unwrap_or_default();
    let cell = |c: &Column, f: &dyn Fn(&ColumnReport) -> String| match c {
        Column::Done(r) => f(r),
        _ => "-".into(),
    };
    let print_row = |label: &str, cells: Vec<String>| {
        println!(
            "{label:<46} | {:<44} | {:<44} | {:<44}",
            cells[0], cells[1], cells[2]
        );
    };

    println!();
    print_row(
        "phase (wall: median [min-max], requests)",
        columns.iter().map(|(n, _)| n.to_string()).collect(),
    );
    for (i, label) in labels.iter().enumerate() {
        print_row(
            label,
            columns
                .iter()
                .map(|(_, c)| cell(c, &|r| r.rows.get(i).map_or("-".into(), |x| x.1.clone())))
                .collect(),
        );
    }
    println!("requests by API, whole column:");
    for api in S3Api::ALL {
        print_row(
            &format!("  {}", api.name()),
            columns
                .iter()
                .map(|(_, c)| cell(c, &|r| r.counts.get(api).to_string()))
                .collect(),
        );
    }
    print_row(
        "  TOTAL",
        columns
            .iter()
            .map(|(_, c)| cell(c, &|r| r.counts.total().to_string()))
            .collect(),
    );
    if columns
        .iter()
        .any(|(_, c)| matches!(c, Column::Done(r) if r.counts.retries() > 0))
    {
        print_row(
            "  retries (included above)",
            columns
                .iter()
                .map(|(_, c)| cell(c, &|r| r.counts.retries().to_string()))
                .collect(),
        );
    }
    print_row(
        "leftover under run prefix after cleanup",
        columns
            .iter()
            .map(|(_, c)| cell(c, &|r| r.leftover.clone()))
            .collect(),
    );
    for (name, c) in &columns {
        match c {
            Column::NotRun(reason) => println!("{name}: empty, {reason}"),
            Column::Failed(e) => println!("{name}: FAILED, {e}"),
            Column::Done(_) => {}
        }
    }

    let failed: Vec<&str> = columns
        .iter()
        .filter(|(_, c)| matches!(c, Column::Failed(_)))
        .map(|(n, _)| *n)
        .collect();
    assert!(failed.is_empty(), "columns failed: {failed:?}");
}

/// Manual cleanup of one AWS run, for when a run died before its own cleanup (expired session,
/// SIGKILL). `RVISOR_S3_BENCH_PURGE_PREFIX` is the `rvisor-bench/<hex>` prefix the run printed.
#[test]
#[ignore = "manual: RVISOR_S3_BENCH_PURGE_PREFIX=rvisor-bench/<hex> + AWS env, run with --ignored"]
fn purge_aws_run_prefix() {
    let Ok(prefix) = std::env::var("RVISOR_S3_BENCH_PURGE_PREFIX") else {
        println!("[SKIP purge_aws_run_prefix] RVISOR_S3_BENCH_PURGE_PREFIX unset");
        return;
    };
    let prefix = prefix.trim().trim_end_matches('/');
    let hex = prefix.strip_prefix("rvisor-bench/").unwrap_or("");
    assert!(
        hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "RVISOR_S3_BENCH_PURGE_PREFIX must be rvisor-bench/<16 hex> as printed by bench_0"
    );
    let t = Target::aws().unwrap_or_else(|reason| panic!("{reason}"));
    for versioned in [true, false] {
        let store = t.store(versioned, prefix).unwrap_or_else(|e| panic!("{e}"));
        let purged = purge_retrying(&store).unwrap_or_else(|e| panic!("purge failed: {e}"));
        let left = store
            .list_versions_paginated(&format!("{prefix}/"), None, |_, _| Ok(()))
            .unwrap_or_else(|e| panic!("verify failed: {}", scrub(&e)));
        let label = if versioned {
            "versioned"
        } else {
            "unversioned"
        };
        println!(
            "{label} bucket: purged {purged}, left {} versions + {} markers under {prefix}/",
            left.objects, left.delete_markers
        );
        assert_eq!(left.objects + left.delete_markers, 0);
    }
}
