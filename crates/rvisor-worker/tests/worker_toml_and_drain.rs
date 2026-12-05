#![forbid(unsafe_code)]

//! Integration tests for `/etc/rvisor/worker.toml` (`--config`) loading, CLI flag override
//! precedence, live `DrainControlServer` Unix socket transitions, and worker runtime drain/uncordon
//! enforcement against a mock control plane.

use std::fs;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, GpuKind, HashAlgorithm, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    RefusalReason, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, WorkerMessage,
};
use rvisor_worker::journal::now_unix_ms;
use rvisor_worker::wire::{read_worker_frame, write_worker_frame_with_version};
use rvisor_worker::{CliAction, DrainControl, WorkerTlsConfig, parse_args};
#[cfg(unix)]
use rvisor_worker::{DrainControlServer, send_drain_command};

#[test]
fn cli_config_loads_pr3094_worker_toml_and_respects_cli_overrides() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let toml_path = tmp.path().join("worker.toml");
    let blob_dir = tmp.path().join("blobs");
    let journal_dir = tmp.path().join("journal");
    let drain_sock = tmp.path().join("drain.sock");

    let rendered = format!(
        r#"
version = "0.1.0"
region = "us-west-2"
az = "us-west-2a"
spot = true
private_addr = "127.0.0.1:0"
advertise_addr = ""
supervise = "systemd"

[control_plane]
api_internal_url = "https://api.us-west-2.rvisor.internal:8443"
scheduler_addr = "10.0.0.10:7001"
edge_addr = ""
data_addr = "10.0.0.12:7003"
registry_addr = ""
volume_addr = "10.0.0.14:7005"

[svid]
cert_path = "/etc/rvisor/svid/worker.pem"
key_path = "/etc/rvisor/svid/worker-key.pem"
trust_bundle_path = "/etc/rvisor/svid/trust-bundle.pem"
renew_url = "https://api.us-west-2.rvisor.internal:8443/internal/v1/workers/svid/renew"

[relays]
enable_data_relay = true
enable_pager = true

[hardware]
kvm = true
gpu_count = 2

[hardware.labels]
"nvidia.com/gpu" = "a100"

[worker]
blob_dir = "{blob_dir}"
journal_dir = "{journal_dir}"
drain_sock = "{drain_sock}"
identity = "worker-00000000000000000001"
"#,
        blob_dir = blob_dir.display(),
        journal_dir = journal_dir.display(),
        drain_sock = drain_sock.display(),
    );
    fs::write(&toml_path, rendered).expect("write worker.toml");

    // 1. Parse directly from --config without extra flags.
    let action = parse_args("rvisor-worker", ["--config", toml_path.to_str().unwrap()])
        .expect("parse --config");
    let CliAction::RunWorker(cfg) = action else {
        panic!("expected RunWorker, got {action:?}");
    };
    assert_eq!(cfg.control_plane, "10.0.0.10:7001");
    assert_eq!(cfg.listen, "127.0.0.1:0");
    assert_eq!(cfg.blob_dir, blob_dir);
    assert_eq!(cfg.journal_dir, journal_dir);
    assert_eq!(cfg.drain_sock, Some(drain_sock.clone()));
    assert_eq!(cfg.identity.as_deref(), Some("worker-00000000000000000001"));
    assert!(cfg.reclaimable);
    assert_ne!(cfg.region_id, 0);
    assert_ne!(cfg.az_id, 0);
    assert_eq!(
        cfg.tls,
        Some(WorkerTlsConfig {
            cert_path: PathBuf::from("/etc/rvisor/svid/worker.pem"),
            key_path: PathBuf::from("/etc/rvisor/svid/worker-key.pem"),
            trust_bundle_path: PathBuf::from("/etc/rvisor/svid/trust-bundle.pem"),
            trust_domain: "rvisor.internal".to_owned(),
            region: "us-west-2".to_owned(),
            renew_url: Some(
                "https://api.us-west-2.rvisor.internal:8443/internal/v1/workers/svid/renew"
                    .to_owned()
            ),
        })
    );

    // 2. Explicit CLI flags override TOML values regardless of flag order.
    let override_sock = tmp.path().join("override-drain.sock");
    let action_override = parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            "127.0.0.1:9999",
            "--listen",
            "127.0.0.1:8888",
            "--region-id",
            "7",
            "--az-id",
            "3",
            "--tls-trust-domain",
            "rvisor.override",
            "--drain-sock",
            override_sock.to_str().unwrap(),
            "--config",
            toml_path.to_str().unwrap(),
        ],
    )
    .expect("parse with CLI overrides");
    let CliAction::RunWorker(cfg2) = action_override else {
        panic!("expected RunWorker, got {action_override:?}");
    };
    assert_eq!(cfg2.control_plane, "127.0.0.1:9999");
    assert_eq!(cfg2.listen, "127.0.0.1:8888");
    assert_eq!(cfg2.region_id, 7);
    assert_eq!(cfg2.az_id, 3);
    assert_eq!(cfg2.drain_sock, Some(override_sock));
    assert_eq!(
        cfg2.tls.as_ref().map(|t| t.trust_domain.as_str()),
        Some("rvisor.override")
    );
}

#[test]
fn cli_config_minimal_worker_toml_uses_canonical_defaults_and_renew_url_override() {
    use rvisor_common::worker_config::{
        DEFAULT_TOML_TRUST_DOMAIN, DEFAULT_WORKER_BLOB_DIR, DEFAULT_WORKER_JOURNAL_DIR,
        DEFAULT_WORKER_LISTEN,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let toml_path = tmp.path().join("minimal.toml");
    fs::write(
        &toml_path,
        r#"
region = "us-east-1"

[control_plane]
scheduler_addr = "10.0.0.10:7001"

[svid]
cert_path = "/etc/rvisor/svid/worker.pem"
key_path = "/etc/rvisor/svid/worker-key.pem"
trust_bundle_path = "/etc/rvisor/svid/trust-bundle.pem"
renew_url = "https://10.0.0.10:8443/v1/renew"
"#,
    )
    .expect("write minimal worker.toml");

    let CliAction::RunWorker(cfg) =
        parse_args("rvisor-worker", ["--config", toml_path.to_str().unwrap()])
            .expect("parse minimal --config")
    else {
        panic!("expected RunWorker");
    };
    assert_eq!(cfg.control_plane, "10.0.0.10:7001");
    assert_eq!(cfg.listen, DEFAULT_WORKER_LISTEN);
    assert_eq!(cfg.blob_dir, PathBuf::from(DEFAULT_WORKER_BLOB_DIR));
    assert_eq!(cfg.journal_dir, PathBuf::from(DEFAULT_WORKER_JOURNAL_DIR));
    let tls = cfg.tls.as_ref().expect("tls configured from [svid]");
    assert_eq!(tls.trust_domain, DEFAULT_TOML_TRUST_DOMAIN);
    assert_eq!(tls.region, "us-east-1");
    assert_eq!(
        cfg.svid_renew_url(),
        Some("https://10.0.0.10:8443/v1/renew")
    );

    // Explicit --svid-renew-url overrides [svid].renew_url.
    let CliAction::RunWorker(cfg_override) = parse_args(
        "rvisor-worker",
        [
            "--config",
            toml_path.to_str().unwrap(),
            "--svid-renew-url",
            "https://10.0.0.99:9443/v1/renew",
        ],
    )
    .expect("parse with --svid-renew-url override") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_override.svid_renew_url(),
        Some("https://10.0.0.99:9443/v1/renew")
    );
}

#[cfg(unix)]
#[test]
fn drain_control_server_unix_socket_lifecycle_and_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let sock_path = tmp.path().join("drain.sock");
    let control = Arc::new(DrainControl::new());

    {
        let server =
            DrainControlServer::bind(&sock_path, Arc::clone(&control)).expect("bind drain server");
        let mode = fs::metadata(server.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "drain socket must be restricted to 0600");

        let s0 = send_drain_command(server.path(), "status", None).expect("status 0");
        assert!(!s0.draining);
        assert_eq!(s0.transitions, 0);

        let s1 =
            send_drain_command(server.path(), "drain", Some("rolling maintenance")).expect("drain");
        assert!(s1.draining);
        assert_eq!(s1.reason.as_deref(), Some("rolling maintenance"));
        assert_eq!(s1.transitions, 1);
        assert!(control.is_draining());

        let s2 = send_drain_command(server.path(), "status", None).expect("status 1");
        assert_eq!(s2, s1);

        let s3 = send_drain_command(server.path(), "uncordon", None).expect("uncordon");
        assert!(!s3.draining);
        assert_eq!(s3.reason, None);
        assert_eq!(s3.transitions, 2);
        assert!(!control.is_draining());
    }

    assert!(
        !sock_path.exists(),
        "DrainControlServer::drop must clean up its Unix socket"
    );
}

#[cfg(unix)]
#[test]
fn worker_runtime_drain_and_uncordon_updates_telemetry_and_refuses_spawns() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let blob_dir = tmp.path().join("blobs");
    let journal_dir = tmp.path().join("journal");
    let drain_sock = tmp.path().join("worker-drain.sock");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cp");
    let cp_addr = cp_listener.local_addr().unwrap();

    let action = parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            &cp_addr.to_string(),
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--journal-dir",
            journal_dir.to_str().unwrap(),
            "--drain-sock",
            drain_sock.to_str().unwrap(),
        ],
    )
    .expect("parse worker args");
    let CliAction::RunWorker(cfg) = action else {
        panic!("expected RunWorker");
    };

    let worker_handle = thread::spawn(move || rvisor_worker::worker::run(cfg));

    // Accept worker join on mock control plane.
    cp_listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut cp = loop {
        match cp_listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept worker failed: {e}"),
        }
    };
    cp.set_nonblocking(false).unwrap();
    cp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    cp.set_write_timeout(Some(Duration::from_secs(10))).unwrap();

    let (hdr, msg) = read_worker_frame(&mut cp)
        .expect("read join")
        .expect("eof on join");
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    write_worker_frame_with_version(
        &mut cp,
        PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 77,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            negotiated_protocol_version: PROTOCOL_VERSION,
            tunnel_key: [0u8; 32],
        }),
        hdr.correlation_id,
    )
    .expect("write join response");

    // 1. Trigger drain via the worker's live Unix socket.
    let drained = send_drain_command(&drain_sock, "drain", Some("host patch")).expect("drain");
    assert!(drained.draining);

    // Worker immediately emits an urgent TelemetryBatch with draining=true.
    wait_for_telemetry_draining(&mut cp, true);

    // 2. Submitting a SpawnBatch while drained MUST be refused with RefusalReason::Draining.
    let item = SpawnItem {
        gpu_count: 0,
        gpu_kind: GpuKind::ANY,
        request_id: [0x11; 16],
        job_id: JobId::new(1, 501),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x22; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Rvisor,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 30_000,
        tenant_id: 1,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    };
    write_worker_frame_with_version(
        &mut cp,
        PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        }),
        99,
    )
    .expect("send spawn batch");

    let admit_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < admit_deadline,
            "timed out waiting for SpawnAdmitReply"
        );
        let (_, frame) = read_worker_frame(&mut cp)
            .expect("read frame")
            .expect("eof");
        if let WorkerMessage::SpawnAdmitReply(reply) = frame {
            assert_eq!(reply.job_id, JobId::new(1, 501));
            assert_eq!(
                reply.decision,
                AdmitDecision::Refused(RefusalReason::Draining)
            );
            break;
        }
    }

    // 3. Uncordon via the live Unix socket and verify telemetry flips back to draining=false.
    let active = send_drain_command(&drain_sock, "uncordon", None).expect("uncordon");
    assert!(!active.draining);
    wait_for_telemetry_draining(&mut cp, false);

    // Cleanly close mock control-plane connection so worker exits.
    drop(cp);
    let res = worker_handle.join().expect("join worker thread");
    assert!(res.is_ok(), "worker exited with error: {res:?}");
}

#[cfg(unix)]
fn wait_for_telemetry_draining(cp: &mut TcpStream, expected: bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for TelemetryBatch draining={expected}"
        );
        let (_, msg) = read_worker_frame(cp).expect("read telemetry").expect("eof");
        if let WorkerMessage::TelemetryBatch(batch) = msg
            && batch.draining == expected
        {
            return;
        }
    }
}
