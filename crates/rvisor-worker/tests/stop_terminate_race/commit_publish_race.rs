use std::fs;
use std::io::{ErrorKind, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, ExitReason, JobId, LeaderTerm, LeaseTerm, PlacementEpoch, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus, TerminateRequest, TerminateStatus, WorkerMessage,
};
use rvisor_worker::{SnapshotCommitEvent, SnapshotCommittedHook, WorkerConfig};

use crate::harness::{
    accept_join, new_temp_dir, read_worker_frame, send_inbound, spawn_job,
    write_fake_warden_launcher, write_worker_msg,
};

/// Blocks in the commit hook until the test lets it go.
struct GatedHook {
    entered: Mutex<mpsc::Sender<SnapshotCommitEvent>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl SnapshotCommittedHook for GatedHook {
    fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
        let _ = self.entered.lock().unwrap().send(event);
        let _ = self
            .release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30));
    }
}

struct PublishingStop {
    _tmp: tempfile::TempDir,
    worker: thread::JoinHandle<std::io::Result<()>>,
    cp_stream: TcpStream,
    listen_addr: SocketAddr,
    lease_term: LeaseTerm,
    job_id: JobId,
    manifest: BlobId,
    release: mpsc::Sender<()>,
    stop: thread::JoinHandle<WorkerMessage>,
}

/// An in-process worker with one job whose `Stop` snapshot committed: the commit hook is
/// still running, and the warden's hold has run out, so it has ended the stopped sandbox by
/// itself and reported it `Moved`.
fn stop_whose_warden_ended_while_the_commit_is_published(
    prefix: &str,
    sequence: u64,
) -> PublishingStop {
    let tmp = new_temp_dir(prefix);
    let rendezvous_path = tmp.path().join("rendezvous.sock");
    let rendezvous = UnixListener::bind(&rendezvous_path).expect("bind rendezvous");
    rendezvous.set_nonblocking(true).unwrap();
    let launcher =
        write_fake_warden_launcher(tmp.path(), "end_after_commit", Some(&rendezvous_path));

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let hook = Arc::new(GatedHook {
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake cp");
    let blob_dir = tmp.path().join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let cfg = WorkerConfig {
        control_plane: cp_listener.local_addr().unwrap().to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir: tmp.path().join("journal"),
        warden_bin: Some(launcher),
        identity: Some("inproc-worker".into()),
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
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        pager_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: None,
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: None,
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        drain_sock: None,
        drain_control: None,
        spec_validator: None,
        snapshot_committed_hook: Some(hook as Arc<dyn SnapshotCommittedHook>),
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
        egress_proxy_admin_socket: None,
        egress_proxy_gateway_addr: None,
        secrets_seal_key_file: None,
        bucket_credential_resolver: None,
    };
    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let (mut cp_stream, listen_addr, lease_term) = accept_join(&cp_listener);

    let job_id = JobId::new(1, sequence);
    spawn_job(&mut cp_stream, lease_term, job_id);

    let stop = thread::spawn(move || {
        send_inbound(
            listen_addr,
            &WorkerMessage::SnapshotRequest(SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term,
                job_id,
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            20,
        )
    });

    let event = entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the commit hook did not run");
    assert_eq!(event.job_id, job_id);
    assert_eq!(event.mode, SnapshotMode::Stop);

    fs::write(rendezvous_path.with_extension("go"), b"").expect("end the warden's hold");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rendezvous.accept() {
            Ok((mut s, _)) => {
                let mut b = [0u8; 1];
                s.read_exact(&mut b).expect("read rendezvous byte");
                break;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("fake warden did not end by itself: {e}"),
        }
    }

    PublishingStop {
        _tmp: tmp,
        worker,
        cp_stream,
        listen_addr,
        lease_term,
        job_id,
        manifest: event.manifest_blob_id,
        release: release_tx,
        stop,
    }
}

fn expect_no_frame_within(stream: &TcpStream, wait: Duration) {
    stream.set_read_timeout(Some(wait)).unwrap();
    let got = stream.peek(&mut [0u8; 1]);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    match got {
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        other => panic!("the worker sent a frame while the commit was published: {other:?}"),
    }
}

/// The warden holds a stopped sandbox for a few seconds and then ends it by itself. When
/// that happens while the worker still publishes the commit, the exit is recorded only
/// after the hook returns, as `Moved` with the manifest, and the stop answers `Committed`.
#[test]
fn a_stop_whose_warden_ends_while_the_commit_is_published_keeps_its_manifest() {
    let mut t = stop_whose_warden_ended_while_the_commit_is_published("rvisor-stop-publish", 4);

    expect_no_frame_within(&t.cp_stream, Duration::from_millis(300));
    t.release.send(()).unwrap();

    match t.stop.join().expect("stop thread") {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "stop failed: {r:?}");
            assert_eq!(r.manifest, t.manifest);
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    let (hdr, exit_msg) = read_worker_frame(&mut t.cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, t.job_id);
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(
                rep.result, t.manifest,
                "the Moved exit must carry the manifest the hook was given"
            );
            write_worker_msg(
                &mut t.cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }

    drop(t.cp_stream);
    t.worker
        .join()
        .expect("worker thread")
        .expect("worker exits cleanly when the control plane closes");
}

/// A terminate that arrives in the same window takes the exit: it is recorded at once,
/// while the hook still runs, as `Killed` with no manifest, though the warden's own record
/// says `Moved`; and the stop answers `AlreadyExited`.
#[test]
fn a_terminate_while_the_commit_is_published_ends_the_job_for_good() {
    let mut t = stop_whose_warden_ended_while_the_commit_is_published("rvisor-stop-publish-t", 5);

    let term_resp = send_inbound(
        t.listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: t.lease_term,
            job_id: t.job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        21,
    );
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, t.job_id);
            assert_eq!(r.status, TerminateStatus::AlreadyExited);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    let (hdr, exit_msg) = read_worker_frame(&mut t.cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, t.job_id);
            assert_eq!(rep.record.reason, ExitReason::Killed);
            assert_eq!(rep.result, BlobId::ZERO);
            write_worker_msg(
                &mut t.cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }

    t.release.send(()).unwrap();
    match t.stop.join().expect("stop thread") {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::AlreadyExited, "{r:?}");
            assert!(r.manifest.is_zero());
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    drop(t.cp_stream);
    t.worker
        .join()
        .expect("worker thread")
        .expect("worker exits cleanly when the control plane closes");
}
