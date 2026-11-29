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

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

/// The busybox fixture, or `None` (test skipped) when it has not been built.
/// Under CI (`CI` set) a missing fixture fails instead.
fn busybox() -> Option<Vec<u8>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let subdir = if cfg!(target_arch = "x86_64") {
        "x86_64-linux-musl"
    } else {
        "aarch64-linux-musl"
    };
    let bin = root.join("target/fixtures").join(subdir).join("busybox");
    match std::fs::read(&bin) {
        Ok(b) => Some(b),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!(
                "{} missing: CI must run `cargo xtask fixtures` first",
                bin.display()
            )
        }
        Err(_) => {
            eprintln!(
                "SKIPPED: {} not built; run `cargo xtask fixtures` to enable the M2 busybox acceptance",
                bin.display()
            );
            None
        }
    }
}

fn run_sh(elf: &[u8], backend: PlatformBackend, script: &str) -> (TaskExit, String, usize) {
    // The console sink is process-wide: one guest at a time.
    static CONSOLE: Mutex<()> = Mutex::new(());
    let _console = CONSOLE.lock().unwrap_or_else(|e| e.into_inner());
    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&out);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.lock().unwrap().extend_from_slice(b)
    })));
    let boot = ResolvedColdBoot {
        elf_bytes: elf.to_vec(),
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
#[ignore = "acceptance: the devex busybox fixture (Alpine 1.37) runs `sleep` as /bin/sleep, so ash needs `stat` on PATH (file syscalls, PR #281) and a warden VFS root with /bin (kernel-warden-vfs) to fork+exec it"]
fn busybox_sh_sleep_echo_ok() {
    let Some(elf) = busybox() else { return };
    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        let (exit, out, frames) = run_sh(&elf, backend, "sleep 1; echo ok");
        assert_eq!(exit, TaskExit::GroupExited(0), "{backend:?}");
        assert_eq!(out, "ok\n", "{backend:?}");
        assert_eq!(frames, 0, "{backend:?}");
    }
}

/// A subshell forks; the parent reaps it with `wait4` and reports its status.
#[test]
fn busybox_sh_subshell_fork_and_wait() {
    let Some(elf) = busybox() else { return };
    let (exit, out, frames) = run_sh(&elf, PlatformBackend::Auto, "(exit 3); echo $?; (echo sub)");
    assert_eq!(
        (exit, out.as_str(), frames),
        (TaskExit::GroupExited(0), "3\nsub\n", 0)
    );
}
