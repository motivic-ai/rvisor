use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::{Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, RECORD_VERSION};
use rvisor_warden_control::{WardenControlServer, Wave4FsDiffRequest, error_codes};

use super::{
    FsDiff, FsDiffEntry, FsDiffFileKind, FsDiffOptions, file_kind_to_wire,
    fs_diff_options_from_request, fs_diff_to_wave4_result,
};

fn unique_sock_path(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rvisor-w4-fsdiff-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp socket dir");
    dir.join("control.sock")
}

#[test]
fn wave4_fs_diff_request_conversion_and_wire_mapping() {
    let req = Wave4FsDiffRequest {
        include_patch: true,
        max_patch_bytes: 4096,
        max_file_bytes: 1024,
        exclude_scaffold_dirs: false,
    };
    let opts = fs_diff_options_from_request(&req);
    assert_eq!(
        opts,
        FsDiffOptions {
            include_patch: true,
            max_patch_bytes: 4096,
            max_file_bytes: 1024,
            exclude_scaffold_dirs: false,
        }
    );

    let diff = FsDiff {
        added: vec![FsDiffEntry {
            path: "/etc/new.conf".into(),
            kind: FsDiffFileKind::Regular,
            size: 12,
            old_size: None,
            mode: 0o100644,
            delta_bytes: 12,
        }],
        modified: vec![],
        deleted: vec![],
        total_delta_bytes: 12,
        patch: Some("--- /dev/null\n+++ b/etc/new.conf\n".into()),
        patch_truncated: false,
    };
    let res = fs_diff_to_wave4_result(diff);
    assert_eq!(res.added.len(), 1);
    assert_eq!(res.added[0].path, "/etc/new.conf");
    assert_eq!(
        res.added[0].kind,
        file_kind_to_wire(FsDiffFileKind::Regular)
    );
    assert_eq!(res.total_delta_bytes, 12);
    assert!(!res.patch_truncated);
}

#[test]
fn wave4_control_seam_rejects_idle_and_exited_states() {
    let sock = unique_sock_path("lifecycle");
    let dir = sock.parent().unwrap().to_path_buf();
    let server = WardenControlServer::bind(&sock).expect("bind control server");

    // Idle state must be rejected with INVALID_STATE.
    let err = server
        .request_fs_diff(Wave4FsDiffRequest::default())
        .expect_err("Idle server must reject fs_diff");
    assert_eq!(err.0, error_codes::INVALID_STATE);

    // Exited state must be rejected with -ESRCH (-3).
    server
        .notify_exited(ExitRecord {
            record_version: RECORD_VERSION,
            job_id: JobId::new(1, 1),
            reason: ExitReason::Exited,
            worker_id: 1,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        })
        .expect("notify exited");
    let err = server
        .request_fs_diff(Wave4FsDiffRequest::default())
        .expect_err("Exited server must reject fs_diff");
    assert_eq!(err.0, -3);

    // Ensure command waker can be set cleanly without panicking.
    let woken = Arc::new(AtomicBool::new(false));
    let woken_c = Arc::clone(&woken);
    server.set_command_waker(Some(Arc::new(move || {
        woken_c.store(true, Ordering::SeqCst);
    })));
    server.shutdown();
    assert!(woken.load(Ordering::SeqCst));
    let _ = std::fs::remove_dir_all(dir);
}
