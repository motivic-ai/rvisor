#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! M2 first acceptance: static musl busybox runs `sh -c 'sleep 1; echo ok'`
//! through `rvisor-warden`, exits 0, prints `ok\n`, and leaves zero live frames.
//!
//! Busybox is the static musl fixture from `cargo xtask fixtures` (CI builds it
//! before the tests). Without it these tests skip loudly (fail under `CI`).

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

#[path = "common/busybox.rs"]
mod fixture;
use fixture::{RootDir, busybox};

fn run_sh(root: &RootDir, backend: PlatformBackend, script: &str) -> (TaskExit, String, usize) {
    let argv = ["/bin/sh", "-c", script];
    run(root, backend, &argv)
}

fn run(root: &RootDir, backend: PlatformBackend, argv: &[&str]) -> (TaskExit, String, usize) {
    // The console sink is process-wide: one guest at a time.
    static CONSOLE: Mutex<()> = Mutex::new(());
    let _console = CONSOLE.lock().unwrap_or_else(|e| e.into_inner());
    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&out);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.lock().unwrap().extend_from_slice(b)
    })));
    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: Vec::new(),
        argv: argv.iter().map(|a| a.as_bytes().to_vec()).collect(),
        envp: vec![b"PATH=/bin".to_vec(), b"HOME=/".to_vec()],
        execfn: argv[0].as_bytes().to_vec(),
        tty: false,
    };
    let fs = SandboxFsConfig::with_root(RootSource::HostDir(root.0.clone()));
    let mut sandbox = RunningSandbox::launch_with_fs(backend, boot, fs).expect("launch busybox");
    let done = sandbox
        .recv_completion_timeout(Duration::from_secs(60))
        .expect("busybox finished within 60 s");
    set_console_sink(None);
    let text = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    (
        done.result.expect("run loop ok"),
        text,
        done.live_frames_after_teardown,
    )
}

/// `sleep` is not an ash builtin: ash finds `/bin/sleep` on `PATH` in a root
/// populated from a host directory, forks and execs it.
#[test]
fn busybox_sh_sleep_echo_ok() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh", "sleep"]);
    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        let (exit, out, frames) = run_sh(&root, backend, "sleep 1; echo ok");
        assert_eq!(exit, TaskExit::GroupExited(0), "{backend:?}");
        assert_eq!(out, "ok\n", "{backend:?}");
        assert_eq!(frames, 0, "{backend:?}");
    }
}

/// A subshell forks; the parent reaps it with `wait4` and reports its status.
#[test]
fn busybox_sh_subshell_fork_and_wait() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh"]);
    let (exit, out, frames) = run_sh(
        &root,
        PlatformBackend::Auto,
        "(exit 3); echo $?; (echo sub)",
    );
    assert_eq!(
        (exit, out.as_str(), frames),
        (TaskExit::GroupExited(0), "3\nsub\n", 0)
    );
}

/// A child task whose page fault fails for a host reason (here the warden's
/// virtual-memory limit, `RLIMIT_AS`, failing `ExtentPool` backing `mmap` with
/// `ENOMEM`) ends the sandbox as a warden failure, with the error on stderr.
#[test]
fn child_task_host_fault_error_ends_sandbox_as_warden_failure() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &[]);
    // Cap glibc malloc arena virtual reservations (`MALLOC_ARENA_MAX=2`) so warden
    // startup stays well below the 768 MiB `RLIMIT_AS` ceiling regardless of host
    // CPU count, while the child's allocation loop deterministically trips `ENOMEM`
    // in `ExtentPool` backing allocation under growing slabs without multi-GiB growth.
    let out = std::process::Command::new("sh")
        .env("MALLOC_ARENA_MAX", "2")
        .args(["-c", "ulimit -v 786432 && exec timeout 120 \"$@\"", "sh"])
        .arg(env!("CARGO_BIN_EXE_rvisor-warden"))
        .arg("--run")
        .arg(root.0.join("bin/busybox"))
        .args(["--", "sh", "-c"])
        .arg("( echo child_started; x=aaaaaaaaaaaaaaaa; while :; do x=$x$x; done ); echo survived $?")
        .output()
        .expect("run rvisor-warden");
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(
        out.status.code(),
        Some(125),
        "stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("child_started"),
        "child task did not start before fault: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(stderr.contains("guest run loop error"), "stderr={stderr:?}");
    assert!(
        stderr.contains("unrecoverable fault error"),
        "stderr={stderr:?}"
    );
    assert!(!stdout.contains("survived"), "stdout={stdout:?}");
}

/// A `#!` script as init runs under its interpreter, as `execve` would run it:
/// `argv` becomes `interp [arg] script argv[1..]`.
#[test]
fn busybox_script_as_init_runs_under_its_interpreter() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh"]);
    let init = root.0.join("init.sh");
    std::fs::write(&init, "#!/bin/sh -e\necho \"$0 $*\"\nexit 4\n").unwrap();
    std::fs::set_permissions(&init, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (exit, out, frames) = run(&root, PlatformBackend::Auto, &["/init.sh", "a", "b"]);
    assert_eq!(
        (exit, out.as_str(), frames),
        (TaskExit::GroupExited(4), "/init.sh a b\n", 0)
    );
}

/// The supervisor must launch independent guest PIDs sharing the same filesystem.
#[test]
fn live_exec_preserves_guest_state_and_collects_separate_streams() {
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult};
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh", "sleep", "cat", "yes"]);
    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: Vec::new(),
        argv: vec![b"/bin/sleep".to_vec(), b"120".to_vec()],
        envp: vec![b"PATH=/bin".to_vec(), b"BASE=inherited".to_vec()],
        execfn: b"/bin/sleep".to_vec(),
        tty: false,
    };
    let mut sandbox = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot,
        SandboxFsConfig::with_root(RootSource::HostDir(root.0.clone())),
    )
    .unwrap();
    let request = |cmd: &str, timeout_ms| RuntimeExec {
        argv: vec!["sh".into(), "-c".into(), cmd.into()],
        env: vec![("KEY".into(), "space $ and ;".into())],
        workdir: Some("/bin".into()),
        timeout_ms,
    };
    let snapshotter = sandbox.live_snapshotter();
    let (ready, checking) = std::sync::mpsc::channel();
    let checkpoint = std::thread::spawn(move || {
        let store: Arc<dyn rvisor_blob::BlobStore> = Arc::new(rvisor_blob::MemoryStore::new());
        let arch = if cfg!(target_arch = "aarch64") {
            rvisor_protocol::HostArch::Arm64
        } else {
            rvisor_protocol::HostArch::X86_64
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        ready.send(()).unwrap();
        loop {
            let opts = rvisor_warden_snapshot::CaptureOptions::durable_full(
                rvisor_protocol::JobId::new(0, 1),
                arch,
            );
            if let Err(err) = snapshotter.snapshot_live(&store, opts)
                && err.to_string().contains("sandbox exec in progress")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "snapshot did not observe active exec"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    // If the first snapshot won the gate, retry the command until its guest is running.
    checking.recv_timeout(Duration::from_secs(5)).unwrap();
    while !checkpoint.is_finished() {
        match sandbox.exec(request("sleep 0.15", 5000)) {
            RuntimeExecResult::Failed { code: -16, .. } => std::thread::yield_now(),
            RuntimeExecResult::Exited { exit_code: 0, .. } => {}
            other => panic!("sleep failed: {other:?}"),
        }
    }
    checkpoint.join().unwrap();
    let first = sandbox.exec(request(
        r#"echo "$BASE:$KEY:$PWD" > /marker; echo out; echo err >&2; exit 23"#,
        5000,
    ));
    assert_eq!(
        first,
        RuntimeExecResult::Exited {
            exit_code: 23,
            stdout: b"out\n".to_vec(),
            stderr: b"err\n".to_vec()
        }
    );
    assert!(matches!(
        sandbox.exec(request("sleep 20", 20)),
        RuntimeExecResult::Failed { code: -110, .. }
    ));
    assert!(matches!(
        sandbox.exec(request("yes Y", 5000)),
        RuntimeExecResult::Failed { code: -7, .. }
    ));
    let background = sandbox.exec(request("(sleep 0.05; echo late) & exit 4", 5000));
    assert_eq!(
        background,
        RuntimeExecResult::Exited {
            exit_code: 4,
            stdout: b"late\n".to_vec(),
            stderr: vec![],
        }
    );
    assert!(matches!(
        sandbox.exec(request("(sleep 0.3; echo leaked > /orphan) & exit 0", 60)),
        RuntimeExecResult::Failed { code: -110, .. }
    ));
    let second = sandbox.exec(request("sleep 0.4; test ! -e /orphan && cat /marker", 5000));
    assert_eq!(
        second,
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout: b"inherited:space $ and ;:/bin\n".to_vec(),
            stderr: vec![]
        }
    );
    sandbox.send_sigkill().unwrap();
    let end = sandbox
        .recv_completion_timeout(Duration::from_secs(10))
        .unwrap();
    assert_eq!(end.live_frames_after_teardown, 0);
}

#[test]
fn timed_out_exec_kills_guest_and_unblocks_immediate_snapshot() {
    use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
    use rvisor_protocol::{RuntimeExec, RuntimeExecResult};
    use rvisor_warden::image::resolve_image_boot;

    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh", "sleep", "ps"]);
    let store: Arc<dyn rvisor_blob::BlobStore> = Arc::new(rvisor_blob::MemoryStore::new());
    let ingested = ingest_dir(
        store.as_ref(),
        &root.0,
        ImageConfig {
            working_dir: "/".into(),
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .unwrap();
    let boot = resolve_image_boot(
        &store,
        &ingested.image_id,
        vec!["/bin/sleep".into(), "120".into()],
        &["PATH=/bin".into()],
    )
    .unwrap();
    let mut sandbox = RunningSandbox::launch_native(boot).unwrap();
    let started = std::time::Instant::now();
    let timed_out = sandbox.exec(RuntimeExec {
        argv: vec!["/bin/sleep".into(), "30".into()],
        env: vec![],
        workdir: None,
        timeout_ms: 300,
    });
    assert!(
        matches!(timed_out, RuntimeExecResult::Failed { code: -110, .. }),
        "expected timeout failure, got {timed_out:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "timeout took {:?}",
        started.elapsed()
    );

    // Snapshot immediately after the timed-out exec returns: both teardown_gate and
    // supervised command tracking must already be released.
    let arch = if cfg!(target_arch = "aarch64") {
        rvisor_protocol::HostArch::Arm64
    } else {
        rvisor_protocol::HostArch::X86_64
    };
    let opts = rvisor_warden_snapshot::CaptureOptions::durable_full(
        rvisor_protocol::JobId::new(0, 1),
        arch,
    );
    sandbox
        .live_snapshotter()
        .snapshot_live(&store, opts)
        .expect("snapshot immediately after timed-out exec must succeed");

    let check = sandbox.exec(RuntimeExec {
        argv: vec!["sh".into(), "-c".into(), "ps".into()],
        env: vec![],
        workdir: None,
        timeout_ms: 5000,
    });
    match check {
        RuntimeExecResult::Exited {
            exit_code: 0,
            stdout,
            ..
        } => {
            let text = String::from_utf8_lossy(&stdout);
            assert!(
                !text.contains("sleep 30"),
                "timed-out guest process still listed in ps:\n{text}"
            );
        }
        other => panic!("follow-up exec failed: {other:?}"),
    }

    sandbox.send_sigkill().unwrap();
    let end = sandbox
        .recv_completion_timeout(Duration::from_secs(10))
        .unwrap();
    assert_eq!(end.live_frames_after_teardown, 0);
}
