#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use rvisor_bench::{
    run_single_exec_cutover, run_single_scm_cutover, verify_scm_rollback_on_green_crash,
};

/// Serializes high-FD tests inside the shared test process so concurrent 260-socketpair tests do
/// not exceed a `1024` soft `RLIMIT_NOFILE` when `cargo test` runs them in parallel.
static HIGH_FD_LOCK: Mutex<()> = Mutex::new(());

fn bench_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rvisor-bench"))
}

#[test]
fn scm_rights_batches_above_linux_scm_max_fd_253() {
    let _guard = HIGH_FD_LOCK.lock().unwrap();
    // 260 FDs exceeds Linux SCM_MAX_FD (253) and exercises 3 batches at MAX_FDS_PER_MSG=128.
    let sample = run_single_scm_cutover(&bench_bin(), 260, 16)
        .expect("SCM_RIGHTS cutover with 260 FDs and 16B in-flight continuity must succeed");
    assert_eq!(sample.scm_batches, 3);
    assert!(sample.rollback_ready);
    assert!(sample.total_cutover_ms > 0.0);
    assert!(sample.quiesce_pause_us > 0.0);
    assert!(sample.state_bytes > 260 * 64);
}

#[test]
fn both_mechanisms_preserve_lossless_byte_stream_continuity() {
    let _guard = HIGH_FD_LOCK.lock().unwrap();
    let bin = bench_bin();

    // 32 bytes of per-socket deterministic in-flight payload queued while worker is frozen.
    let scm = run_single_scm_cutover(&bin, 32, 32)
        .expect("SCM_RIGHTS must preserve 32B in-flight byte stream across 32 sockets");
    assert!(scm.rollback_ready);
    assert!(scm.quiesce_pause_us > 0.0);

    let exec = run_single_exec_cutover(&bin, 32, 32)
        .expect("execve+memfd must preserve 32B in-flight byte stream across 32 sockets");
    assert!(!exec.rollback_ready);
    assert!(exec.quiesce_pause_us > 0.0);
    assert_eq!(scm.state_bytes, exec.state_bytes);
}

#[test]
fn execve_memfd_handles_260_inherited_fds() {
    let _guard = HIGH_FD_LOCK.lock().unwrap();
    let sample = run_single_exec_cutover(&bench_bin(), 260, 8)
        .expect("execve+memfd cutover with 260 FDs must succeed");
    assert!(!sample.rollback_ready);
    assert!(sample.total_cutover_ms > 0.0);
    assert!(sample.quiesce_pause_us > 0.0);
}

#[test]
fn scm_rights_rolls_back_losslessly_when_green_crashes_before_ack() {
    verify_scm_rollback_on_green_crash(&bench_bin(), 16)
        .expect("Blue must detect Green crash before ACK and resume all 16 sockets losslessly");
}

#[test]
fn cli_cutover_json_and_table_output_shape() {
    let out = Command::new(bench_bin())
        .args([
            "cutover", "--fds", "1,16", "--iters", "2", "--warmup", "0", "--json",
        ])
        .output()
        .expect("failed to execute rvisor-bench cutover --json");
    assert!(
        out.status.success(),
        "rvisor-bench cutover --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("json stdout must be UTF-8");
    let trimmed = stdout.trim();
    assert!(trimmed.starts_with('{') && trimmed.ends_with('}'));
    for needle in [
        "\"benchmark\":\"cutover\"",
        "\"iters\":2",
        "\"max_fds_per_scm_msg\":128",
        "\"rows\":[",
        "\"fds\":1,",
        "\"fds\":16,",
        "\"scm_rights\":{",
        "\"execve_memfd\":{",
        "\"total_cutover_ms\":{",
        "\"quiesce_pause_us\":{",
        "\"rollback_ready\":true",
        "\"rollback_ready\":false",
        "\"min\":",
        "\"p50\":",
        "\"p95\":",
        "\"max\":",
    ] {
        assert!(
            trimmed.contains(needle),
            "JSON output missing `{needle}`:\n{trimmed}"
        );
    }

    let table_out = Command::new(bench_bin())
        .args(["cutover", "--fds", "4", "--iters", "2", "--warmup", "0"])
        .output()
        .expect("failed to execute rvisor-bench cutover table");
    assert!(
        table_out.status.success(),
        "rvisor-bench cutover table failed: {}",
        String::from_utf8_lossy(&table_out.stderr)
    );
    let table_stdout = String::from_utf8(table_out.stdout).expect("table stdout must be UTF-8");
    assert!(table_stdout.contains("SCM_RIGHTS (side-by-side)"));
    assert!(table_stdout.contains("execve + memfd (in-place)"));
    assert!(table_stdout.contains("Quiesce blackout ratio"));
}
