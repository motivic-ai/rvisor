#![forbid(unsafe_code)]

//! Deterministic integration tests for issue #403: a `TerminateRequest` racing
//! an in-flight `SnapshotMode::Stop` must never leave the sandbox stopped
//! (`ExitReason::Moved`) and resumable. And for issue #2112: a warden that ends a
//! stopped sandbox by itself while the worker still publishes the commit must not cost
//! the stop its manifest.

mod commit_publish_race;
mod harness;
mod outbox_race;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ENVELOPE_VERSION, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_protocol::{ExitReason, ExitRecord, RECORD_VERSION};
use rvisor_warden_control::{ControlCommand, RuntimeSnapshotCommitted, WardenControlServer};

use harness::{now_unix_ms, write_exit_journal_atomic};

/// Self-reexec helper acting as a v2 warden with deterministic stop/terminate synchronization.
#[test]
fn fake_warden_race_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_RACE_WARDEN_CONTROL_SOCKET") else {
        return;
    };
    let blob_dir = PathBuf::from(std::env::var("RVISOR_RACE_WARDEN_BLOB_DIR").unwrap());
    let exit_journal = PathBuf::from(std::env::var("RVISOR_RACE_WARDEN_EXIT_JOURNAL").unwrap());
    let mode = std::env::var("RVISOR_RACE_WARDEN_MODE").unwrap_or_else(|_| "immediate".into());
    let rendezvous = std::env::var("RVISOR_RACE_RENDEZVOUS").ok();

    let server = WardenControlServer::bind(&sock_path).expect("bind fake warden server");
    let start = loop {
        match server.recv_command_timeout(Duration::from_millis(20)) {
            Ok(Some(ControlCommand::StartColdBoot(s))) => break s,
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => return,
        }
    };
    server.notify_ready().expect("notify ready");

    let start_wall = Instant::now();
    let mut terminate_count = 0u32;
    while start_wall.elapsed() < Duration::from_secs(20) {
        match server.recv_command_timeout(Duration::from_millis(10)) {
            Ok(Some(ControlCommand::Snapshot {
                request,
                client_id,
                correlation_id,
            })) => {
                let store = LocalDirStore::open(&blob_dir).expect("open helper blob dir");
                let mut payload = b"RVSM".to_vec();
                payload.extend_from_slice(&start.job_id.to_le_bytes());
                payload.extend_from_slice(&request.epoch.0.to_le_bytes());
                payload.extend_from_slice(&now_unix_ms().to_le_bytes());
                let (manifest, _) = store
                    .put_index(&IndexEnvelope {
                        version: ENVELOPE_VERSION,
                        kind: IndexKind::Manifest,
                        refs: Vec::new(),
                        payload,
                    })
                    .expect("persist helper manifest");
                let _ = server.notify_snapshot_result(
                    client_id,
                    correlation_id,
                    Ok(RuntimeSnapshotCommitted {
                        manifest,
                        captured_parts: request.parts,
                        bytes_written: 0,
                    }),
                );
                if mode == "end_after_commit" {
                    // What the warden does when its hold on a stopped sandbox runs out. The
                    // test ends the hold, once the worker is publishing the commit.
                    let hold_over =
                        PathBuf::from(rendezvous.as_ref().unwrap()).with_extension("go");
                    let held = Instant::now();
                    while !hold_over.exists() && held.elapsed() < Duration::from_secs(15) {
                        thread::sleep(Duration::from_millis(2));
                    }
                    let rec = ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id: start.job_id,
                        reason: ExitReason::Moved,
                        worker_id: start.worker_id,
                        epoch: start.epoch,
                        attempt: start.attempt,
                        exit_code: 0,
                        exited_at_unix_ms: now_unix_ms(),
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    };
                    write_exit_journal_atomic(&exit_journal, &rec);
                    let _ = server.notify_exited(rec);
                    if let Some(ref rpath) = rendezvous
                        && let Ok(mut s) = UnixStream::connect(rpath)
                    {
                        let _ = s.write_all(b"1");
                    }
                    thread::sleep(Duration::from_millis(15));
                    break;
                }
            }
            Ok(Some(ControlCommand::Terminate(_t))) => {
                terminate_count += 1;
                if mode == "pause_after_first_terminate" && terminate_count == 1 {
                    if let Some(ref rpath) = rendezvous
                        && let Ok(mut s) = UnixStream::connect(rpath)
                    {
                        let _ = s.write_all(b"1");
                    }
                    // Stay alive until the racing TerminateRequest delivers the second Terminate.
                    continue;
                }
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason: ExitReason::Killed,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code: 9,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                write_exit_journal_atomic(&exit_journal, &rec);
                let _ = server.notify_exited(rec);
                thread::sleep(Duration::from_millis(15));
                break;
            }
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        }
    }
}
