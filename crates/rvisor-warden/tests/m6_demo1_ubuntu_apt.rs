#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Phase 2 Step 2 (M6 Demo 1): stock Ubuntu 24.04 `apt-get update`, package
//! installation, and TLS 1.3 HTTPS fetch through the real `rvisor-worker --net
//! --egress-uplink host` + `rvisor-warden` stack.
//!
//! Hermetic (no internet access required): serves two in-process local APT
//! repositories on the host's non-loopback IPv4 — one plain HTTP and one
//! TLS 1.3-only HTTPS (backed by `rustls` + an ephemeral self-signed EC P-256
//! certificate generated via `openssl`). Inside the Ubuntu 24.04 sandbox:
//! 1. Verifies `/etc/resolv.conf` contains the switch DNS proxy nameservers
//!    (`100.64.0.53` and `fd00:7276:2::53`).
//! 2. Runs `apt-get update` and `apt-get install -y hello-rvisor` over HTTP,
//!    then runs `/usr/bin/hello-rvisor` and checks its output.
//! 3. Runs `apt-get update` and `apt-get install -y hello-rvisor-tls` over
//!    TLS 1.3 HTTPS (via stock `/usr/lib/apt/methods/https` / GnuTLS), then
//!    runs `/usr/bin/hello-rvisor-tls` and checks its output.
//!
//! The Ubuntu rootfs is located the same way as `ubuntu_userland.rs`:
//! `RVISOR_UBUNTU_ROOTFS`, else `$RVISOR_UBUNTU_FIXTURE_DIR/ubuntu-rootfs`,
//! else `target/fixtures/<arch>-linux-gnu/ubuntu-rootfs`. If unconfigured,
//! the test prints `SKIP` and returns so local `cargo test` without fixtures
//! stays green.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use rustls::ServerConfig;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PlacementEpoch,
    ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest, WorkerMessage,
};
use rvisor_worker::{EgressUplinkMode, NetConfig, WorkerConfig};
use rvisor_worker_switch::IpCidr;
use sha2::{Digest, Sha256};

const WAIT_TIMEOUT: Duration = Duration::from_secs(180);
const GUEST_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `target/fixtures/<arch>-linux-gnu/`, where `cargo xtask fixtures --ubuntu` installs.
fn fixture_dir() -> PathBuf {
    match std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/fixtures")
            .join(format!("{}-linux-gnu", std::env::consts::ARCH)),
    }
}

/// A root that is configured but missing fails the test; only an unconfigured one skips.
fn ubuntu_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RVISOR_UBUNTU_ROOTFS") {
        let dir = PathBuf::from(dir);
        assert!(
            dir.join("bin/bash").exists(),
            "RVISOR_UBUNTU_ROOTFS={} has no /bin/bash",
            dir.display()
        );
        return Some(dir);
    }
    let dir = fixture_dir();
    if dir.join("ubuntu-rootfs.sha256").is_file() {
        return Some(dir.join("ubuntu-rootfs"));
    }
    assert!(
        std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR").is_none(),
        "RVISOR_UBUNTU_FIXTURE_DIR={} has no unpacked Ubuntu root",
        dir.display()
    );
    eprintln!(
        "SKIP: no Ubuntu root in {}: run `cargo xtask fixtures --ubuntu` or set RVISOR_UBUNTU_ROOTFS",
        dir.display()
    );
    None
}

/// Discover a non-loopback IPv4 address assigned to this host so the sandbox's `eth0`
/// routes packets to the worker switch instead of the sandbox's own `lo` (`127.0.0.0/8`).
fn host_non_loopback_ipv4() -> Option<Ipv4Addr> {
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("192.0.2.1:9").ok()?;
    match probe.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn append_ar_member(out: &mut Vec<u8>, name: &str, data: &[u8]) {
    assert!(name.len() <= 16, "ar member name too long: {name}");
    let header = format!(
        "{name:<16}{mtime:<12}{uid:<6}{gid:<6}{mode:<8}{size:<10}`\n",
        mtime = 0,
        uid = 0,
        gid = 0,
        mode = "100644",
        size = data.len(),
    );
    assert_eq!(header.len(), 60);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(b'\n');
    }
}

fn build_tar_gz(entries: &[(&str, u32, Option<&[u8]>)]) -> Vec<u8> {
    let enc = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = tar::Builder::new(enc);
    for &(path, mode, body) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mode(mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(1_700_000_000);
        match body {
            Some(bytes) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(bytes.len() as u64);
                header.set_cksum();
                tar.append_data(&mut header, path, bytes)
                    .expect("append tar file");
            }
            None => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_cksum();
                tar.append_data(&mut header, path, std::io::empty())
                    .expect("append tar dir");
            }
        }
    }
    let enc = tar.into_inner().expect("finish tar");
    enc.finish().expect("finish gzip")
}

/// Build a minimal valid `.deb` package that installs `/usr/bin/<bin_name>`
/// printing `<marker>`.
fn build_deb(pkg_name: &str, bin_name: &str, marker: &str) -> Vec<u8> {
    let control_text = format!(
        "Package: {pkg_name}\n\
         Version: 1.0\n\
         Architecture: all\n\
         Maintainer: rvisor <dev@rvisor.local>\n\
         Description: M6 Demo 1 test package ({pkg_name})\n"
    );
    let control_tar_gz = build_tar_gz(&[("./control", 0o644, Some(control_text.as_bytes()))]);

    let script = format!("#!/bin/sh\necho {marker}\n");
    let bin_path = format!("./usr/bin/{bin_name}");
    let data_tar_gz = build_tar_gz(&[
        ("./usr/", 0o755, None),
        ("./usr/bin/", 0o755, None),
        (&bin_path, 0o755, Some(script.as_bytes())),
    ]);

    let mut deb = Vec::new();
    deb.extend_from_slice(b"!<arch>\n");
    append_ar_member(&mut deb, "debian-binary", b"2.0\n");
    append_ar_member(&mut deb, "control.tar.gz", &control_tar_gz);
    append_ar_member(&mut deb, "data.tar.gz", &data_tar_gz);
    deb
}

/// Build an in-memory flat APT repository (`Release`, `Packages`, `pool/<deb>`).
fn build_apt_repo(pkg_name: &str, bin_name: &str, marker: &str) -> BTreeMap<String, Vec<u8>> {
    let deb = build_deb(pkg_name, bin_name, marker);
    let deb_rel = format!("pool/{pkg_name}_1.0_all.deb");
    let packages = format!(
        "Package: {pkg_name}\n\
         Version: 1.0\n\
         Architecture: all\n\
         Maintainer: rvisor <dev@rvisor.local>\n\
         Filename: {deb_rel}\n\
         Size: {size}\n\
         SHA256: {sha}\n\
         Description: M6 Demo 1 test package ({pkg_name})\n\n",
        size = deb.len(),
        sha = sha256_hex(&deb),
    )
    .into_bytes();

    let release = format!(
        "Origin: rvisor-m6-demo1\n\
         Label: rvisor-m6-demo1\n\
         Suite: local\n\
         Codename: local\n\
         Architectures: amd64 arm64 all\n\
         Date: Mon, 30 Nov 2026 00:00:00 UTC\n\
         SHA256:\n \
         {sha} {size} Packages\n",
        sha = sha256_hex(&packages),
        size = packages.len(),
    )
    .into_bytes();

    let mut files = BTreeMap::new();
    files.insert("/Release".into(), release);
    files.insert("/Packages".into(), packages);
    files.insert(format!("/{deb_rel}"), deb);
    files
}

/// Generate a self-signed EC P-256 certificate and PKCS#8 private key in DER
/// format using host `openssl`.
fn generate_self_signed_tls_config(host_ip: Ipv4Addr) -> Arc<ServerConfig> {
    let tmp = TempDir::new("rvisor-m6-demo1-tls");
    let key_pem = tmp.0.join("key.pem");
    let key_der = tmp.0.join("key.der");
    let cert_der = tmp.0.join("cert.der");

    let run_openssl = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("spawn openssl");
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let san = format!("subjectAltName=IP:{host_ip}");
    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        key_pem.to_str().unwrap(),
        "-outform",
        "DER",
        "-out",
        cert_der.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=rvisor-m6-demo1",
        "-addext",
        &san,
    ]);
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        key_pem.to_str().unwrap(),
        "-outform",
        "DER",
        "-out",
        key_der.to_str().unwrap(),
    ]);

    let cert_bytes = fs::read(&cert_der).expect("read cert.der");
    let key_bytes = fs::read(&key_der).expect("read key.der");

    let cfg =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("enable TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_bytes)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes)),
            )
            .expect("build rustls ServerConfig");
    Arc::new(cfg)
}

fn serve_http_stream<S: Read + Write>(
    stream: S,
    files: &BTreeMap<String, Vec<u8>>,
    hits: &Arc<Mutex<Vec<String>>>,
) {
    let mut reader = BufReader::new(stream);
    loop {
        let mut req_line = String::new();
        match reader.read_line(&mut req_line) {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        let req_line = req_line.trim_end_matches(['\r', '\n']);
        if req_line.is_empty() {
            continue;
        }
        let mut parts = req_line.split_whitespace();
        let (Some(method), Some(raw_target)) = (parts.next(), parts.next()) else {
            return;
        };
        let mut path = raw_target.split('?').next().unwrap_or(raw_target);
        while path.starts_with("/./") {
            path = &path[2..];
        }
        let mut close_conn = false;
        loop {
            let mut hdr = String::new();
            match reader.read_line(&mut hdr) {
                Ok(0) => return,
                Ok(_) => {
                    let trimmed = hdr.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if trimmed.eq_ignore_ascii_case("connection: close") {
                        close_conn = true;
                    }
                }
                Err(_) => return,
            }
        }

        hits.lock().unwrap().push(format!("{method} {path}"));
        let conn_hdr = if close_conn { "close" } else { "keep-alive" };
        let writer = reader.get_mut();
        match files.get(path) {
            Some(body) => {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Length: {}\r\n\
                     Content-Type: application/octet-stream\r\n\
                     Connection: {conn_hdr}\r\n\
                     \r\n",
                    body.len()
                );
                if writer.write_all(resp.as_bytes()).is_err() {
                    return;
                }
                if method != "HEAD" && writer.write_all(body).is_err() {
                    return;
                }
                if writer.flush().is_err() {
                    return;
                }
            }
            None => {
                let resp = format!(
                    "HTTP/1.1 404 Not Found\r\n\
                     Content-Length: 0\r\n\
                     Connection: {conn_hdr}\r\n\
                     \r\n"
                );
                if writer.write_all(resp.as_bytes()).is_err() || writer.flush().is_err() {
                    return;
                }
            }
        }
        if close_conn {
            return;
        }
    }
}

struct LocalRepoServer {
    port: u16,
    stop: Arc<AtomicBool>,
    hits: Arc<Mutex<Vec<String>>>,
    tls_handshakes: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl LocalRepoServer {
    fn start(
        host_ip: Ipv4Addr,
        files: BTreeMap<String, Vec<u8>>,
        tls: Option<Arc<ServerConfig>>,
    ) -> Self {
        let listener = TcpListener::bind((host_ip, 0)).expect("bind local APT repo server");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let tls_handshakes = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let hits_bg = Arc::clone(&hits);
        let tls_count_bg = Arc::clone(&tls_handshakes);
        let files = Arc::new(files);

        let thread = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                        let files = Arc::clone(&files);
                        let hits = Arc::clone(&hits_bg);
                        let tls = tls.clone();
                        let tls_count = Arc::clone(&tls_count_bg);
                        workers.push(thread::spawn(move || match tls {
                            None => serve_http_stream(stream, &files, &hits),
                            Some(cfg) => {
                                let conn = rustls::ServerConnection::new(cfg)
                                    .expect("rustls ServerConnection");
                                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                                if tls_stream.conn.complete_io(&mut tls_stream.sock).is_ok() {
                                    tls_count.fetch_add(1, Ordering::Relaxed);
                                    serve_http_stream(tls_stream, &files, &hits);
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self {
            port,
            stop,
            hits,
            tls_handshakes,
            thread: Some(thread),
        }
    }

    fn recorded_hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    fn tls_handshake_count(&self) -> u64 {
        self.tls_handshakes.load(Ordering::Relaxed)
    }
}

impl Drop for LocalRepoServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Stand-in scheduler: answers join, lease renewals, spawn lifecycle, and exit reports.
struct ControlPlane {
    conn: TcpStream,
    lease_term: LeaseTerm,
    backlog: Vec<WorkerMessage>,
    live: Vec<JobId>,
}

impl ControlPlane {
    fn accept(listener: &TcpListener) -> Self {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("worker never connected: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(WAIT_TIMEOUT)).unwrap();
        let mut cp = Self {
            conn,
            lease_term: LeaseTerm(1),
            backlog: Vec::new(),
            live: Vec::new(),
        };
        let (corr, msg) = cp.read();
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)), "{msg:?}");
        cp.send(
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                worker_id: 51,
                lease_term: cp.lease_term,
                lease_duration_ms: 120_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x51; 32],
                telemetry_interval_ms: 60_000,
            }),
            corr,
        );
        cp
    }

    fn send(&mut self, msg: &WorkerMessage, corr: u64) {
        let frame = msg
            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, corr)
            .unwrap();
        self.conn.write_all(&frame).expect("write to worker");
    }

    fn read(&mut self) -> (u64, WorkerMessage) {
        self.try_read().expect("read from worker")
    }

    fn try_read(&mut self) -> std::io::Result<(u64, WorkerMessage)> {
        let bad = |e| std::io::Error::other(format!("{e:?}"));
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        self.conn.read_exact(&mut hdr)?;
        let h = FrameHeader::decode(&hdr).map_err(bad)?;
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        self.conn.read_exact(&mut frame[FrameHeader::WIRE_LEN..])?;
        let (h, msg) = WorkerMessage::decode_frame(&frame).map_err(bad)?;
        let gone = match &msg {
            WorkerMessage::ExitReport(rep) => Some(rep.record.job_id),
            WorkerMessage::SpawnReadyEvent(ev)
                if matches!(ev.outcome, ReadyOutcome::Failed { .. }) =>
            {
                Some(ev.job_id)
            }
            _ => None,
        };
        self.live.retain(|j| Some(*j) != gone);
        Ok((h.correlation_id, msg))
    }

    fn stop_live(&mut self) {
        for job_id in self.live.clone() {
            self.terminate(job_id);
        }
        let _ = self.conn.set_read_timeout(Some(Duration::from_secs(1)));
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.live.is_empty() && Instant::now() < deadline {
            match self.try_read() {
                Ok((corr, WorkerMessage::LeaseRenewRequest(req))) => {
                    let resp = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: req.worker_id,
                        lease_term: self.lease_term,
                        lease_duration_ms: 120_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    });
                    let _ = self.conn.write_all(
                        &resp
                            .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, corr)
                            .unwrap(),
                    );
                }
                Ok((_, WorkerMessage::ExitReport(rep))) => {
                    let ack = WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    };
                    let _ = self.conn.write_all(
                        &ack.encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 0)
                            .unwrap(),
                    );
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return,
                Err(_) => {}
            }
        }
    }

    fn wait_for<T>(&mut self, mut pick: impl FnMut(&WorkerMessage) -> Option<T>) -> T {
        if let Some((i, found)) = self
            .backlog
            .iter()
            .enumerate()
            .find_map(|(i, m)| pick(m).map(|t| (i, t)))
        {
            self.backlog.remove(i);
            return found;
        }
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for worker event ({WAIT_TIMEOUT:?}); unmatched: {:?}",
                self.backlog
            );
            let (corr, msg) = self.read();
            match &msg {
                WorkerMessage::LeaseRenewRequest(req) => {
                    let resp = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: req.worker_id,
                        lease_term: self.lease_term,
                        lease_duration_ms: 120_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    });
                    self.send(&resp, corr);
                    continue;
                }
                WorkerMessage::ExitReport(rep) => {
                    let ack = WorkerMessage::ExitAck {
                        job_id: rep.record.job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    };
                    self.send(&ack, 0);
                }
                _ => {}
            }
            if let Some(found) = pick(&msg) {
                return found;
            }
            self.backlog.push(msg);
        }
    }

    fn spawn(&mut self, job_id: JobId, source: SpawnSource, mode: SpawnMode) {
        let mut request_id = [0u8; 16];
        request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
        request_id[8..10].copy_from_slice(&job_id.shard.to_le_bytes());
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source,
            mode,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 1000,
                memory_mib: 512,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 1,
            environment_id: 0,
            mesh_ids: [0; 4],
        };
        let batch = WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: self.lease_term,
            items: vec![item],
        });
        self.send(&batch, job_id.sequence);
        self.live.push(job_id);
        let admitted = self.wait_for(|m| match m {
            WorkerMessage::SpawnAdmitReply(r) if r.request_id == request_id => Some(r.decision),
            _ => None,
        });
        assert_eq!(admitted, AdmitDecision::Admitted, "{job_id:?}");
    }

    fn ready(&mut self, job_id: JobId) -> ReadyOutcome {
        self.wait_for(|m| match m {
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job_id => Some(ev.outcome.clone()),
            _ => None,
        })
    }

    fn exit_of(&mut self, job_id: JobId) -> ExitRecord {
        self.wait_for(|m| match m {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job_id => Some(rep.record),
            _ => None,
        })
    }

    fn terminate(&mut self, job_id: JobId) {
        let req = WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: self.lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 0,
        });
        self.send(&req, 0);
    }
}

struct Worker {
    tmp: TempDir,
    cp: Option<ControlPlane>,
    thread: Option<JoinHandle<std::io::Result<()>>>,
}

impl Worker {
    fn start(label: &str, net: Option<NetConfig>) -> Self {
        let tmp = TempDir::new(label);
        let journal_dir = tmp.0.join("journal");
        fs::create_dir_all(&journal_dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = WorkerConfig {
            control_plane: listener.local_addr().unwrap().to_string(),
            listen: "127.0.0.1:0".into(),
            blob_dir: tmp.0.join("blobs"),
            journal_dir,
            warden_bin: Some(PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"))),
            identity: Some(label.into()),
            reclaimable: false,
            reclaim_notice_ms: 0,
            addr_file: None,
            region_id: 0,
            az_id: 0,
            vpc_id: 0,
            imds_endpoint: None,
            imds_poll_interval_ms: rvisor_worker::DEFAULT_IMDS_POLL_INTERVAL_MS,
            warden_pool_size: 0,
            exposure_reserve_ms: None,
            initial_drain_rate_bps: None,
            pass_interval_ms: 0,
            inherit_warden_stdout: std::env::var_os("RVISOR_M6_DEMO1_GUEST_STDOUT").is_some(),
            peer_key_file: None,
            net,
            vivid: None,
            tls: None,
            upgrade_handover_sock: None,
            spec_validator: None,
            snapshot_committed_hook: None,
            cgroup_root: None,
            pager_admin_sock: None,
            data_socket: None,
            data_worker_socket: None,
            data_namespace_prefix: None,
            gpu_broker_cgroup_parent: None,
            gpu_broker_uid: None,
            gpu_broker_gid: None,
            nvidia_driver_layer: None,
            job_lifecycle_hooks: Vec::new(),
            gpu_broker_manager: None,
            gpu_scrub_adapter: None,
            gpu_scrub_command: None,
            gpu_scrub_timeout_ms: 60_000,
        };
        let thread = thread::spawn(move || rvisor_worker::worker::run(cfg));
        let cp = ControlPlane::accept(&listener);
        Self {
            tmp,
            cp: Some(cp),
            thread: Some(thread),
        }
    }

    fn cp(&mut self) -> &mut ControlPlane {
        self.cp.as_mut().unwrap()
    }

    fn blob_dir(&self) -> PathBuf {
        self.tmp.0.join("blobs")
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(mut cp) = self.cp.take() {
            cp.stop_live();
        }
        if let Some(t) = self.thread.take() {
            let res = t.join();
            if !thread::panicking() {
                res.expect("worker thread panicked").expect("worker exit");
            }
        }
    }
}

fn ingest_ubuntu_spec(blob_dir: &Path, root: &Path, script: &str) -> BlobId {
    let store = LocalDirStore::open(blob_dir).expect("open blob dir");
    let image = ingest_dir(
        &store,
        root,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ingest Ubuntu rootfs");
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: image.image_id,
            argv: vec!["/bin/bash".into(), "-c".into(), script.into()],
            env: vec![
                GUEST_PATH.into(),
                "HOME=/root".into(),
                "DEBIAN_FRONTEND=noninteractive".into(),
            ],
            tty: false,
            options: Default::default(),
        })
        .expect("store cold boot spec");
    spec
}

#[test]
fn ubuntu_apt_update_install_and_tls13_https_through_host_uplink() {
    let Some(root) = ubuntu_root() else { return };
    let Some(host_ip) = host_non_loopback_ipv4() else {
        eprintln!("SKIP: host has no non-loopback IPv4 address");
        return;
    };

    let http_repo = build_apt_repo("hello-rvisor", "hello-rvisor", "RVISOR_M6_DEMO1_PKG_OK");
    let http_server = LocalRepoServer::start(host_ip, http_repo, None);

    let https_repo = build_apt_repo(
        "hello-rvisor-tls",
        "hello-rvisor-tls",
        "RVISOR_M6_DEMO1_TLS_OK",
    );
    let tls_cfg = generate_self_signed_tls_config(host_ip);
    let https_server = LocalRepoServer::start(host_ip, https_repo, Some(tls_cfg));

    let guest_script = format!(
        r#"set -euo pipefail

# 1. Verify /etc/resolv.conf written on --nic-socket attach.
grep -qx 'nameserver 100.64.0.53' /etc/resolv.conf || {{ echo "FAIL resolv.conf ipv4"; cat /etc/resolv.conf; exit 10; }}
grep -qx 'nameserver fd00:7276:2::53' /etc/resolv.conf || {{ echo "FAIL resolv.conf ipv6"; cat /etc/resolv.conf; exit 11; }}

# Isolate APT sources from upstream Ubuntu mirrors.
rm -f /etc/apt/sources.list.d/ubuntu.sources

# 2. HTTP APT mirror: apt-get update + install + execute.
# Note: Dir::Cache::pkgcache="" / srcpkgcache="" avoids apt's binary mmap cache
# sync (`msync(2)`, currently ENOSYS in rvisor-kernel-sys).
printf 'deb [trusted=yes] http://{host_ip}:{http_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    update || {{ echo "FAIL apt-get update http"; exit 20; }}
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -y install hello-rvisor || {{ echo "FAIL apt-get install http"; exit 21; }}
out_http="$(/usr/bin/hello-rvisor)"
[ "$out_http" = "RVISOR_M6_DEMO1_PKG_OK" ] || {{ echo "FAIL hello-rvisor output: $out_http"; exit 22; }}

# 3. TLS 1.3 HTTPS APT mirror (stock /usr/lib/apt/methods/https via GnuTLS):
#    apt-get update + install + execute.
printf 'deb [trusted=yes] https://{host_ip}:{https_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    update || {{ echo "FAIL apt-get update https"; exit 30; }}
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    -y install hello-rvisor-tls || {{ echo "FAIL apt-get install https"; exit 31; }}
out_tls="$(/usr/bin/hello-rvisor-tls)"
[ "$out_tls" = "RVISOR_M6_DEMO1_TLS_OK" ] || {{ echo "FAIL hello-rvisor-tls output: $out_tls"; exit 32; }}
"#,
        host_ip = host_ip,
        http_port = http_server.port,
        https_port = https_server.port,
    );

    let mut worker = Worker::start(
        "rvisor-m6-demo1-ubuntu-apt",
        Some(NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec![IpCidr::v4(host_ip, 32)],
            ..NetConfig::default()
        }),
    );

    let spec = ingest_ubuntu_spec(&worker.blob_dir(), &root, &guest_script);
    let job_id = JobId::new(20, 1);
    let cp = worker.cp();
    cp.spawn(job_id, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
    let ready = cp.ready(job_id);
    assert!(
        matches!(ready, ReadyOutcome::Ready { .. }),
        "sandbox failed to become ready: {ready:?}"
    );
    let exit = cp.exit_of(job_id);
    let http_hits = http_server.recorded_hits();
    let https_hits = https_server.recorded_hits();
    let tls_handshakes = https_server.tls_handshake_count();

    assert!(
        exit.reason == ExitReason::Exited && exit.exit_code == 0,
        "Ubuntu M6 Demo 1 guest failed: {exit:?}\n\
         (exit codes: 10/11=resolv.conf, 20=apt update http, 21=apt install http, 22=pkg output, \
         30=apt update https, 31=apt install https, 32=tls pkg output)\n\
         http_hits={http_hits:?}\n\
         https_hits={https_hits:?}\n\
         tls_handshakes={tls_handshakes}\n\
         Tip: rerun with RVISOR_M6_DEMO1_GUEST_STDOUT=1 -- --nocapture for full guest output"
    );

    assert!(
        http_hits.iter().any(|h| h == "GET /Packages"),
        "expected HTTP GET /Packages, got {http_hits:?}"
    );
    assert!(
        http_hits
            .iter()
            .any(|h| h == "GET /pool/hello-rvisor_1.0_all.deb"),
        "expected HTTP GET /pool/hello-rvisor_1.0_all.deb, got {http_hits:?}"
    );
    assert!(
        tls_handshakes >= 1,
        "expected at least one TLS 1.3 handshake on local HTTPS server, got {tls_handshakes}"
    );
    assert!(
        https_hits.iter().any(|h| h == "GET /Packages"),
        "expected HTTPS GET /Packages, got {https_hits:?}"
    );
    assert!(
        https_hits
            .iter()
            .any(|h| h == "GET /pool/hello-rvisor-tls_1.0_all.deb"),
        "expected HTTPS GET /pool/hello-rvisor-tls_1.0_all.deb, got {https_hits:?}"
    );
}

// ============================================================================
// 3-Column Benchmarks (native Linux | gVisor runsc | rvisor)
// ============================================================================

fn bench_trials() -> usize {
    std::env::var("RVISOR_M6_BENCH_TRIALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(3)
}

fn copy_rootfs(src: &Path, dst: &Path) {
    let status = Command::new("cp")
        .arg("-a")
        .arg(src)
        .arg(dst)
        .status()
        .expect("spawn cp -a");
    assert!(
        status.success(),
        "cp -a {} {} failed",
        src.display(),
        dst.display()
    );
    // Copy host /etc/resolv.conf for native Linux and runsc --network=host.
    let _ = fs::copy("/etc/resolv.conf", dst.join("etc/resolv.conf"));
}

fn try_runsc_version_string(test_name: &str) -> Option<String> {
    let out = match Command::new("runsc").arg("--version").output() {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            eprintln!("SKIP {test_name}: runsc not found in PATH");
            return None;
        }
        Err(err) => panic!("spawn runsc --version: {err}"),
    };
    assert!(
        out.status.success(),
        "runsc --version failed ({:?}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("unknown")
            .trim()
            .to_string(),
    )
}

fn run_native_ubuntu_script(rootfs_template: &Path, script: &str) -> Duration {
    let tmp = TempDir::new("rvisor-m6-native");
    let rootfs = tmp.0.join("rootfs");
    copy_rootfs(rootfs_template, &rootfs);

    let script_file = rootfs.join("tmp/bench_script.sh");
    fs::create_dir_all(rootfs.join("tmp")).expect("create rootfs /tmp");
    fs::write(&script_file, script).expect("write bench_script.sh");

    let wrapper = r#"
set -e
ROOT="$1"
for dev in null zero full random urandom tty; do
  touch "$ROOT/dev/$dev"
  mount --bind "/dev/$dev" "$ROOT/dev/$dev"
done
mount --bind /proc "$ROOT/proc"
exec chroot "$ROOT" /bin/bash /tmp/bench_script.sh
"#;

    let t0 = Instant::now();
    let out = Command::new("unshare")
        .args(["-Urmpf", "--mount-proc", "/bin/sh", "-c", wrapper, "_"])
        .arg(&rootfs)
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("HOME", "/root")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .output()
        .expect("spawn unshare");
    let elapsed = t0.elapsed();
    if std::env::var_os("RVISOR_M6_DEMO1_GUEST_STDOUT").is_some() {
        eprint!("{}", String::from_utf8_lossy(&out.stdout));
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(
        out.status.success(),
        "native Linux unshare chroot failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    elapsed
}

fn run_runsc_ubuntu_script(rootfs_template: &Path, script: &str, tag: &str) -> Duration {
    let tmp = TempDir::new("rvisor-m6-runsc");
    let rootfs = tmp.0.join("rootfs");
    let bundle = tmp.0.join("bundle");
    let runsc_root = tmp.0.join("runsc-root");
    fs::create_dir_all(&bundle).expect("create bundle dir");
    fs::create_dir_all(&runsc_root).expect("create runsc-root dir");
    copy_rootfs(rootfs_template, &rootfs);

    let script_file = rootfs.join("etc/rvisor_bench_script.sh");
    fs::write(&script_file, script).expect("write runsc bench script");

    let config_json = format!(
        r#"{{
  "ociVersion": "1.0.0",
  "process": {{
    "terminal": false,
    "user": {{ "uid": 0, "gid": 0 }},
    "args": ["/bin/bash", "/etc/rvisor_bench_script.sh"],
    "env": [
      "{GUEST_PATH}",
      "HOME=/root",
      "DEBIAN_FRONTEND=noninteractive"
    ],
    "cwd": "/"
  }},
  "root": {{ "path": "{}", "readonly": false }},
  "mounts": [
    {{ "destination": "/proc", "type": "proc", "source": "proc" }},
    {{ "destination": "/dev", "type": "tmpfs", "source": "tmpfs" }},
    {{ "destination": "/tmp", "type": "tmpfs", "source": "tmpfs" }}
  ],
  "linux": {{
    "namespaces": [
      {{ "type": "pid" }},
      {{ "type": "ipc" }},
      {{ "type": "uts" }},
      {{ "type": "mount" }}
    ]
  }}
}}"#,
        rootfs.display()
    );
    fs::write(bundle.join("config.json"), config_json).expect("write config.json");

    let cid = format!("rvisor-m6-{tag}-{}-{}", std::process::id(), elapsed_nonce());
    let t0 = Instant::now();
    let out = Command::new("runsc")
        .arg(format!("--root={}", runsc_root.display()))
        .args([
            "--platform=systrap",
            "--rootless",
            "--ignore-cgroups",
            "--network=host",
            "run",
        ])
        .arg(format!("--bundle={}", bundle.display()))
        .arg(&cid)
        .output()
        .expect("spawn runsc");
    let elapsed = t0.elapsed();
    if std::env::var_os("RVISOR_M6_DEMO1_GUEST_STDOUT").is_some() {
        eprint!("{}", String::from_utf8_lossy(&out.stdout));
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(
        out.status.success(),
        "runsc failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    elapsed
}

fn elapsed_nonce() -> u64 {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    NONCE.fetch_add(1, Ordering::Relaxed)
}

fn run_rvisor_ubuntu_trial(worker: &mut Worker, spec: BlobId, job_id: JobId) -> Duration {
    let t0 = Instant::now();
    let cp = worker.cp();
    cp.spawn(job_id, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
    let ready = cp.ready(job_id);
    assert!(
        matches!(ready, ReadyOutcome::Ready { .. }),
        "rvisor sandbox failed to become ready: {ready:?}"
    );
    let exit = cp.exit_of(job_id);
    let elapsed = t0.elapsed();
    assert!(
        exit.reason == ExitReason::Exited && exit.exit_code == 0,
        "rvisor guest failed: {exit:?} (rerun with RVISOR_M6_DEMO1_GUEST_STDOUT=1 -- --nocapture)"
    );
    elapsed
}

fn summarize_ms(samples: &[Duration]) -> String {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(|a, b| a.total_cmp(b));
    let med = ms[ms.len() / 2];
    let min = ms[0];
    let max = *ms.last().unwrap();
    format!("{med:.1} ms ({min:.1}..{max:.1})")
}

#[test]
#[ignore = "bench: 3-column hermetic M6 Demo 1 (native Linux | runsc | rvisor)"]
fn bench_m6_demo1_hermetic_3col() {
    let Some(root) = ubuntu_root() else { return };
    let Some(host_ip) = host_non_loopback_ipv4() else {
        eprintln!("SKIP: host has no non-loopback IPv4 address");
        return;
    };
    let trials = bench_trials();
    let Some(runsc_ver) = try_runsc_version_string("bench_m6_demo1_hermetic_3col") else {
        return;
    };

    let http_repo = build_apt_repo("hello-rvisor", "hello-rvisor", "RVISOR_M6_DEMO1_PKG_OK");
    let http_server = LocalRepoServer::start(host_ip, http_repo, None);

    let https_repo = build_apt_repo(
        "hello-rvisor-tls",
        "hello-rvisor-tls",
        "RVISOR_M6_DEMO1_TLS_OK",
    );
    let tls_cfg = generate_self_signed_tls_config(host_ip);
    let https_server = LocalRepoServer::start(host_ip, https_repo, Some(tls_cfg));

    let guest_script = format!(
        r#"set -euo pipefail
rm -f /etc/apt/sources.list.d/ubuntu.sources
printf 'deb [trusted=yes] http://{host_ip}:{http_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    update >/dev/null
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -y install hello-rvisor >/dev/null
[ "$(/usr/bin/hello-rvisor)" = "RVISOR_M6_DEMO1_PKG_OK" ]

printf 'deb [trusted=yes] https://{host_ip}:{https_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    update >/dev/null
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    -y install hello-rvisor-tls >/dev/null
[ "$(/usr/bin/hello-rvisor-tls)" = "RVISOR_M6_DEMO1_TLS_OK" ]
"#,
        host_ip = host_ip,
        http_port = http_server.port,
        https_port = https_server.port,
    );

    let mut worker = Worker::start(
        "rvisor-m6-demo1-bench-hermetic",
        Some(NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec![IpCidr::v4(host_ip, 32)],
            ..NetConfig::default()
        }),
    );
    let spec = ingest_ubuntu_spec(&worker.blob_dir(), &root, &guest_script);

    let mut native_times = Vec::with_capacity(trials);
    let mut runsc_times = Vec::with_capacity(trials);
    let mut rvisor_times = Vec::with_capacity(trials);

    println!("=== M6 Demo 1 Workload B (Hermetic HTTP + TLS 1.3 HTTPS apt-get) ===");
    println!(
        "trials={trials}  runsc_version={runsc_ver}  runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=host  rvisor_platform=systrap"
    );
    for t in 0..trials {
        let d_native = run_native_ubuntu_script(&root, &guest_script);
        let d_runsc = run_runsc_ubuntu_script(&root, &guest_script, "hermetic");
        let d_rvisor = run_rvisor_ubuntu_trial(&mut worker, spec, JobId::new(21, (t + 1) as u64));
        println!(
            "trial {}: native={:.1} ms | runsc={:.1} ms | rvisor={:.1} ms",
            t + 1,
            d_native.as_secs_f64() * 1000.0,
            d_runsc.as_secs_f64() * 1000.0,
            d_rvisor.as_secs_f64() * 1000.0,
        );
        native_times.push(d_native);
        runsc_times.push(d_runsc);
        rvisor_times.push(d_rvisor);
    }
    println!(
        "| Workload B: Hermetic HTTP + TLS 1.3 apt-get ({trials} trials) | {} | {} | {} |",
        summarize_ms(&native_times),
        summarize_ms(&runsc_times),
        summarize_ms(&rvisor_times),
    );
}

#[test]
#[ignore = "bench: 3-column real-internet M6 Demo 1 (native Linux | runsc | rvisor)"]
fn bench_m6_demo1_real_internet_3col() {
    let Some(root) = ubuntu_root() else { return };
    let trials = bench_trials();
    let Some(runsc_ver) = try_runsc_version_string("bench_m6_demo1_real_internet_3col") else {
        return;
    };

    let guest_script = r#"set -euo pipefail
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Acquire::GzipIndexes=true \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o APT::Cache-Start=100000000 \
    update >/dev/null
apt-get -o APT::Sandbox::User=root \
    -o Acquire::GzipIndexes=true \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o APT::Cache-Start=100000000 \
    -y --no-install-recommends install curl ca-certificates >/dev/null
hdr="$(curl -fsSI --max-time 30 https://example.com)"
printf '%s\n' "$hdr" | grep -Eiq '^HTTP/(1\.1|2) 200'
"#;

    let mut worker = Worker::start(
        "rvisor-m6-demo1-bench-internet",
        Some(NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            ..NetConfig::default()
        }),
    );
    let spec = ingest_ubuntu_spec(&worker.blob_dir(), &root, guest_script);

    let mut native_times = Vec::with_capacity(trials);
    let mut runsc_times = Vec::with_capacity(trials);
    let mut rvisor_times = Vec::with_capacity(trials);

    println!(
        "=== M6 Demo 1 Workload A (Real-Internet apt-get update + install curl ca-certificates + HTTPS example.com) ==="
    );
    println!(
        "trials={trials}  runsc_version={runsc_ver}  runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=host  rvisor_platform=systrap"
    );
    for t in 0..trials {
        let d_native = run_native_ubuntu_script(&root, guest_script);
        let d_runsc = run_runsc_ubuntu_script(&root, guest_script, "internet");
        let d_rvisor = run_rvisor_ubuntu_trial(&mut worker, spec, JobId::new(22, (t + 1) as u64));
        println!(
            "trial {}: native={:.1} ms | runsc={:.1} ms | rvisor={:.1} ms",
            t + 1,
            d_native.as_secs_f64() * 1000.0,
            d_runsc.as_secs_f64() * 1000.0,
            d_rvisor.as_secs_f64() * 1000.0,
        );
        native_times.push(d_native);
        runsc_times.push(d_runsc);
        rvisor_times.push(d_rvisor);
    }
    println!(
        "| Workload A: Real-Internet apt-get + curl HTTPS ({trials} trials) | {} | {} | {} |",
        summarize_ms(&native_times),
        summarize_ms(&runsc_times),
        summarize_ms(&rvisor_times),
    );
}
