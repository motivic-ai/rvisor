#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Integration tests for `#2903` graceful `on_exit(reason)` signal plumbing:
//! 1. Publishing a termination notice with `reason = Some("quota_exhausted")` updates
//!    `/run/rvisor/maintenance` (`terminate terminate <rem_ms> quota_exhausted`), bumps
//!    `/run/rvisor/events` (`maintenance`), and dispatches any signal registered on
//!    `/run/rvisor/signal` for `maintenance`.
//! 2. Publishing the notice before `SIGTERM` guarantees zero race for guests that
//!    read `/run/rvisor/maintenance` inside a `SIGTERM` handler.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

#[path = "common/busybox.rs"]
mod fixture;
use fixture::{RootDir, busybox};

struct ConsoleBuf {
    bytes: Mutex<Vec<u8>>,
    cv: Condvar,
}

impl ConsoleBuf {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            bytes: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        })
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if String::from_utf8_lossy(&g).contains(needle) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

struct ConsoleGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn launch_busybox_sh(
    root: &RootDir,
    script: &str,
) -> (RunningSandbox, Arc<ConsoleBuf>, ConsoleGuard) {
    static CONSOLE_LOCK: Mutex<()> = Mutex::new(());
    let lock = CONSOLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let buf = ConsoleBuf::new();
    let sink = Arc::clone(&buf);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(b);
        sink.cv.notify_all();
    })));
    let guard = ConsoleGuard { _lock: lock };
    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: Vec::new(),
        argv: vec![
            b"/bin/sh".to_vec(),
            b"-c".to_vec(),
            script.as_bytes().to_vec(),
        ],
        envp: vec![b"PATH=/bin".to_vec(), b"HOME=/".to_vec()],
        execfn: b"/bin/sh".to_vec(),
        tty: false,
    };
    let fs = SandboxFsConfig::with_root(RootSource::HostDir(root.0.clone()));
    let sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch busybox");
    (sandbox, buf, guard)
}

#[test]
fn termination_notice_dispatches_registered_signal_with_quota_exhausted_reason() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh", "cat", "sleep", "tr", "printf"]);
    let script = "\
trap 'echo NOTICE:$(cat /run/rvisor/maintenance); echo EVENTS:$(cat /run/rvisor/events | tr \"\\n\" \" \"); exit 42' USR1
printf 'maintenance SIGUSR1\\n' > /run/rvisor/signal
echo READY
sleep 30 &
wait $!
exit 1
";
    let (mut sandbox, console, _guard) = launch_busybox_sh(&root, script);
    assert!(
        console.wait_for("READY\n", Duration::from_secs(10)),
        "guest did not become ready; output={:?}",
        console.text()
    );

    let count = sandbox
        .publish_termination_notice(Some("quota_exhausted"), 5_000)
        .expect("publish termination notice");
    assert_eq!(count, 1);

    let done = sandbox
        .recv_completion_timeout(Duration::from_secs(15))
        .expect("guest exited gracefully");

    let out = console.text();
    assert_eq!(
        done.result.expect("run loop ok"),
        TaskExit::GroupExited(42),
        "unexpected exit; output={out:?}"
    );
    assert!(
        out.contains("NOTICE:terminate terminate ") && out.contains(" quota_exhausted"),
        "expected terminate notice with quota_exhausted reason, got: {out:?}"
    );
    assert!(
        out.contains("maintenance 1"),
        "expected maintenance counter bumped to 1, got: {out:?}"
    );
    assert_eq!(done.live_frames_after_teardown, 0);
}

#[test]
fn termination_notice_visible_before_sigterm_handler_runs() {
    let Some(elf) = busybox() else { return };
    let root = RootDir::with_busybox(&elf, &["sh", "cat", "sleep"]);
    let script = "\
trap 'echo TERM_NOTICE:$(cat /run/rvisor/maintenance); exit 0' TERM
echo READY
sleep 30 &
wait $!
exit 1
";
    let (mut sandbox, console, _guard) = launch_busybox_sh(&root, script);
    assert!(
        console.wait_for("READY\n", Duration::from_secs(10)),
        "guest did not become ready; output={:?}",
        console.text()
    );

    sandbox
        .publish_termination_notice(Some("quota_exhausted"), 5_000)
        .expect("publish termination notice");
    sandbox.send_sigterm().expect("send SIGTERM");

    let done = sandbox
        .recv_completion_timeout(Duration::from_secs(15))
        .expect("guest handled SIGTERM cleanly");

    let out = console.text();
    assert_eq!(
        done.result.expect("run loop ok"),
        TaskExit::GroupExited(0),
        "unexpected exit; output={out:?}"
    );
    assert!(
        out.contains("TERM_NOTICE:terminate terminate ") && out.contains(" quota_exhausted"),
        "expected SIGTERM handler to observe quota_exhausted notice, got: {out:?}"
    );
    assert_eq!(done.live_frames_after_teardown, 0);
}
