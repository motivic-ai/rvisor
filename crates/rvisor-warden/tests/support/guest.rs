//! Shared by `tests/vdso_{arm64,x86_64}.rs` and `benches/vdso_clock.rs`: musl fixture
//! loading and guest console capture for in-process `RunningSandbox` runs.

#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::set_console_sink;

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

#[cfg(target_arch = "aarch64")]
const FIXTURE: (&str, &str, &str) = (
    "RVISOR_FIXTURES_DIR",
    "aarch64-linux-musl",
    "aarch64-unknown-linux-musl",
);
#[cfg(target_arch = "x86_64")]
const FIXTURE: (&str, &str, &str) = (
    "RVISOR_X86_64_FIXTURES_DIR",
    "x86_64-linux-musl",
    "x86_64-unknown-linux-musl",
);

/// Bytes of the host-arch `vdso-clock` musl fixture: the fixtures-dir env var, else a
/// fresh `target/fixtures` build, else compiled on demand.
pub fn vdso_clock_elf() -> Vec<u8> {
    let name = "vdso-clock";
    let (env_var, subdir, triple) = FIXTURE;
    if let Some(dir) = std::env::var_os(env_var) {
        let p = PathBuf::from(dir).join(name);
        if p.is_file() {
            return fs::read(&p).expect("read fixture");
        }
    }
    let root = workspace_root();
    let src = root.join("fixtures/vdso_clock.rs");
    let built = root.join("target/fixtures").join(subdir).join(name);
    let fresh = match (
        fs::metadata(&built).and_then(|m| m.modified()),
        fs::metadata(&src).and_then(|m| m.modified()),
    ) {
        (Ok(bin), Ok(src)) => bin >= src,
        _ => false,
    };
    if fresh {
        return fs::read(&built).expect("read fixture");
    }
    let dir = TempDir::new("rvisor-vdso-fixture");
    let out = dir.0.join(name);
    let status = Command::new("rustc")
        .args([
            "--edition=2024",
            "--target",
            triple,
            "-C",
            "linker=rust-lld",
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
        .expect("invoke rustc for vdso-clock fixture (or run `cargo xtask fixtures`)");
    assert!(
        status.success(),
        "building vdso-clock fixture failed: {status}"
    );
    fs::read(&out).expect("read compiled fixture")
}

pub fn boot(elf: &[u8], args: &[&str]) -> ResolvedColdBoot {
    let mut argv = vec![b"/vdso-clock".to_vec()];
    argv.extend(args.iter().map(|a| a.as_bytes().to_vec()));
    ResolvedColdBoot {
        elf_bytes: elf.to_vec(),
        argv,
        envp: Vec::new(),
        execfn: b"/vdso-clock".to_vec(),
        rootfs: None,
        tty: false,
    }
}

pub struct Console {
    buf: Mutex<Vec<u8>>,
    cv: Condvar,
}

impl Console {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }

    pub fn clear(&self) {
        self.buf.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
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
}

/// Captures the process-wide guest console and serializes its users; restores the
/// default sink on drop.
pub struct ConsoleGuard {
    pub console: Arc<Console>,
    _lock: MutexGuard<'static, ()>,
}

impl ConsoleGuard {
    pub fn install() -> Self {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let lock = LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let console = Arc::new(Console {
            buf: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        });
        let sink = Arc::clone(&console);
        set_console_sink(Some(Arc::new(move |bytes: &[u8]| {
            sink.buf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(bytes);
            sink.cv.notify_all();
        })));
        Self {
            console,
            _lock: lock,
        }
    }
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

/// Value of `key=<u64>` in `line`.
pub fn field(line: &str, key: &str) -> u64 {
    line.split_whitespace()
        .find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no `{key}=` in {line:?}"))
}
