#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end warden test for Issue #2544: ptrace tracee-side signal
//! substitution on `PTRACE_CONT` and `PTRACE_DETACH`.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-ptrace-sub-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ptrace_sub_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let dir = TempDir::new();
        let out = dir.0.join("ptrace_sub");
        let src =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/guests/ptrace_signal_sub.rs");
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        };
        let status = Command::new("rustc")
            .args(["--edition=2024", "--target", target])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .expect("spawn rustc for ptrace_signal_sub guest");
        assert!(status.success(), "rustc failed with {status}");
        std::fs::read(&out).unwrap()
    })
}

#[test]
fn ptrace_signal_substitution_matches_linux() {
    let dir = TempDir::new();
    let bin_dir = dir.0.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let guest_path = bin_dir.join("ptrace_sub");
    std::fs::write(&guest_path, ptrace_sub_elf()).unwrap();
    std::fs::set_permissions(&guest_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let console = Arc::new(Mutex::new(Vec::<u8>::new()));
    let console_writer = Arc::clone(&console);
    set_console_sink(Some(Arc::new(move |bytes| {
        console_writer.lock().unwrap().extend_from_slice(bytes);
    })));

    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: Vec::new(),
        argv: vec![b"/bin/ptrace_sub".to_vec()],
        envp: Vec::new(),
        execfn: b"/bin/ptrace_sub".to_vec(),
        tty: false,
    };

    let mut sandbox = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot,
        SandboxFsConfig::with_root(RootSource::HostDir(dir.0.clone())),
    )
    .expect("launch ptrace_sub guest");

    let done = sandbox
        .recv_completion_timeout(Duration::from_secs(30))
        .expect("ptrace_sub guest timed out");
    set_console_sink(None);

    let out = String::from_utf8_lossy(&console.lock().unwrap()).into_owned();
    let exit = done.result.expect("run loop ok");
    assert_eq!(
        exit,
        TaskExit::GroupExited(0),
        "ptrace_sub guest failed with {exit:?}; console:\n{out}"
    );
    assert_eq!(
        done.live_frames_after_teardown, 0,
        "expected zero leaked frames after teardown"
    );
    assert!(
        out.contains("ALL PTRACE SIGNAL SUBSTITUTION CHECKS PASSED"),
        "missing pass sentinel in console:\n{out}"
    );
}
