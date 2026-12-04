#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Integration test for Issue #1935 Option 2 (growing `ExtentPool` slabs):
//! verifies that a guest sandbox touching 32 MiB of anonymous memory allocates
//! logarithmically few backing regions (`live_regions <= 6`, vs >= 16 at fixed
//! 2 MiB slabs) and tears down cleanly with `live_frames_after_teardown == 0`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_sys::TaskExit;
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-slab-growth-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TOUCH_32M_GUEST_SRC: &str = r#"
use std::io::Write;

fn main() {
    const BYTES: usize = 32 * 1024 * 1024;
    let mut buf = vec![0u8; BYTES];
    let mut sum: u64 = 0;
    let mut i = 0;
    while i < BYTES {
        buf[i] = (i >> 12) as u8;
        sum = sum.wrapping_add(buf[i] as u64);
        i += 4096;
    }
    let _ = writeln!(std::io::stdout(), "ready sum={sum}");
    let _ = std::io::stdout().flush();
    // Stay alive until the test samples pool_stats() and terminates us.
    std::thread::sleep(std::time::Duration::from_secs(60));
    std::hint::black_box(&buf);
}
"#;

fn build_touch_32m_guest(dir: &TempDir) -> Vec<u8> {
    let (target, linker) = if cfg!(target_arch = "x86_64") {
        ("x86_64-unknown-linux-musl", "rust-lld")
    } else {
        ("aarch64-unknown-linux-musl", "rust-lld")
    };
    let src = dir.0.join("touch_32m.rs");
    let out = dir.0.join("touch_32m");
    std::fs::write(&src, TOUCH_32M_GUEST_SRC).unwrap();
    let status = std::process::Command::new("rustc")
        .args([
            "--edition=2024",
            "--target",
            target,
            "-C",
            &format!("linker={linker}"),
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("rustc musl static guest build");
    assert!(
        status.success(),
        "building touch_32m guest failed: {status}"
    );
    std::fs::read(&out).unwrap()
}

struct Console(
    Arc<Mutex<Vec<u8>>>,
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
);

impl Console {
    fn capture() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |b: &[u8]| {
            sink.lock().unwrap().extend_from_slice(b)
        })));
        Self(buf, lock)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

#[test]
fn sandbox_32mib_anon_uses_logarithmic_backing_regions_and_tears_down_cleanly() {
    let dir = TempDir::new();
    let elf = build_touch_32m_guest(&dir);
    let console = Console::capture();

    let boot = ResolvedColdBoot {
        rootfs: None,
        elf_bytes: elf,
        argv: vec![b"/bin/touch_32m".to_vec()],
        envp: Vec::new(),
        execfn: b"/bin/touch_32m".to_vec(),
        tty: false,
    };

    let mut sandbox = RunningSandbox::launch_on_backend(PlatformBackend::Auto, boot)
        .expect("launch touch_32m sandbox");

    let deadline = Instant::now() + Duration::from_secs(30);
    while !console.text().contains("ready sum=") {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for guest ready marker; console={:?}",
            console.text()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let stats = sandbox
        .pool_stats()
        .expect("ExtentPool must be live while guest is running");

    // 32 MiB = 8,192 x 4 KiB pages.
    assert!(
        stats.live_frames >= 8_192,
        "expected >= 8192 live frames for 32 MiB guest, got {stats:?}"
    );
    // Logarithmic slab progression (2 + 2 + 4 + 8 + 16 = 32 MiB -> 5 slabs, plus at most 1
    // for binary/stack overhead) must stay <= 6 backing regions (vs >= 16 at fixed 2 MiB).
    assert!(
        stats.live_regions <= 6,
        "expected <= 6 live backing regions for 32 MiB guest with growing slabs, got {stats:?}"
    );

    sandbox.send_sigkill().expect("send SIGKILL");
    let completion = sandbox
        .recv_completion_timeout(Duration::from_secs(30))
        .expect("guest completion after SIGKILL");
    assert_eq!(
        completion.result,
        Ok(TaskExit::Signaled {
            signo: SIGKILL,
            core_dump: false,
        })
    );
    assert_eq!(
        completion.live_frames_after_teardown, 0,
        "expected zero leaked frames after teardown, got {completion:?}"
    );
}
