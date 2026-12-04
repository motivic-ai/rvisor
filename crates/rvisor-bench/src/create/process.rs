//! Subprocess timing, binary discovery, temporary directories, and process-tree guards.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{ProcSample, STEP_TIMEOUT, ms};

pub(super) fn run_proc_samples<F: Fn() -> Command>(
    n: usize,
    warmup: usize,
    stderr_path: &Path,
    make: F,
) -> Result<Vec<ProcSample>, String> {
    let mut samples = Vec::with_capacity(n);
    for i in 0..warmup + n {
        let s = time_proc(make(), stderr_path)?;
        if i >= warmup {
            samples.push(s);
        }
    }
    Ok(samples)
}

fn time_proc(mut cmd: Command, stderr_path: &Path) -> Result<ProcSample, String> {
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(reader).read_line(&mut line);
        let _ = tx.send((line, Instant::now()));
    });
    let stderr = File::create(stderr_path).map_err(|e| e.to_string())?;
    cmd.stdin(Stdio::null()).stdout(writer).stderr(stderr);
    let start = Instant::now();
    let mut child = ChildGuard(Some(cmd.spawn().map_err(|e| format!("spawn: {e}"))?));
    drop(cmd);
    let deadline = start + STEP_TIMEOUT;
    let status = loop {
        if let Some(st) = child.inner().try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if Instant::now() >= deadline {
            return Err("process timed out".into());
        }
        thread::sleep(Duration::from_micros(50));
    };
    let exit_ms = ms(start.elapsed());
    child.0 = None;
    if !status.success() {
        let err = fs::read_to_string(stderr_path).unwrap_or_default();
        return Err(format!("exited with {status}: {}", err.trim()));
    }
    let (line, at) = rx
        .recv_timeout(STEP_TIMEOUT)
        .map_err(|_| "no stdout line".to_owned())?;
    if line.trim() != "hello" {
        return Err(format!("unexpected stdout {line:?}"));
    }
    Ok(ProcSample {
        first_output_ms: ms(at.duration_since(start)),
        exit_ms,
    })
}

pub(super) fn spawn_logged(
    cmd: &mut Command,
    stderr: &Path,
    stdout: Stdio,
) -> Result<ChildGuard, String> {
    let err = File::create(stderr).map_err(|e| e.to_string())?;
    let child = cmd
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("spawn {:?}: {e}", cmd.get_program()))?;
    Ok(ChildGuard(Some(child)))
}

pub(super) struct BinDir {
    pub(super) scheduler: PathBuf,
    pub(super) api: PathBuf,
    pub(super) worker: PathBuf,
    pub(super) warden: PathBuf,
}

impl BinDir {
    pub(super) fn resolve(explicit: Option<&Path>) -> Result<Self, String> {
        let dir = match explicit {
            Some(d) => d.to_path_buf(),
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .parent()
                .ok_or("current_exe has no parent")?
                .to_path_buf(),
        };
        let get = |name: &str| {
            let p = dir.join(name);
            if p.is_file() {
                Ok(p)
            } else {
                Err(format!(
                    "{} missing (run via `cargo xtask bench create`, which builds it)",
                    p.display()
                ))
            }
        };
        Ok(Self {
            scheduler: get("rvisor-infra-scheduler")?,
            api: get("rvisor-infra-api")?,
            worker: get("rvisor-worker")?,
            warden: get("rvisor-warden")?,
        })
    }
}

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(prefix: &str) -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Owns one spawned child; on drop SIGSTOPs it and every descendant found through
/// `/proc/<pid>/task/*/children` (never by name, each stopped before its children are
/// read, so nothing forks past the walk), then SIGKILLs them, checking start times
/// against pid reuse. A bench killed without unwinding (SIGTERM, SIGKILL) leaves the tree.
pub(super) struct ChildGuard(Option<Child>);

impl ChildGuard {
    pub(super) fn inner(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already reaped")
    }

    pub(super) fn check_alive(&mut self, label: &str) -> Result<(), String> {
        match self.0.as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => Err(format!("{label} exited with {status}")),
            _ => Ok(()),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        signal(child.id(), "-STOP");
        let descendants = frozen_descendants(child.id());
        let _ = child.kill();
        for (pid, start) in descendants.into_iter().rev() {
            if proc_starttime(pid) == Some(start) {
                signal(pid, "-KILL");
            }
        }
        let _ = child.wait();
    }
}

fn proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.get(text.rfind(')')? + 2..)?;
    after.split_whitespace().nth(19)?.parse().ok()
}

fn signal(pid: u32, sig: &str) {
    let _ = Command::new("kill")
        .args([sig, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn frozen_descendants(root: u32) -> Vec<(u32, u64)> {
    let me = std::process::id();
    let mut seen = BTreeSet::new();
    let mut queue = vec![root];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(text) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in text
                .split_whitespace()
                .filter_map(|t| t.parse::<u32>().ok())
            {
                if child > 1
                    && child != root
                    && child != me
                    && seen.insert(child)
                    && let Some(start) = proc_starttime(child)
                {
                    signal(child, "-STOP");
                    out.push((child, start));
                    queue.push(child);
                }
            }
        }
    }
    out
}
