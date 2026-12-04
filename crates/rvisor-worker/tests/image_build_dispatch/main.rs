#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Black-box integration tests for `rvisor-worker --personality image-build`
//! driven by a real `rvisor-worker` process against a mock control plane.

mod dispatch;
mod e2e_scheduler;
mod harness;
mod recovery;

use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{ExitReason, ExitRecord, RECORD_VERSION};
use rvisor_warden_control::{ControlCommand, ExitJournal, WardenControlServer};

use harness::now_unix_ms;

/// Self-reexeced fake warden for `sandbox_job_exit_report_carries_zero_result`.
/// No-op when run directly by the test harness.
#[test]
fn fake_warden_exit_zero_helper() {
    let Ok(sock) = std::env::var("RVISOR_IMG_DISPATCH_FAKE_WARDEN_SOCK") else {
        return;
    };
    let journal = std::env::var("RVISOR_IMG_DISPATCH_FAKE_WARDEN_JOURNAL").expect("journal env");
    let server = WardenControlServer::bind(&sock).expect("bind fake warden");
    let start = match server
        .recv_command_timeout(Duration::from_secs(5))
        .expect("recv start")
    {
        Some(ControlCommand::StartColdBoot(s)) => s,
        other => panic!("expected StartColdBoot, got {other:?}"),
    };
    server.notify_ready().expect("notify ready");
    let record = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: start.job_id,
        attempt: start.attempt,
        epoch: start.epoch,
        worker_id: start.worker_id,
        reason: ExitReason::Exited,
        exit_code: 0,
        exited_at_unix_ms: now_unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    ExitJournal::write_atomic(&journal, &record).expect("write fake warden exit journal");
    let _ = server.notify_exited(record);
    let flush_deadline = Instant::now() + Duration::from_secs(1);
    while server.connected_clients() > 0 && Instant::now() < flush_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    server.shutdown();
}
