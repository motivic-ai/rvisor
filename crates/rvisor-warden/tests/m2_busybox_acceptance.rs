#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! M2 first acceptance: static musl busybox runs `sh -c 'sleep 1; echo ok'`
//! through `rvisor-warden`, exits 0, prints `ok\n`, and leaves zero live frames.
//!
//! Busybox is built from pinned source by `cargo xtask busybox`
//! (`fixtures/busybox/build.sh`); this test runs that script when the binary is
//! missing.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

fn busybox() -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let subdir = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-musl"
    } else {
        "aarch64-linux-musl"
    };
    let bin = root.join("target/fixtures").join(subdir).join("busybox");
    if !bin.is_file() {
        let status = std::process::Command::new("bash")
            .arg(root.join("fixtures/busybox/build.sh"))
            .arg(root.join("target/fixtures/src"))
            .arg(&bin)
            .status()
            .expect("run fixtures/busybox/build.sh (or `cargo xtask busybox`)");
        assert!(status.success(), "busybox build failed: {status}");
    }
    std::fs::read(&bin).expect("read busybox")
}

fn run_sh(backend: PlatformBackend, script: &str) -> (TaskExit, String, usize) {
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
        elf_bytes: busybox(),
        argv: vec![
            b"/bin/sh".to_vec(),
            b"-c".to_vec(),
            script.as_bytes().to_vec(),
        ],
        envp: vec![b"PATH=/bin".to_vec(), b"HOME=/".to_vec()],
        execfn: b"/bin/sh".to_vec(),
    };
    let mut sandbox = RunningSandbox::launch_on_backend(backend, boot).expect("launch busybox");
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

#[test]
fn busybox_sh_sleep_echo_ok() {
    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        let (exit, out, frames) = run_sh(backend, "sleep 1; echo ok");
        assert_eq!(exit, TaskExit::GroupExited(0), "{backend:?}");
        assert_eq!(out, "ok\n", "{backend:?}");
        assert_eq!(frames, 0, "{backend:?}");
    }
}

/// A subshell forks; the parent reaps it with `wait4` and reports its status.
#[test]
fn busybox_sh_subshell_fork_and_wait() {
    let (exit, out, frames) = run_sh(PlatformBackend::Auto, "(exit 3); echo $?; (echo sub)");
    assert_eq!(
        (exit, out.as_str(), frames),
        (TaskExit::GroupExited(0), "3\nsub\n", 0)
    );
}
