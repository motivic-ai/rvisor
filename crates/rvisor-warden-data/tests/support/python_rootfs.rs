//! Shared staged Ubuntu Python 3 rootfs builder and bounded subprocess helpers for
//! `rvisor-warden-data` real-warden E2E tests and 3-column Python SDK benchmarks.

#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Skip heavy stdlib subtrees not needed by the Python SDK to keep rootfs staging fast & small.
const SKIP_STDLIB_DIRS: &[&str] = &[
    "test",
    "tests",
    "__pycache__",
    "idlelib",
    "tkinter",
    "ensurepip",
    "pydoc_data",
    "turtledemo",
    "lib2to3",
];

/// Unique per-test temporary directory keyed by PID + atomic counter, removed on `Drop`.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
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

/// RAII child process guard that kills and reaps on `Drop` so panics never leak children.
pub struct ChildGuard(pub Option<Child>);

impl ChildGuard {
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().ok_or("child already reaped")?;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                self.0 = None;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out after {timeout:?}"));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let _ = pipe.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    rx
}

/// Run `cmd` to completion with a bounded timeout, returning `(ExitStatus, stdout, stderr)`.
pub fn run_bounded_status(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<(ExitStatus, String, String), String> {
    run_bounded_status_with(cmd, timeout, || {})
}

/// Run `cmd` to completion with a bounded timeout, running `on_timeout` before killing the child.
pub fn run_bounded_status_with(
    cmd: &mut Command,
    timeout: Duration,
    on_timeout: impl FnOnce(),
) -> Result<(ExitStatus, String, String), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;
    let out = drain(child.stdout.take().expect("piped stdout"));
    let err = drain(child.stderr.take().expect("piped stderr"));
    let mut guard = ChildGuard(Some(child));
    let status = guard.wait_timeout(timeout);
    if status.is_err() {
        on_timeout();
    }
    drop(guard);
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let collect = |rx: mpsc::Receiver<String>| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| "<pipe still held open by a leftover process>".into())
    };
    let stdout = collect(out);
    let stderr = collect(err);
    match status {
        Ok(s) => Ok((s, stdout, stderr)),
        Err(e) => Err(format!("{e}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
    }
}

/// Run `cmd` to completion with a bounded timeout, returning stdout on exit 0.
pub fn run_bounded(cmd: &mut Command, timeout: Duration) -> Result<String, String> {
    run_bounded_with(cmd, timeout, || {})
}

/// Run `cmd` to completion with a bounded timeout and cleanup hook, returning stdout on exit 0.
pub fn run_bounded_with(
    cmd: &mut Command,
    timeout: Duration,
    on_timeout: impl FnOnce(),
) -> Result<String, String> {
    let (status, stdout, stderr) = run_bounded_status_with(cmd, timeout, on_timeout)?;
    if status.success() {
        Ok(stdout)
    } else {
        Err(format!("{status}\nstdout:\n{stdout}\nstderr:\n{stderr}"))
    }
}

/// Locate the repository workspace root from `CARGO_MANIFEST_DIR`.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/rvisor-warden-data has workspace root two levels up")
        .to_path_buf()
}

/// Whether `RVISOR_REQUIRE_REAL_WARDEN` requires the real `rvisor-warden` binary to be present.
pub fn require_real_warden() -> bool {
    matches!(
        std::env::var("RVISOR_REQUIRE_REAL_WARDEN").ok().as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// Locate `rvisor-warden` in the same Cargo target profile directory as the current test/bench
/// executable, or via `CARGO_TARGET_DIR` / `RVISOR_WARDEN_BIN`.
///
/// Returns `None` if absent unless `RVISOR_REQUIRE_REAL_WARDEN=1`, in which case it panics.
pub fn find_warden_bin() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("RVISOR_WARDEN_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
        if require_real_warden() {
            panic!(
                "RVISOR_WARDEN_BIN={} does not exist (RVISOR_REQUIRE_REAL_WARDEN=1)",
                p.display()
            );
        }
        return None;
    }

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        // Test/bench binaries live under `<target>/<profile>/deps/<bin>` (or `<target>/<profile>/<bin>`).
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("rvisor-warden"));
            if parent.file_name().and_then(|n| n.to_str()) == Some("deps")
                && let Some(profile_dir) = parent.parent()
            {
                candidates.push(profile_dir.join("rvisor-warden"));
            }
        }
    }

    let primary_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let fallback_profile = if cfg!(debug_assertions) {
        "release"
    } else {
        "debug"
    };

    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let td = PathBuf::from(target_dir);
        candidates.push(td.join(primary_profile).join("rvisor-warden"));
        candidates.push(td.join(fallback_profile).join("rvisor-warden"));
    }

    let ws_target = workspace_root().join("target");
    candidates.push(ws_target.join(primary_profile).join("rvisor-warden"));
    candidates.push(ws_target.join(fallback_profile).join("rvisor-warden"));

    for c in &candidates {
        if c.is_file() {
            return Some(c.clone());
        }
    }

    if require_real_warden() {
        panic!(
            "rvisor-warden binary not found (RVISOR_REQUIRE_REAL_WARDEN=1); run `cargo build -p rvisor-warden` first. Checked: {:?}",
            candidates
        );
    }
    None
}

/// Minimal staged Ubuntu Python 3 rootfs (~30-35 MiB) containing stock `/usr/bin/python3`,
/// its stdlib, all `ldd`-resolved shared libraries, and the repository's `rvisor` Python SDK
/// under `/app/rvisor`.
pub struct StagedPythonRootfs {
    _temp: TempDir,
    root: PathBuf,
    py_version: String,
}

impl StagedPythonRootfs {
    /// Stage a minimal Ubuntu Python 3 rootfs inside a fresh temporary directory.
    pub fn build(prefix: &str) -> Result<Self, String> {
        let host_python = Path::new("/usr/bin/python3");
        if !host_python.is_file() {
            return Err("/usr/bin/python3 not found on host".into());
        }

        let py_version = run_bounded(
            Command::new(host_python).args([
                "-c",
                "import sys; print(f'python{sys.version_info.major}.{sys.version_info.minor}')",
            ]),
            PROBE_TIMEOUT,
        )?
        .trim()
        .to_string();
        if !py_version.starts_with("python3.") {
            return Err(format!("unexpected python3 version dir: {py_version:?}"));
        }

        let host_stdlib = PathBuf::from("/usr/lib").join(&py_version);
        if !host_stdlib.is_dir() {
            return Err(format!(
                "host python stdlib directory not found: {}",
                host_stdlib.display()
            ));
        }

        let sdk_src = workspace_root().join("python/src/rvisor");
        if !sdk_src.is_dir() {
            return Err(format!(
                "rvisor Python SDK directory not found: {}",
                sdk_src.display()
            ));
        }

        let temp = TempDir::new(prefix);
        let root = temp.0.clone();

        // Base directories expected by Python and rvisor.
        for rel in ["usr/bin", "usr/lib", "app", "tmp", "run/rvisor"] {
            fs::create_dir_all(root.join(rel))
                .map_err(|e| format!("create_dir_all({rel}): {e}"))?;
        }

        // Copy /usr/bin/python3 (resolving symlinks so the guest executes the real ELF).
        copy_file_to_root(host_python, &root, host_python)?;

        // Copy /usr/lib/<pyver>/ recursively, skipping bulky unused stdlib directories.
        let dst_stdlib = root.join("usr/lib").join(&py_version);
        copy_dir_filtered(&host_stdlib, &dst_stdlib, SKIP_STDLIB_DIRS)?;

        // Resolve shared library dependencies for /usr/bin/python3 and _ssl/_hashlib extensions.
        let mut ldd_targets = vec![host_python.to_path_buf()];
        let dynload = host_stdlib.join("lib-dynload");
        if dynload.is_dir()
            && let Ok(entries) = fs::read_dir(&dynload)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if (name_str.starts_with("_ssl") || name_str.starts_with("_hashlib"))
                    && name_str.ends_with(".so")
                {
                    ldd_targets.push(entry.path());
                }
            }
        }

        let mut libs = BTreeSet::new();
        for target in &ldd_targets {
            collect_ldd_paths(target, &mut libs)?;
        }
        for lib in &libs {
            copy_file_to_root(lib, &root, lib)?;
        }

        // Copy <workspace_root>/python/src/rvisor -> <root>/app/rvisor.
        copy_dir_filtered(&sdk_src, &root.join("app/rvisor"), &["__pycache__"])?;

        Ok(Self {
            _temp: temp,
            root,
            py_version,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn py_version(&self) -> &str {
        &self.py_version
    }

    /// Write a Python script under `<root>/app/<filename>` and return its host path.
    pub fn write_app_script(&self, filename: &str, content: &str) -> Result<PathBuf, String> {
        let path = self.root.join("app").join(filename);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
        }
        fs::write(&path, content).map_err(|e| format!("write {}: {e}", path.display()))?;
        Ok(path)
    }
}

fn copy_file_to_root(src: &Path, root: &Path, guest_abs: &Path) -> Result<(), String> {
    let rel = guest_abs
        .strip_prefix("/")
        .map_err(|_| format!("expected absolute guest path, got {}", guest_abs.display()))?;
    let dst = root.join(rel);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all({}): {e}", parent.display()))?;
    }
    fs::copy(src, &dst).map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
    Ok(())
}

fn copy_dir_filtered(src: &Path, dst: &Path, skip_dirs: &[&str]) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create_dir_all({}): {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read_dir({}): {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry({}): {e}", src.display()))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path();
        let dst_path = dst.join(&name);

        let Ok(meta) = fs::metadata(&src_path) else {
            // Skip broken symlinks cleanly.
            continue;
        };
        if meta.is_dir() {
            if skip_dirs.contains(&name_str.as_ref()) {
                continue;
            }
            copy_dir_filtered(&src_path, &dst_path, skip_dirs)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!("copy {} -> {}: {e}", src_path.display(), dst_path.display())
            })?;
        }
    }
    Ok(())
}

fn collect_ldd_paths(binary: &Path, out: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let stdout = run_bounded(Command::new("ldd").arg(binary), PROBE_TIMEOUT)
        .map_err(|e| format!("ldd {}: {e}", binary.display()))?;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((_, rhs)) = trimmed.split_once("=>") {
            let path_tok = rhs.split_whitespace().next().unwrap_or("");
            if path_tok.starts_with('/') {
                out.insert(PathBuf::from(path_tok));
            }
        } else if let Some(first) = trimmed.split_whitespace().next()
            && first.starts_with('/')
            && !first.ends_with(':')
        {
            out.insert(PathBuf::from(first));
        }
    }
    Ok(())
}
