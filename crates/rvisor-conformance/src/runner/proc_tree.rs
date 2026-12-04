use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Unique temporary directory deleted on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Result<Self, String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir {}: {e}", dir.display()))?;
        Ok(Self { path: dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII child-process guard that kills and reaps the tracked child (and any
/// descendants recorded in `/proc/<pid>/task/*/children`) on drop or timeout.
pub(crate) struct ChildGuard {
    pub(super) child: Option<Child>,
}

impl ChildGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn wait_until(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<std::process::ExitStatus>, String> {
        loop {
            let Some(child) = self.child.as_mut() else {
                return Ok(None);
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    return Ok(Some(status));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("wait error: {e}")),
            }
        }
    }

    pub(super) fn wait_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<std::process::ExitStatus>, String> {
        let status = self.wait_until(Instant::now() + timeout)?;
        if status.is_none() {
            self.terminate_tree();
        }
        Ok(status)
    }

    /// On timeout, kill only the descendants and give the root `grace` to exit on
    /// its own (so a tracer root such as `strace -c` flushes its summary).
    /// Returns `true` if the timeout was hit.
    pub(crate) fn wait_descendants_first(
        &mut self,
        timeout: Duration,
        grace: Duration,
    ) -> Result<bool, String> {
        if self.wait_until(Instant::now() + timeout)?.is_some() {
            return Ok(false);
        }
        if let Some(child) = &self.child {
            for (pid, starttime) in collect_descendant_pids(child.id()).into_iter().rev() {
                kill_pid_sigkill_verified(pid, starttime);
            }
        }
        if self.wait_until(Instant::now() + grace)?.is_none() {
            self.terminate_tree();
        }
        Ok(true)
    }

    fn terminate_tree(&mut self) {
        if let Some(mut child) = self.child.take() {
            let root_pid = child.id();
            let descendants = collect_descendant_pids(root_pid);
            let _ = child.kill();
            // Terminate descendants leaves-first after verifying PID identity (`starttime`).
            for (pid, starttime) in descendants.into_iter().rev() {
                kill_pid_sigkill_verified(pid, starttime);
            }
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate_tree();
    }
}

/// Read field 22 (`starttime` in clock ticks) from `/proc/<pid>/stat` to guard against PID reuse.
fn read_proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = text.rfind(')')?;
    let after = text.get(rparen + 2..)?;
    // Fields after `(comm) ` start at field 3 (`state`); field 22 (`starttime`) is index 19.
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Recursively collect descendant `(pid, starttime)` pairs strictly from
/// `/proc/<pid>/task/*/children` of a tracked child PID (never by process name).
fn collect_descendant_pids(root_pid: u32) -> Vec<(u32, u64)> {
    let self_pid = std::process::id();
    let mut visited = BTreeSet::new();
    let mut queue = vec![root_pid];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
        let Ok(entries) = fs::read_dir(&task_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let children_file = entry.path().join("children");
            let Ok(text) = fs::read_to_string(&children_file) else {
                continue;
            };
            for tok in text.split_whitespace() {
                if let Ok(child_pid) = tok.parse::<u32>()
                    && child_pid > 1
                    && child_pid != root_pid
                    && child_pid != self_pid
                    && visited.insert(child_pid)
                    && let Some(starttime) = read_proc_starttime(child_pid)
                {
                    out.push((child_pid, starttime));
                    queue.push(child_pid);
                }
            }
        }
    }
    out
}

fn kill_pid_sigkill_verified(pid: u32, expected_starttime: u64) {
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    if read_proc_starttime(pid) != Some(expected_starttime) {
        return;
    }
    #[cfg(unix)]
    {
        if let Some(raw_pid) = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(raw_pid, rustix::process::Signal::KILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}
