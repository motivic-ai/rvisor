use super::*;
use crate::fs_mount::{RootSource, SandboxFsConfig};
use crate::image::ResolvedColdBoot;
use crate::runtime::{PlatformBackend, RunningSandbox};
use std::cell::Cell;

#[path = "../tests/common/busybox.rs"]
mod busybox;

#[test]
fn live_snapshot_collects_queued_unix_rights() {
    use rvisor_blob::{BlobStore, MemoryStore};
    use rvisor_kernel_fs::{FileDescDropAction, OpenFileTarget, VfsSnapshot};
    use rvisor_kernel_sys::TaskExit;
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden_snapshot::CaptureOptions;

    let dir = busybox::RootDir::new("rvisor-unix-gc");
    let exe = dir.0.join("unix-gc");
    let target = if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-musl"
    } else {
        "x86_64-unknown-linux-musl"
    };
    assert!(
        std::process::Command::new("rustc")
            .args(["--edition=2024", "--target", target])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&exe)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/guests/unix_gc.rs"
            ))
            .status()
            .unwrap()
            .success()
    );
    let boot = crate::image::resolve_direct_elf(&exe, &[]).unwrap();
    let mut sandbox = RunningSandbox::launch_native(boot).unwrap();
    let kernel = sandbox.executor.kernel.upgrade().unwrap();
    let vfs = kernel.vfs().unwrap();
    let net = kernel.net().unwrap();
    let timeout = Duration::from_secs(5);
    {
        let thread = vfs.quiescence().register();
        let task = kernel.tasks().alive_tasks()[0];
        let files = kernel.task_fd_table(task).unwrap();
        let deadline = Instant::now() + timeout;
        let receiver = loop {
            if let Ok(fd) = files.get_and_pin(&thread, vfs.file_table(), 42) {
                break fd;
            }
            assert!(Instant::now() < deadline, "guest did not queue its rights");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(vfs.write(&thread, &files, 43, b"x").unwrap(), 1);
        let deadline = Instant::now() + timeout;
        while files.get_fd_flags(42).is_ok()
            || !kernel.tasks().waiters().is_in_interruptible_wait(task)
        {
            assert!(Instant::now() < deadline, "guest did not block on its pipe");
            std::thread::sleep(Duration::from_millis(1));
        }
        // An ordinary last unpin collects immediately. Leave the cycle for the stopped scan.
        assert_eq!(
            vfs.file_table()
                .unpin_external(&thread.pin(), receiver.handle()),
            FileDescDropAction::BecameGcCandidate
        );
        assert_eq!(net.unix_gc_counters().collections_run, 0);
    }
    let arch = if cfg!(target_arch = "aarch64") {
        HostArch::Arm64
    } else {
        HostArch::X86_64
    };
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let capture = sandbox
        .snapshot_live(&store, CaptureOptions::durable_full(JobId::new(1, 1), arch))
        .unwrap();
    let done = sandbox
        .recv_completion_timeout(timeout)
        .expect("guest did not report pipe EOF after the live snapshot");
    assert_eq!(done.result.unwrap(), TaskExit::GroupExited(0));
    assert_eq!(net.unix_gc_counters().endpoints_collected, 2);
    let root = capture
        .manifest
        .fs_roots
        .iter()
        .find(|r| r.fs_kind == "vfs_rvfs0001")
        .unwrap();
    let fs = VfsSnapshot::decode(&store.get_verified(&root.root_blob).unwrap()).unwrap();
    assert_eq!(fs.open_files.len(), 1);
    assert!(matches!(
        fs.open_files[0].target,
        OpenFileTarget::Pipe { .. }
    ));
}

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

fn cmd(script: &str, timeout_ms: u64) -> WardenExec {
    WardenExec {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: vec![],
        workdir: None,
        timeout_ms,
    }
}

fn assert_timeout(result: WardenExecResult) {
    assert!(
        matches!(result, WardenExecResult::Failed { code: -110, .. }),
        "{result:?}"
    );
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
        WardenExecResult::Exited {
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
        matches!(result, WardenExecResult::Exited { exit_code: 0, .. }),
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
        matches!(result, WardenExecResult::Failed { code: -125, .. }),
        "{result:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(3));
    let result = sandbox.exec(cmd("ps", 5000));
    let WardenExecResult::Exited {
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
        matches!(result, WardenExecResult::Failed { code: -125, .. }),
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
        let WardenExecResult::Exited {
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
        matches!(ready, WardenExecResult::Exited { exit_code: 0, .. }),
        "{ready:?}"
    );
    let before = read_progress();
    let start = Instant::now();
    assert_timeout(sandbox.exec(cmd("exec sleep 5", 350)));
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(read_progress() > before);
}
