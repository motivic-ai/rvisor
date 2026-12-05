#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! M3 S6: spawn from a snapshot manifest (resume and clone) and live snapshots,
//! driven through the real `rvisor-warden` binary, first over its control socket
//! directly and then end to end through an in-process `rvisor-worker`.

#[path = "support/manifest_spawn.rs"]
mod support;

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::LocalDirStore;
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, LeaseTerm, PlacementEpoch, ReadyOutcome, RefusalReason,
    RuntimeControlMessage, RuntimeSnapshot, RuntimeStartColdBoot, RuntimeStartFromManifest,
    RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts, SnapshotStatus, SpawnMode,
    SpawnSource,
};
use rvisor_warden_snapshot::SnapshotManifest;
use rvisor_worker::{SnapshotCommitEvent, SnapshotCommittedHook};

use support::{ControlPlane, TempDir, item, put_spinloop_spec, worker_config};

const SIGKILL: i32 = 9;

fn manifest_job_id(blob_dir: &Path, manifest: &BlobId) -> JobId {
    let store = LocalDirStore::open(blob_dir).expect("open blob dir");
    SnapshotManifest::load(&store, manifest)
        .expect("load committed manifest")
        .job_id
}

/// The spinloop's SIGTERM handler, restored with the snapshot, makes it exit 0.
fn assert_sigterm_exit(rec: &ExitRecord, job_id: JobId, epoch: PlacementEpoch) {
    assert_eq!((rec.job_id, rec.epoch), (job_id, epoch), "{rec:?}");
    assert_eq!(
        (rec.reason, rec.exit_code),
        (ExitReason::Exited, 0),
        "unexpected exit {rec:?}"
    );
}

// ---------------------------------------------------------------------------
// Direct warden control socket
// ---------------------------------------------------------------------------

struct Warden {
    child: Option<Child>,
    conn: UnixStream,
    sock: PathBuf,
    stdout: PathBuf,
}

impl Warden {
    fn spawn(dir: &Path, name: &str, blob_dir: &Path) -> Self {
        Self::spawn_on(dir, name, blob_dir, None)
    }

    /// With `Some(platform)`, the warden gets `--platform <platform>` and a bogus
    /// `RVISOR_PLATFORM`, so only the flag can pick a working backend.
    fn spawn_on(dir: &Path, name: &str, blob_dir: &Path, platform: Option<&str>) -> Self {
        let sock = dir.join(format!("{name}.sock"));
        let stdout = dir.join(format!("{name}.out"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
        match platform {
            Some(p) => cmd.args(["--platform", p]).env("RVISOR_PLATFORM", "bogus"),
            None => cmd.env_remove("RVISOR_PLATFORM"),
        };
        let child = cmd
            .arg("--control-socket")
            .arg(&sock)
            .arg("--blob-dir")
            .arg(blob_dir)
            .arg("--exit-journal")
            .arg(dir.join(format!("{name}.exit")))
            .stdin(Stdio::null())
            .stdout(fs::File::create(&stdout).expect("create warden stdout"))
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn rvisor-warden");
        let mut child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        let conn = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    if let Some(mut c) = child.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    panic!("warden {name} never bound its socket: {e}");
                }
            }
        };
        conn.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Self {
            child,
            conn,
            sock,
            stdout,
        }
    }

    fn reconnect(&mut self) {
        self.conn = UnixStream::connect(&self.sock).expect("reconnect to the warden");
        self.conn
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
    }

    /// Wait until the cold-booted spinloop printed `ready` (its SIGTERM handler is
    /// installed), so a snapshot taken now carries the handler.
    fn wait_guest_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !fs::read_to_string(&self.stdout).is_ok_and(|out| out.contains("ready")) {
            assert!(Instant::now() < deadline, "the guest never printed ready");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn send(&mut self, msg: &RuntimeControlMessage, corr: u64) {
        self.conn
            .write_all(&msg.encode_frame(corr).unwrap())
            .expect("write warden frame");
    }

    fn try_recv(&mut self) -> Option<(u64, RuntimeControlMessage)> {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        match self.conn.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                ) =>
            {
                return None;
            }
            Err(e) => panic!("read warden header: {e}"),
        }
        let h = FrameHeader::decode(&hdr).expect("decode warden header");
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        self.conn
            .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .expect("read warden payload");
        let (h, msg) = RuntimeControlMessage::decode_frame(&frame).expect("decode warden frame");
        Some((h.correlation_id, msg))
    }

    fn recv(&mut self) -> (u64, RuntimeControlMessage) {
        self.try_recv().expect("warden closed its control socket")
    }

    fn expect_error(&mut self, corr: u64) -> String {
        match self.recv() {
            (c, RuntimeControlMessage::Error { message, .. }) if c == corr => message,
            other => panic!("expected Error for corr {corr}, got {other:?}"),
        }
    }

    fn snapshot(&mut self, epoch: PlacementEpoch, corr: u64) -> BlobId {
        let req = RuntimeSnapshot {
            epoch,
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        };
        self.send(&RuntimeControlMessage::Snapshot(req), corr);
        match self.recv() {
            (c, RuntimeControlMessage::SnapshotCommitted(done)) if c == corr => {
                assert_eq!(done.captured_parts, SnapshotParts::FS_AND_MEMORY);
                assert!(done.bytes_written > 0);
                done.manifest
            }
            other => panic!("expected SnapshotCommitted, got {other:?}"),
        }
    }

    fn terminate(mut self) -> Option<ExitRecord> {
        self.kill_with_grace(5_000)
    }

    fn kill_with_grace(&mut self, grace_ms: u32) -> Option<ExitRecord> {
        self.send(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms }),
            2,
        );
        let rec = loop {
            match self.try_recv() {
                None => break None,
                Some((_, RuntimeControlMessage::Exited(rec))) => break Some(rec),
                Some(_) => {}
            }
        };
        self.wait_exit_success();
        rec
    }

    fn wait_exit_success(&mut self) {
        let mut child = self.child.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            assert!(Instant::now() < deadline, "warden did not exit");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "warden exited with {status}");
    }
}

impl Drop for Warden {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn manifest_start(
    job_id: JobId,
    epoch: PlacementEpoch,
    manifest: BlobId,
    mode: SpawnMode,
    lease_deadline_ms: u64,
) -> RuntimeControlMessage {
    RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
        job_id,
        worker_id: 1,
        attempt: Attempt(1),
        epoch,
        manifest,
        spec_blob: BlobId::ZERO,
        mode,
        lease_deadline_ms,
    })
}

#[test]
fn warden_snapshot_then_resume_and_clone_from_manifest() {
    let tmp = TempDir::new("rvisor-s6-warden");
    let blob_dir = tmp.0.join("blobs");
    let spec_blob = put_spinloop_spec(&blob_dir);
    let job = JobId::new(7, 1);
    let e1 = PlacementEpoch(1);

    let mut a = Warden::spawn(&tmp.0, "a", &blob_dir);
    a.send(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: job,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: e1,
            spec_blob,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    assert_eq!(a.recv(), (1, RuntimeControlMessage::Ready));
    a.wait_guest_ready();
    a.send(
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(9),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        3,
    );
    assert!(a.expect_error(3).contains("stale placement epoch"));
    let manifest = a.snapshot(e1, 4);
    assert_eq!(manifest_job_id(&blob_dir, &manifest), job);
    // What the worker does after a Stop snapshot: kill with no grace.
    let rec = a.kill_with_grace(0).expect("cold boot exit record");
    assert_eq!((rec.job_id, rec.epoch), (job, e1));
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Killed, SIGKILL));

    let e2 = PlacementEpoch(2);
    let mut b = Warden::spawn(&tmp.0, "b", &blob_dir);
    b.send(
        &manifest_start(job, e2, manifest, SpawnMode::Resume, 60_000),
        1,
    );
    assert_eq!(b.recv(), (1, RuntimeControlMessage::Ready));
    let resumed_manifest = b.snapshot(e2, 5);
    assert_ne!(resumed_manifest, manifest);
    assert_eq!(manifest_job_id(&blob_dir, &resumed_manifest), job);
    assert_sigterm_exit(&b.terminate().expect("resume exit record"), job, e2);

    let clone_job = JobId::new(7, 2);
    let mut c = Warden::spawn(&tmp.0, "c", &blob_dir);
    c.send(
        &manifest_start(clone_job, e1, manifest, SpawnMode::Clone, 60_000),
        1,
    );
    assert_eq!(c.recv(), (1, RuntimeControlMessage::Ready));
    let clone_manifest = c.snapshot(e1, 6);
    assert_eq!(manifest_job_id(&blob_dir, &clone_manifest), clone_job);
    assert_sigterm_exit(&c.terminate().expect("clone exit record"), clone_job, e1);
}

#[test]
fn warden_answers_snapshot_before_exit_when_killed_mid_commit() {
    let tmp = TempDir::new("rvisor-s6-midkill");
    let blob_dir = tmp.0.join("blobs");
    let spec_blob = put_spinloop_spec(&blob_dir);
    let job = JobId::new(7, 3);
    let e1 = PlacementEpoch(1);

    let mut a = Warden::spawn(&tmp.0, "a", &blob_dir);
    a.send(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: job,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: e1,
            spec_blob,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    assert_eq!(a.recv(), (1, RuntimeControlMessage::Ready));
    a.wait_guest_ready();
    // Aim the kill at the middle of the commit using one timed snapshot. The
    // assertions below hold whichever side wins.
    let t0 = Instant::now();
    a.snapshot(e1, 3);
    let half = t0.elapsed() / 2;
    a.send(
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: e1,
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        4,
    );
    thread::sleep(half);
    a.send(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        2,
    );
    let mut reply = None;
    let rec = loop {
        match a.recv() {
            (4, RuntimeControlMessage::SnapshotCommitted(done)) => reply = Some(Ok(done)),
            (4, RuntimeControlMessage::Error { message, .. }) => reply = Some(Err(message)),
            (_, RuntimeControlMessage::Exited(rec)) => break rec,
            _ => {}
        }
    };
    a.wait_exit_success();
    let reply = reply.expect("the snapshot reply must arrive before Exited");
    // A Terminate that lands after the commit is the stop the worker sends, so the
    // committed snapshot claims the exit as Moved; before it, the kill wins.
    assert!(
        matches!(
            ((rec.reason, rec.exit_code), &reply),
            ((ExitReason::Killed, SIGKILL), _) | ((ExitReason::Moved, 0), Ok(_))
        ),
        "{rec:?} after {reply:?}"
    );
    eprintln!("snapshot raced with a kill {half:?} in: {reply:?}");
    if let Ok(done) = reply {
        assert_eq!(manifest_job_id(&blob_dir, &done.manifest), job);
        let e2 = PlacementEpoch(2);
        let mut b = Warden::spawn(&tmp.0, "b", &blob_dir);
        b.send(
            &manifest_start(job, e2, done.manifest, SpawnMode::Resume, 60_000),
            1,
        );
        assert_eq!(b.recv(), (1, RuntimeControlMessage::Ready));
        assert_sigterm_exit(&b.terminate().expect("resume exit record"), job, e2);
    }
}

#[test]
fn warden_stop_snapshot_ends_the_sandbox_as_moved() {
    let tmp = TempDir::new("rvisor-s6-stop");
    let blob_dir = tmp.0.join("blobs");
    let spec_blob = put_spinloop_spec(&blob_dir);
    let e1 = PlacementEpoch(1);

    // With the worker's Terminate right after the reply, and with none (the hold ends).
    let mut manifests = Vec::new();
    for (n, terminate) in [(1u64, true), (2, false)] {
        let job = JobId::new(7, 10 + n);
        let mut a = Warden::spawn(&tmp.0, &format!("stop{n}"), &blob_dir);
        a.send(
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: job,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: e1,
                spec_blob,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        assert_eq!(a.recv(), (1, RuntimeControlMessage::Ready));
        a.wait_guest_ready();
        a.wait_guest_ready();
        let mode = if terminate {
            SnapshotMode::Stop
        } else {
            SnapshotMode::Move
        };
        a.send(
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: e1,
                mode,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            3,
        );
        let manifest = match a.recv() {
            (3, RuntimeControlMessage::SnapshotCommitted(done)) => done.manifest,
            other => panic!("expected SnapshotCommitted, got {other:?}"),
        };
        let replied = Instant::now();
        if terminate {
            a.send(
                &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
                2,
            );
        }
        let rec = loop {
            match a.try_recv() {
                None => panic!("warden closed its socket without Exited"),
                Some((_, RuntimeControlMessage::Exited(rec))) => break rec,
                Some(_) => {}
            }
        };
        let held = replied.elapsed();
        a.wait_exit_success();
        assert_eq!(
            (rec.job_id, rec.reason, rec.exit_code),
            (job, ExitReason::Moved, 0)
        );
        if terminate {
            assert!(
                held < Duration::from_secs(4),
                "held {held:?} after Terminate"
            );
        } else {
            assert!(held >= Duration::from_secs(4), "held only {held:?}");
        }
        manifests.push((n, job, manifest));
    }

    for (n, job, manifest) in manifests {
        let e2 = PlacementEpoch(2);
        // The restore follows `--platform` like a cold boot does.
        let mut b = Warden::spawn_on(&tmp.0, &format!("resume{n}"), &blob_dir, Some("ptrace"));
        b.send(
            &manifest_start(job, e2, manifest, SpawnMode::Resume, 60_000),
            1,
        );
        assert_eq!(b.recv(), (1, RuntimeControlMessage::Ready));
        assert_sigterm_exit(&b.terminate().expect("resume exit record"), job, e2);
    }
}

#[test]
fn warden_refuses_bad_manifest_starts_and_stays_idle() {
    let tmp = TempDir::new("rvisor-s6-refuse");
    let blob_dir = tmp.0.join("blobs");
    let spec_blob = put_spinloop_spec(&blob_dir);
    let job = JobId::new(8, 1);

    let mut a = Warden::spawn(&tmp.0, "a", &blob_dir);
    a.send(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id: job,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        }),
        1,
    );
    assert_eq!(a.recv(), (1, RuntimeControlMessage::Ready));
    a.wait_guest_ready();
    let manifest = a.snapshot(PlacementEpoch(1), 4);
    a.terminate();

    let missing = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x5E; 32],
    );
    let e2 = PlacementEpoch(2);
    let mut d = Warden::spawn(&tmp.0, "d", &blob_dir);
    d.send(
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: e2,
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        10,
    );
    assert!(d.expect_error(10).contains("running sandbox"));
    d.send(
        &manifest_start(job, e2, missing, SpawnMode::Resume, 60_000),
        11,
    );
    d.expect_error(11);
    d.send(
        &manifest_start(JobId::new(8, 9), e2, manifest, SpawnMode::Resume, 60_000),
        12,
    );
    assert!(d.expect_error(12).contains("resume must keep"));
    d.send(
        &manifest_start(job, e2, manifest, SpawnMode::Clone, 60_000),
        13,
    );
    assert!(d.expect_error(13).contains("clone must name a new job id"));
    d.send(&manifest_start(job, e2, manifest, SpawnMode::Resume, 0), 14);
    assert!(d.expect_error(14).contains("lease fence expired"));

    let mut v1 = manifest_start(job, e2, manifest, SpawnMode::Resume, 60_000)
        .encode_frame(15)
        .unwrap();
    v1[4..6].copy_from_slice(&1u16.to_le_bytes());
    d.conn.write_all(&v1).unwrap();
    d.expect_error(15);
    assert!(
        d.try_recv().is_none(),
        "a frame at a retired version ends the connection"
    );
    d.reconnect();
    d.send(&RuntimeControlMessage::QueryStatus, 16);
    assert_eq!(
        d.recv(),
        (16, RuntimeControlMessage::Status(RuntimeStatus::Idle))
    );
    assert_eq!(d.terminate(), None);
}

// ---------------------------------------------------------------------------
// End to end through rvisor-worker
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingHook(Mutex<Vec<SnapshotCommitEvent>>);

impl SnapshotCommittedHook for RecordingHook {
    fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[test]
fn worker_snapshots_then_resumes_and_clones_through_real_warden() {
    let tmp = TempDir::new("rvisor-s6-worker");
    let blob_dir = tmp.0.join("blobs");
    let spec = put_spinloop_spec(&blob_dir);
    let hook = Arc::new(RecordingHook::default());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = worker_config(
        listener.local_addr().unwrap(),
        &tmp.0,
        Some(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>),
    );
    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let mut cp = ControlPlane::accept(&listener, rvisor_protocol::PROTOCOL_VERSION);
    let lease = cp.lease_term;

    let job = JobId::new(3, 1);
    let (e1, e2) = (PlacementEpoch(1), PlacementEpoch(2));
    cp.spawn(
        lease,
        vec![item(
            0xA1,
            job,
            e1,
            SpawnSource::ColdBoot { spec },
            SpawnMode::Clone,
        )],
        100,
    );
    assert_eq!(cp.admit(job, 0xA1), AdmitDecision::Admitted);
    assert!(matches!(cp.ready(job, e1), ReadyOutcome::Ready { .. }));

    let stop = cp.snapshot(job, e1, SnapshotMode::Stop, 101);
    assert_eq!(stop.status, SnapshotStatus::Committed, "{stop:?}");
    assert_eq!(stop.captured_parts, SnapshotParts::FS_AND_MEMORY);
    let manifest = stop.manifest;
    assert_eq!(manifest_job_id(&blob_dir, &manifest), job);

    // Committed is sent only after the worker recorded the original's exit, so a
    // resume at the same epoch sent right after it is already tombstoned.
    let from_manifest = SpawnSource::Manifest {
        manifest,
        spec: BlobId::ZERO,
    };
    cp.spawn(
        lease,
        vec![item(0xB0, job, e1, from_manifest, SpawnMode::Resume)],
        103,
    );
    assert_eq!(
        cp.admit(job, 0xB0),
        AdmitDecision::Refused(RefusalReason::Tombstoned)
    );
    let rec = cp.exit_of(job, e1);
    assert_eq!((rec.job_id, rec.epoch), (job, e1));
    assert_eq!(
        rec.reason,
        ExitReason::Moved,
        "a stopped job is not finished: {rec:?}"
    );

    let clone_job = JobId::new(3, 2);
    cp.spawn(
        LeaseTerm(0),
        vec![item(0xC0, clone_job, e1, from_manifest, SpawnMode::Clone)],
        102,
    );
    assert_eq!(
        cp.admit(clone_job, 0xC0),
        AdmitDecision::Refused(RefusalReason::StaleLeaseTerm)
    );

    cp.spawn(
        lease,
        vec![
            item(0xB1, job, e2, from_manifest, SpawnMode::Resume),
            item(
                0xB2,
                job,
                PlacementEpoch(3),
                from_manifest,
                SpawnMode::Resume,
            ),
            item(0xC1, clone_job, e1, from_manifest, SpawnMode::Clone),
        ],
        104,
    );
    assert_eq!(cp.admit(job, 0xB1), AdmitDecision::Admitted);
    assert_eq!(
        cp.admit(job, 0xB2),
        AdmitDecision::Refused(RefusalReason::InvalidSpec)
    );
    assert_eq!(cp.admit(clone_job, 0xC1), AdmitDecision::Admitted);
    assert!(matches!(cp.ready(job, e2), ReadyOutcome::Ready { .. }));
    assert!(matches!(
        cp.ready(clone_job, e1),
        ReadyOutcome::Ready { .. }
    ));

    let stale = cp.snapshot(clone_job, PlacementEpoch(7), SnapshotMode::Fork, 105);
    assert_eq!(stale.status, SnapshotStatus::StaleTerm);
    let fork = cp.snapshot(job, e2, SnapshotMode::Fork, 106);
    assert_eq!(fork.status, SnapshotStatus::Committed, "{fork:?}");
    assert_ne!(fork.manifest, manifest);

    cp.terminate(job, e2);
    cp.terminate(clone_job, e1);
    // The worker snapshots as soon as the warden is Ready, possibly before the
    // spinloop installed its SIGTERM handler, so either exit is the snapshot's.
    for (rec, id, epoch) in [
        (cp.exit_of(job, e2), job, e2),
        (cp.exit_of(clone_job, e1), clone_job, e1),
    ] {
        assert_eq!((rec.job_id, rec.epoch), (id, epoch), "{rec:?}");
        assert!(
            matches!(
                (rec.reason, rec.exit_code),
                (ExitReason::Exited, 0) | (ExitReason::Signaled, 15)
            ),
            "unexpected exit {rec:?}"
        );
    }

    let missing_job = JobId::new(3, 3);
    let missing = SpawnSource::Manifest {
        manifest: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x5E; 32],
        ),
        spec: BlobId::ZERO,
    };
    cp.spawn(
        lease,
        vec![item(0xD1, missing_job, e1, missing, SpawnMode::Resume)],
        107,
    );
    assert_eq!(cp.admit(missing_job, 0xD1), AdmitDecision::Admitted);
    assert!(matches!(
        cp.ready(missing_job, e1),
        ReadyOutcome::Failed { .. }
    ));

    let events = hook.0.lock().unwrap().clone();
    let committed: Vec<_> = events
        .iter()
        .map(|e| (e.job_id, e.epoch, e.mode, e.manifest_blob_id))
        .collect();
    assert_eq!(
        committed,
        vec![
            (job, e1, SnapshotMode::Stop, manifest),
            (job, e2, SnapshotMode::Fork, fork.manifest),
        ]
    );

    drop(cp);
    worker
        .join()
        .expect("worker thread panicked")
        .expect("worker exit");
}
