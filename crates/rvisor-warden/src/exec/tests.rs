use super::*;
use crate::fs_mount::{RootSource, SandboxFsConfig};
use crate::image::ResolvedColdBoot;
use crate::runtime::{PlatformBackend, RunningSandbox};
use std::cell::Cell;

#[path = "../../tests/common/busybox.rs"]
mod busybox;

fn sandbox(init: &str) -> Option<(RunningSandbox, busybox::RootDir)> {
    let _ = crate::runtime::ensure_host_initialized();
    let root = busybox::RootDir::with_busybox(&busybox::busybox()?, &["sh", "sleep", "cat", "ps"]);
    let sandbox = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        ResolvedColdBoot {
            rootfs: None,
            elf_bytes: Vec::new(),
            argv: vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                init.as_bytes().to_vec(),
            ],
            envp: vec![b"PATH=/bin".to_vec()],
            execfn: b"/bin/sh".to_vec(),
            tty: false,
        },
        SandboxFsConfig::with_root(RootSource::HostDir(root.0.clone())),
    )
    .unwrap();
    Some((sandbox, root))
}

fn cmd(script: &str, timeout_ms: u64) -> RuntimeExec {
    RuntimeExec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: vec![],
        workdir: None,
        timeout_ms,
    }
}

fn assert_timeout(result: RuntimeExecResult) {
    assert!(
        matches!(result, RuntimeExecResult::Failed { code: -110, .. }),
        "{result:?}"
    );
}

#[test]
fn exec_expired_in_admission_queue_times_out_before_launch() {
    let executor = GuestExecutor::new(
        Weak::new(),
        QuiescenceDomain::new(),
        Arc::new(RwLock::new(true)),
        vec![],
        Arc::new(AtomicBool::new(false)),
    );
    let admitted_at = Instant::now() - Duration::from_secs(2);
    assert_timeout(executor.exec_at(cmd("exit 0", 1000), admitted_at, None));
}

#[test]
fn exec_watch_progress_extends_deadline() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };
    let start = Instant::now();
    let last_sample = Cell::new(None);
    let progress = || {
        let now = Instant::now();
        if let Some(last) = last_sample.replace(Some(now)) {
            assert!(now - last >= Duration::from_millis(100));
        }
        start.elapsed().as_millis() as u64
    };
    let result = sandbox.executor.exec_watched(
        cmd("sleep 1; echo out; echo err >&2; exit 23", 350),
        &ExecWatch {
            progress: &progress,
            cancelled: &|| false,
        },
    );
    assert_eq!(
        result,
        RuntimeExecResult::Exited {
            exit_code: 23,
            stdout: b"out\n".to_vec(),
            stderr: b"err\n".to_vec()
        }
    );
}

#[test]
fn exec_watch_samples_progress_before_timing_out() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };
    let calls = Cell::new(0_u64);
    let progress = || calls.replace(calls.get() + 1);
    let result = sandbox.executor.exec_watched(
        cmd("sleep 0.5", 60),
        &ExecWatch {
            progress: &progress,
            cancelled: &|| false,
        },
    );
    assert!(
        matches!(result, RuntimeExecResult::Exited { exit_code: 0, .. }),
        "{result:?}"
    );
}

#[test]
fn exec_watch_constant_progress_times_out() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };
    let start = Instant::now();
    assert_timeout(sandbox.executor.exec_watched(
        cmd("exec sleep 5", 350),
        &ExecWatch {
            progress: &|| 7,
            cancelled: &|| false,
        },
    ));
    let elapsed = start.elapsed();
    assert!(
        (Duration::from_millis(350)..Duration::from_secs(3)).contains(&elapsed),
        "{elapsed:?}"
    );
}

#[test]
fn exec_watch_stall_is_measured_from_last_change() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };
    let changes = Cell::new(0_u64);
    let last_change = Cell::new(Instant::now());
    let progress = || {
        if changes.get() < 6 {
            changes.set(changes.get() + 1);
            last_change.set(Instant::now());
        }
        changes.get()
    };
    assert_timeout(sandbox.executor.exec_watched(
        cmd("exec sleep 5", 350),
        &ExecWatch {
            progress: &progress,
            cancelled: &|| false,
        },
    ));
    assert_eq!(changes.get(), 6);
    let gap = last_change.get().elapsed();
    assert!(
        (Duration::from_millis(349)..Duration::from_secs(3)).contains(&gap),
        "{gap:?}"
    );
}

#[test]
fn exec_watch_cancellation_reaps_command() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };
    let start = Instant::now();
    let result = sandbox.executor.exec_watched(
        cmd("exec sleep 7", 10_000),
        &ExecWatch {
            progress: &|| 0,
            cancelled: &|| start.elapsed() >= Duration::from_millis(250),
        },
    );
    assert!(
        matches!(result, RuntimeExecResult::Failed { code: -125, .. }),
        "{result:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    let result = sandbox.exec(cmd("ps", 5000));
    let RuntimeExecResult::Exited {
        exit_code: 0,
        stdout,
        ..
    } = result
    else {
        panic!("{result:?}")
    };
    let ps = String::from_utf8(stdout).unwrap();
    assert!(ps.contains("sleep 60") && !ps.contains("sleep 7"), "{ps}");
}

#[test]
fn exec_watch_cancelled_on_entry_starts_nothing() {
    let Some((sandbox, _root)) = sandbox("exec sleep 60") else {
        return;
    };
    let mut missing = cmd("", 10_000);
    missing.argv = vec!["/no/such/command".into()];
    let result = sandbox.executor.exec_watched(
        missing,
        &ExecWatch {
            progress: &|| 0,
            cancelled: &|| true,
        },
    );
    assert!(
        matches!(result, RuntimeExecResult::Failed { code: -125, .. }),
        "{result:?}"
    );
}

#[test]
fn exec_watch_plain_exec_keeps_fixed_deadline() {
    let Some((sandbox, _root)) = sandbox("while :; do echo x >> /progress; sleep 0.05; done")
    else {
        return;
    };
    let read_progress = || {
        let result = sandbox.exec(cmd("cat /progress", 5000));
        let RuntimeExecResult::Exited {
            exit_code: 0,
            stdout,
            ..
        } = result
        else {
            panic!("{result:?}")
        };
        stdout.len()
    };
    let ready = sandbox.exec(cmd("while [ ! -s /progress ]; do sleep 0.01; done", 5000));
    assert!(
        matches!(ready, RuntimeExecResult::Exited { exit_code: 0, .. }),
        "{ready:?}"
    );
    let before = read_progress();
    let start = Instant::now();
    assert_timeout(sandbox.exec(cmd("exec sleep 5", 350)));
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(read_progress() > before);
}
