#![forbid(unsafe_code)]

//! `RVRP` client tests against a real `rvisor-infra-api --rpc-listen` process.
//! Skips (with a note) when `rvisor-infra-api` has not been built in this target profile.

#[path = "../../rvisor-rpc/tests/common/mod.rs"]
mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use rvisor_sdk::{
    Client, ClientConfig, CreateMode, CreateSandboxRequest, Error, ExecStreamRequest, JobId,
    JobTier, PreemptionOutcome, SnapshotMode, SnapshotRequest,
};

const ADMIN_KEY: &str = "rvk_sdk_rpc_test_admin";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Api {
    child: Child,
    http: String,
    rpc: String,
    _dir: TempDir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

fn start_api(tls: Option<(&Path, &Path)>, rpc_listen: &str) -> Option<Api> {
    let Some(bin) = api_bin() else {
        eprintln!("skipping: build `rvisor-infra-api` first (cargo build --bin rvisor-infra-api)");
        return None;
    };
    let dir = TempDir::new("api");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0", "--rpc-listen", rpc_listen])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some((cert, key)) = tls {
        cmd.arg("--rpc-tls-cert")
            .arg(cert)
            .arg("--rpc-tls-key")
            .arg(key);
    }
    let mut api = Api {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http: String::new(),
        rpc: String::new(),
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let (mut http, mut rpc) = (None, None);
    while http.is_none() || rpc.is_none() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report its addresses");
        if let Some(a) = line.strip_prefix("listening=") {
            http = Some(a.to_owned());
        } else if let Some(a) = line.strip_prefix("rpc_listen=") {
            rpc = Some(a.to_owned());
        }
    }
    api.http = format!("http://{}", http.unwrap());
    api.rpc = rpc.unwrap();
    Some(api)
}

fn create_req() -> CreateSandboxRequest {
    CreateSandboxRequest::new()
        .with_tier(JobTier::Spot)
        .with_preemption_outcome(PreemptionOutcome::Stop)
        .with_wait_ready(false)
}

#[test]
fn resume_without_digest_sends_zero_over_rvrp() {
    use rvisor_rpc::{RequestContext, RpcError, RpcHandler, RvrpServer, edge};

    struct Restore;
    impl RpcHandler for Restore {
        fn handle_unary(&self, ctx: &RequestContext, body: &[u8]) -> Result<Vec<u8>, RpcError> {
            assert_eq!(ctx.method_id, edge::METHOD_RESTORE_SANDBOX);
            let req = edge::RestoreSandboxRequest::decode(body)?;
            assert_eq!(req.mode, edge::RestoreMode::Resume);
            assert_eq!((req.job_shard, req.job_seq), (1, 7));
            assert_eq!(req.manifest_digest, [0; 32]);
            assert_eq!(
                (req.tier, req.preemption),
                (edge::JobTier::OnDemand, edge::PreemptionOutcome::Move)
            );
            Ok(edge::RestoreSandboxResponse {
                deduplicated: true,
                sandbox: edge::SandboxRecord {
                    job_shard: req.job_shard,
                    job_seq: req.job_seq,
                    state: edge::SandboxState::Exited,
                    tier: edge::JobTier::Spot,
                    preemption: edge::PreemptionOutcome::Stop,
                    worker_id: 7,
                    attempt: 1,
                    epoch: 2,
                    cpu_millis: 1000,
                    memory_mib: 512,
                    exit_code: 137,
                    exit_count: 1,
                    name: String::new(),
                    last_snapshot: [0; 32],
                    exit_reason: edge::SandboxExitReason::Killed,
                },
            }
            .encode())
        }
    }

    let server = RvrpServer::start(Default::default(), std::sync::Arc::new(Restore)).unwrap();
    let client = Client::new(ClientConfig::new(format!("rvrp://{}", server.addr()))).unwrap();
    let id = JobId::new(1, 7);
    let info = client.resume_sandbox(id, None).unwrap();
    assert_eq!(info.job_id, id);
    assert_eq!(info.tier, Some(JobTier::Spot));
    assert_eq!(info.preemption_outcome, Some(PreemptionOutcome::Stop));
    assert_eq!(info.exit.unwrap().reason, rvisor_sdk::ExitReason::Killed);
}

#[test]
fn lifecycle_over_rvrp_with_http_fallback_and_error_mapping() {
    let Some(api) = start_api(None, "127.0.0.1:0") else {
        return;
    };
    let rpc_url = format!("rvrp://{}", api.rpc);
    let client = Client::new(
        ClientConfig::new(&api.http)
            .with_api_key(ADMIN_KEY)
            .with_rpc_url(&rpc_url),
    )
    .unwrap();
    let http_only = Client::new(ClientConfig::new(&api.http).with_api_key(ADMIN_KEY)).unwrap();
    assert_eq!(client.rpc_url(), Some(rpc_url.as_str()));
    assert!(http_only.rpc_url().is_none());

    assert!(client.ping().unwrap() < Duration::from_secs(5));
    assert!(client.health().unwrap().is_ok());

    let req = create_req().with_request_id([7; 16]);
    let created = client.create_sandbox(&req).unwrap();
    assert_eq!(created.tier, Some(JobTier::Spot));
    assert_eq!(created.state, "pending");
    let retry = client.create_sandbox(&req).unwrap();
    assert_eq!(retry.job_id, created.job_id, "request_id dedup over RVRP");

    let got = client.get_sandbox(created.job_id).unwrap();
    assert_eq!(got.job_id, created.job_id);
    assert_eq!(got.preemption_outcome, Some(PreemptionOutcome::Stop));
    assert!(!got.is_exited());
    let via_http = http_only.get_sandbox(created.job_id).unwrap();
    assert_eq!((via_http.job_id, via_http.tier), (got.job_id, got.tier));

    let from_http = http_only.create_sandbox(&create_req()).unwrap();
    let listed = client.list_sandboxes().unwrap();
    for id in [created.job_id, from_http.job_id] {
        assert!(
            listed.iter().any(|s| s.job_id == id),
            "{id:?} missing from RVRP list"
        );
    }

    let missing = client.get_sandbox(JobId::new(0, 999_999_999)).unwrap_err();
    assert!(missing.is_not_found(), "{missing}");
    assert!(missing.to_string().contains("rvrp:GetSandbox"), "{missing}");

    let unplaced = client
        .terminate_sandbox(created.job_id, Some(0))
        .unwrap_err();
    assert_eq!(unplaced.status_code(), Some(409), "{unplaced}");

    let chunks = client
        .stream_exec(
            created.job_id,
            ExecStreamRequest {
                job_shard: 0,
                job_seq: 0,
                chunk_count: 2,
                chunk_bytes: 16,
                delay_ms: 0,
                stdin_chunk: b"hello".to_vec(),
            },
        )
        .unwrap();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].data, vec![b'x'; 16]);
    assert_eq!(chunks[2].data, b"hello");
    assert_eq!(chunks.iter().map(|c| c.seq).collect::<Vec<_>>(), [0, 1, 2]);

    let resume = CreateSandboxRequest::resume(JobId::new(0, 999_999_998))
        .with_mode(CreateMode::Resume)
        .with_wait_ready(false);
    let err = client.create_sandbox(&resume).unwrap_err();
    assert!(err.to_string().contains("rvrp:RestoreSandbox"), "{err}");

    // Clone and resume WITH manifest_digest route over RVRP RestoreSandbox.
    let clone_req = CreateSandboxRequest::clone_from([0xab; 32])
        .with_tier(JobTier::Spot)
        .with_name("cloned-box")
        .with_wait_ready(false);
    let clone_err = client.create_sandbox(&clone_req).unwrap_err();
    assert!(clone_err.is_not_found(), "{clone_err}");
    assert!(
        clone_err.to_string().contains("rvrp:RestoreSandbox"),
        "clone did not route over RVRP RestoreSandbox: {clone_err}"
    );

    let resume_manifest = CreateSandboxRequest::resume_from(JobId::new(0, 999_999_997), [0xab; 32])
        .with_wait_ready(false);
    let resume_err = client.create_sandbox(&resume_manifest).unwrap_err();
    assert!(resume_err.is_not_found(), "{resume_err}");
    assert!(
        resume_err.to_string().contains("rvrp:RestoreSandbox"),
        "resume with manifest_digest did not route over RVRP RestoreSandbox: {resume_err}"
    );

    // Snapshot with Fork/Stop routes over RVRP SnapshotSandbox.
    let snap_pending = client
        .snapshot_sandbox(created.job_id, &SnapshotRequest::new(SnapshotMode::Fork))
        .unwrap_err();
    assert_eq!(snap_pending.status_code(), Some(409), "{snap_pending}");
    let snap_missing = client
        .snapshot_sandbox(
            JobId::new(0, 999_999_996),
            &SnapshotRequest::new(SnapshotMode::Stop),
        )
        .unwrap_err();
    assert!(snap_missing.is_not_found(), "{snap_missing}");
    assert!(
        snap_missing.to_string().contains("rvrp:SnapshotSandbox"),
        "snapshot did not route over RVRP SnapshotSandbox: {snap_missing}"
    );

    // Template snapshot mode falls back to HTTP (501) on dual client.
    let snap_tpl = client
        .snapshot_sandbox(
            created.job_id,
            &SnapshotRequest::new(SnapshotMode::Template),
        )
        .unwrap_err();
    assert!(snap_tpl.is_not_implemented(), "{snap_tpl}");
    assert!(
        snap_tpl.to_string().contains("/v1/sandboxes/"),
        "template snapshot did not fall back to HTTP: {snap_tpl}"
    );

    let bad_key = Client::new(
        ClientConfig::new(&api.http)
            .with_api_key("wrong")
            .with_rpc_url(&rpc_url),
    )
    .unwrap();
    assert_eq!(
        bad_key
            .get_sandbox(created.job_id)
            .unwrap_err()
            .status_code(),
        Some(401)
    );

    let rpc_only = Client::new(ClientConfig::new(&rpc_url).with_api_key(ADMIN_KEY)).unwrap();
    assert_eq!(rpc_only.base_url(), rpc_url);
    assert!(rpc_only.health().unwrap().is_ok());
    assert_eq!(
        rpc_only.get_sandbox(created.job_id).unwrap().job_id,
        created.job_id
    );
    assert!(matches!(
        rpc_only.admin().list_workers(),
        Err(Error::InvalidConfig(_))
    ));
    let rpc_only_tpl = rpc_only
        .snapshot_sandbox(
            created.job_id,
            &SnapshotRequest::new(SnapshotMode::Template),
        )
        .unwrap_err();
    assert!(rpc_only_tpl.is_not_implemented(), "{rpc_only_tpl}");
    assert!(matches!(http_only.ping(), Err(Error::InvalidConfig(_))));

    for _ in 0..64 {
        client.get_sandbox(created.job_id).unwrap();
    }
}

/// On Linux a bound, non-listening `SO_REUSEADDR` socket keeps the port out of the ephemeral pool
/// while the API rebinds it; elsewhere that needs `SO_REUSEPORT`, which the API does not set.
fn hold_port() -> (Option<socket2::Socket>, String) {
    if !cfg!(target_os = "linux") {
        return (None, "127.0.0.1:0".into());
    }
    let hold = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    hold.set_reuse_address(true).unwrap();
    hold.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let addr = hold.local_addr().unwrap().as_socket().unwrap().to_string();
    (Some(hold), addr)
}

#[test]
fn reconnects_after_the_api_restarts_on_the_same_port() {
    let (_hold, rpc_listen) = hold_port();
    let Some(api) = start_api(None, &rpc_listen) else {
        return;
    };
    let client =
        Client::new(ClientConfig::new(format!("rvrp://{}", api.rpc)).with_api_key(ADMIN_KEY))
            .unwrap();
    let exec = |id| {
        let req = ExecStreamRequest {
            job_shard: 0,
            job_seq: 0,
            chunk_count: 1,
            chunk_bytes: 4,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        client.stream_exec(id, req).map(|c| c.len())
    };
    let first = client.create_sandbox(&create_req()).unwrap();
    client.ping().unwrap();
    assert_eq!(exec(first.job_id).unwrap(), 1);

    let rpc_listen = api.rpc.clone();
    drop(api);
    let Some(_api) = start_api(None, &rpc_listen) else {
        return;
    };
    let second = client.create_sandbox(&create_req()).unwrap();
    assert_eq!(exec(second.job_id).unwrap(), 1);
    client.ping().unwrap();
    assert_eq!(
        client.get_sandbox(second.job_id).unwrap().job_id,
        second.job_id
    );
}

#[test]
fn rvrps_tls13_with_ca_cert_and_server_name() {
    let tls = common::generate_ephemeral_localhost_tls();
    let dir = TempDir::new("tls");
    let (cert, key, ca) = (
        dir.0.join("cert.pem"),
        dir.0.join("key.pem"),
        dir.0.join("ca.pem"),
    );
    fs::write(&cert, &tls.server_cert_pem).unwrap();
    fs::write(&key, &tls.server_key_pem).unwrap();
    fs::write(&ca, &tls.ca_cert_pem).unwrap();
    let Some(api) = start_api(Some((&cert, &key)), "127.0.0.1:0") else {
        return;
    };
    let port = api.rpc.rsplit_once(':').unwrap().1;
    let url = format!("rvrps://127.0.0.1:{port}");

    let no_ca = Client::new(ClientConfig::new(&url).with_api_key(ADMIN_KEY));
    assert!(matches!(no_ca, Err(Error::InvalidConfig(_))));

    let client = Client::new(
        ClientConfig::new(&url)
            .with_api_key(ADMIN_KEY)
            .with_rpc_ca_cert(ca.to_str().unwrap())
            .with_rpc_server_name("localhost"),
    )
    .unwrap();
    let created = client.create_sandbox(&create_req()).unwrap();
    assert_eq!(
        client.get_sandbox(created.job_id).unwrap().job_id,
        created.job_id
    );
    assert!(client.ping().is_ok());

    let wrong_name = Client::new(
        ClientConfig::new(&url)
            .with_api_key(ADMIN_KEY)
            .with_rpc_ca_cert(ca.to_str().unwrap())
            .with_rpc_server_name("not-the-cert.example"),
    )
    .unwrap();
    let e = wrong_name.get_sandbox(created.job_id).unwrap_err();
    assert!(e.to_string().contains("not valid for name"), "{e}");

    let other_ca = dir.0.join("other-ca.pem");
    fs::write(
        &other_ca,
        common::generate_ephemeral_localhost_tls().ca_cert_pem,
    )
    .unwrap();
    let untrusted = Client::new(
        ClientConfig::new(&url)
            .with_api_key(ADMIN_KEY)
            .with_rpc_ca_cert(other_ca.to_str().unwrap())
            .with_rpc_server_name("localhost"),
    )
    .unwrap();
    let e = untrusted.get_sandbox(created.job_id).unwrap_err();
    assert!(e.to_string().contains("invalid peer certificate"), "{e}");

    let plain = Client::new(ClientConfig::new(format!("rvrp://127.0.0.1:{port}"))).unwrap();
    let e = plain.get_sandbox(created.job_id).unwrap_err();
    assert_eq!(e.status_code(), Some(503), "{e}");
}
