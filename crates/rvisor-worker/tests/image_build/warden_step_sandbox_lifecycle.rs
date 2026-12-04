use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::hash_index;
use rvisor_worker::{
    StepNetwork, StepSandbox, StepSandboxError, StepSandboxRequest, WardenStepSandbox,
};

use crate::harness::{TempDir, dir_entries, write_script};

fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pid_exists(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

struct CancelJoinGuard<T> {
    cancel: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<T>>,
}

impl<T> CancelJoinGuard<T> {
    fn new(cancel: Arc<AtomicBool>, handle: std::thread::JoinHandle<T>) -> Self {
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    fn join(mut self) -> T {
        self.handle
            .take()
            .expect("join handle present")
            .join()
            .expect("join sandbox thread")
    }
}

impl<T> Drop for CancelJoinGuard<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.cancel.store(true, Ordering::Release);
            let _ = handle.join();
        }
    }
}

#[test]
fn warden_step_sandbox_exit_0_missing_or_garbage_export_file_fails() {
    let tmp = TempDir::new("wsb-bad-export");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let base_id = hash_index(b"base-image-bad-export");
    let cancel = AtomicBool::new(false);
    let req = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/true".into()],
        env: vec![],
        cwd: "/",
        network: StepNetwork::None,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };

    // 1. Exits 0 without writing the export file.
    let no_file_script = write_script(
        tmp.path(),
        "no-export.sh",
        "#!/bin/sh\nPATH=/usr/bin:/bin\necho 'missing-export-diag' >&2\nexit 0\n",
    );
    let sb_no_file = WardenStepSandbox::new(&no_file_script, &blob_dir, &scratch_dir);
    let err = sb_no_file
        .run(&req)
        .expect_err("exit 0 without export file must fail");
    match err {
        StepSandboxError::Failed(msg) => {
            assert!(
                msg.contains("without writing export file"),
                "expected missing export file error, got {msg:?}"
            );
            assert!(
                msg.contains("missing-export-diag"),
                "expected output tail in error, got {msg:?}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(dir_entries(&scratch_dir).is_empty());

    // 2. Exits 0 after writing garbage to the export file.
    let garbage_script = write_script(
        tmp.path(),
        "garbage-export.sh",
        r#"#!/bin/sh
PATH=/usr/bin:/bin
prev=""
for a in "$@"; do
    if [ "$prev" = "--export-root" ]; then
        printf 'not-a-valid-blob-id\n' > "$a"
    fi
    prev="$a"
done
echo 'garbage-export-diag'
exit 0
"#,
    );
    let sb_garbage = WardenStepSandbox::new(&garbage_script, &blob_dir, &scratch_dir);
    let err = sb_garbage
        .run(&req)
        .expect_err("exit 0 with garbage export file must fail");
    match err {
        StepSandboxError::Failed(msg) => {
            assert!(
                msg.contains("unparsable export file"),
                "expected unparsable export file error, got {msg:?}"
            );
            assert!(
                msg.contains("garbage-export-diag"),
                "expected output tail in error, got {msg:?}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(dir_entries(&scratch_dir).is_empty());
}

#[test]
fn warden_step_sandbox_nonzero_exit_captures_both_streams_and_bounds_tail() {
    let tmp = TempDir::new("wsb-exit3");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let base_id = hash_index(b"base-image-exit3");
    let cancel = AtomicBool::new(false);
    let req = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/false".into()],
        env: vec![],
        cwd: "/",
        network: StepNetwork::Default,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };

    // 1. Short output on both stdout and stderr, exit 3.
    let short_script = write_script(
        tmp.path(),
        "exit3-short.sh",
        "#!/bin/sh\nPATH=/usr/bin:/bin\necho 'from-stdout'\necho 'from-stderr' >&2\nexit 3\n",
    );
    let sb_short = WardenStepSandbox::new(&short_script, &blob_dir, &scratch_dir);
    let exit_short = sb_short.run(&req).expect("non-zero exit returns Ok");
    assert_eq!(exit_short.status, 3);
    assert_eq!(exit_short.image, None);
    assert!(
        exit_short.output_tail.contains("from-stdout"),
        "missing stdout: {:?}",
        exit_short.output_tail
    );
    assert!(
        exit_short.output_tail.contains("from-stderr"),
        "missing stderr: {:?}",
        exit_short.output_tail
    );
    assert!(dir_entries(&scratch_dir).is_empty());

    // 2. Output exceeding 8 KiB across both streams with multi-byte UTF-8: tail bounded <= 8 KiB.
    let big_script = write_script(
        tmp.path(),
        "exit3-big.sh",
        r#"#!/bin/sh
PATH=/usr/bin:/bin
chunk="€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€"
i=0
while [ "$i" -lt 200 ]; do
    printf '%s\n' "$chunk"
    printf 'err-%03d\n' "$i" >&2
    i=$((i + 1))
done
printf 'TAIL_END_MARKER\n'
exit 3
"#,
    );
    let sb_big = WardenStepSandbox::new(&big_script, &blob_dir, &scratch_dir);
    let exit_big = sb_big.run(&req).expect("large non-zero exit returns Ok");
    assert_eq!(exit_big.status, 3);
    assert_eq!(exit_big.image, None);
    assert!(
        exit_big.output_tail.len() <= 8 * 1024,
        "tail exceeded 8 KiB: {} bytes",
        exit_big.output_tail.len()
    );
    assert!(
        exit_big.output_tail.len() > 4 * 1024,
        "tail unexpectedly small: {} bytes",
        exit_big.output_tail.len()
    );
    assert!(
        exit_big.output_tail.ends_with("TAIL_END_MARKER\n"),
        "tail did not keep end of output"
    );
    assert!(
        !exit_big.output_tail.contains('\u{FFFD}'),
        "tail must cut cleanly at a UTF-8 char boundary"
    );
    assert!(dir_entries(&scratch_dir).is_empty());
}

#[test]
fn warden_step_sandbox_signal_and_spawn_failure() {
    let tmp = TempDir::new("wsb-signal");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let base_id = hash_index(b"base-image-signal");
    let cancel = AtomicBool::new(false);
    let req = StepSandboxRequest {
        image: base_id,
        export_blob_dir: None,
        argv: vec!["/bin/true".into()],
        env: vec![],
        cwd: "/",
        network: StepNetwork::Default,
        mounts: Vec::new(),
        cancel: &cancel,
        deadline: None,
    };

    // 1. Script kills itself with SIGKILL (9).
    let sig_script = write_script(
        tmp.path(),
        "kill-self.sh",
        "#!/bin/sh\nPATH=/usr/bin:/bin\necho 'before-sigkill' >&2\n/bin/kill -9 $$\n",
    );
    let sb_sig = WardenStepSandbox::new(&sig_script, &blob_dir, &scratch_dir);
    let err = sb_sig.run(&req).expect_err("signal termination must fail");
    match err {
        StepSandboxError::Failed(msg) => {
            assert!(
                msg.contains("signal 9"),
                "expected signal 9 in error, got {msg:?}"
            );
            assert!(
                msg.contains("before-sigkill"),
                "expected output tail in error, got {msg:?}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(dir_entries(&scratch_dir).is_empty());

    // 2. Spawn failure when warden binary does not exist.
    let missing_bin = tmp.path().join("no-such-warden");
    let sb_missing = WardenStepSandbox::new(&missing_bin, &blob_dir, &scratch_dir);
    let err = sb_missing.run(&req).expect_err("missing binary must fail");
    assert!(matches!(err, StepSandboxError::Failed(_)), "got {err:?}");
    assert!(dir_entries(&scratch_dir).is_empty());
}

#[test]
fn warden_step_sandbox_cancel_and_deadline_kill_sleeping_process() {
    let tmp = TempDir::new("wsb-cancel-deadline");
    let blob_dir = tmp.path().join("blobs");
    let scratch_dir = tmp.path().join("scratch");
    fs::create_dir_all(&blob_dir).expect("mkdir blob_dir");
    fs::create_dir_all(&scratch_dir).expect("mkdir scratch_dir");

    let base_id = hash_index(b"base-image-sleep");

    // 1. Cancel during sleep: wait on PID file, cancel, verify prompt Cancelled + process gone.
    let cancel_pid_file = tmp.path().join("cancel.pid");
    let cancel_script = write_script(
        tmp.path(),
        "sleep-cancel.sh",
        &format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$$\" > \"{p}.tmp\"\n/bin/mv \"{p}.tmp\" \"{p}\"\nexec /bin/sleep 60\n",
            p = cancel_pid_file.display()
        ),
    );
    let sb_cancel = Arc::new(WardenStepSandbox::new(
        &cancel_script,
        &blob_dir,
        &scratch_dir,
    ));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let sb_bg = Arc::clone(&sb_cancel);
    let cancel_bg = Arc::clone(&cancel_flag);
    let cancel_guard = CancelJoinGuard::new(
        Arc::clone(&cancel_flag),
        std::thread::spawn(move || {
            let req = StepSandboxRequest {
                image: base_id,
                export_blob_dir: None,
                argv: vec!["/bin/sleep".into(), "60".into()],
                env: vec![],
                cwd: "/",
                network: StepNetwork::None,
                mounts: Vec::new(),
                cancel: cancel_bg.as_ref(),
                deadline: None,
            };
            sb_bg.run(&req)
        }),
    );

    let pid: u32 = wait_for_file(&cancel_pid_file, Duration::from_secs(5))
        .trim()
        .parse()
        .expect("parse script pid");
    assert!(
        pid_exists(pid),
        "script process {pid} must be alive before cancel"
    );

    let cancel_started = Instant::now();
    cancel_flag.store(true, Ordering::Release);
    let res = cancel_guard.join();
    assert_eq!(res, Err(StepSandboxError::Cancelled));
    assert!(
        cancel_started.elapsed() < Duration::from_secs(2),
        "cancel took too long: {:?}",
        cancel_started.elapsed()
    );
    assert!(
        !pid_exists(pid),
        "cancelled script process {pid} must be killed and reaped"
    );
    assert!(dir_entries(&scratch_dir).is_empty());

    // 2. Deadline during sleep: observe live PID before deadline fires, then verify TimedOut + reaped.
    let deadline_pid_file = tmp.path().join("deadline.pid");
    let deadline_script = write_script(
        tmp.path(),
        "sleep-deadline.sh",
        &format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$$\" > \"{p}.tmp\"\n/bin/mv \"{p}.tmp\" \"{p}\"\nexec /bin/sleep 60\n",
            p = deadline_pid_file.display()
        ),
    );
    let sb_deadline = Arc::new(WardenStepSandbox::new(
        &deadline_script,
        &blob_dir,
        &scratch_dir,
    ));
    let deadline_cancel = Arc::new(AtomicBool::new(false));
    let sb_dl_bg = Arc::clone(&sb_deadline);
    let dl_cancel_bg = Arc::clone(&deadline_cancel);
    let deadline_at = Instant::now() + Duration::from_secs(2);
    let deadline_guard = CancelJoinGuard::new(
        Arc::clone(&deadline_cancel),
        std::thread::spawn(move || {
            let req_deadline = StepSandboxRequest {
                image: base_id,
                export_blob_dir: None,
                argv: vec!["/bin/sleep".into(), "60".into()],
                env: vec![],
                cwd: "/",
                network: StepNetwork::None,
                mounts: Vec::new(),
                cancel: dl_cancel_bg.as_ref(),
                deadline: Some(deadline_at),
            };
            sb_dl_bg.run(&req_deadline)
        }),
    );

    let dl_pid: u32 = wait_for_file(&deadline_pid_file, Duration::from_secs(5))
        .trim()
        .parse()
        .expect("parse deadline script pid");
    assert!(
        pid_exists(dl_pid),
        "deadline script process {dl_pid} must be alive before deadline fires"
    );

    let res_deadline = deadline_guard.join();
    assert_eq!(res_deadline, Err(StepSandboxError::TimedOut));
    assert!(
        !pid_exists(dl_pid),
        "timed-out script process {dl_pid} must be killed and reaped"
    );
    assert!(dir_entries(&scratch_dir).is_empty());
}
