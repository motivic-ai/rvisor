use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::EnabledControllers;

pub(super) fn probe_writable_subdir(root: &Path) -> io::Result<()> {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_dir = root.join(format!(".rvisor-probe-{}-{seq}", std::process::id()));
    fs::create_dir(&probe_dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "cgroup root `{}` is not writable (probe mkdir failed): {err}",
                root.display()
            ),
        )
    })?;
    let _ = fs::remove_dir(&probe_dir);
    Ok(())
}

pub(super) fn read_enabled_controllers(root: &Path) -> EnabledControllers {
    match fs::read_to_string(root.join("cgroup.subtree_control")) {
        Ok(raw) => EnabledControllers::parse(&raw),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // Minimal mock cgroup directories may populate only `cgroup.controllers`.
            fs::read_to_string(root.join("cgroup.controllers"))
                .map(|raw| EnabledControllers::parse(&raw))
                .unwrap_or_default()
        }
        Err(_) => EnabledControllers::default(),
    }
}

/// On real Linux cgroupfs (`/sys/fs/cgroup/...`), try to enable `pids`, `memory`,
/// and `cpu` in `cgroup.subtree_control` when they are listed in `cgroup.controllers`
/// and not yet enabled. Best-effort: ignores errors (for example, `EBUSY` if processes
/// live directly in `root`). Never mutates mock directories outside `/sys/fs/cgroup`.
#[cfg(target_os = "linux")]
pub(super) fn try_enable_real_cgroup_controllers(root: &Path) {
    if !root.starts_with("/sys/fs/cgroup") {
        return;
    }
    let Ok(avail_raw) = fs::read_to_string(root.join("cgroup.controllers")) else {
        return;
    };
    let avail = EnabledControllers::parse(&avail_raw);
    let current = read_enabled_controllers(root);
    let subtree_path = root.join("cgroup.subtree_control");
    for (name, available, enabled) in [
        ("pids", avail.pids, current.pids),
        ("memory", avail.memory, current.memory),
        ("cpu", avail.cpu, current.cpu),
    ] {
        if available && !enabled {
            let _ = fs::write(&subtree_path, format!("+{name}\n"));
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn try_enable_real_cgroup_controllers(_root: &Path) {}

#[cfg(any(target_os = "linux", test))]
fn is_writable_cgroup_v2_dir(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if !dir.join("cgroup.controllers").exists() && !dir.join("cgroup.procs").exists() {
        return false;
    }
    probe_writable_subdir(dir).is_ok()
}

#[cfg(any(target_os = "linux", test))]
fn can_evacuate_self(candidate: &Path, self_pid: u32) -> bool {
    let Ok(procs_raw) = fs::read_to_string(candidate.join("cgroup.procs")) else {
        return false;
    };
    let mut saw_self = false;
    for tok in procs_raw.split_whitespace() {
        match tok.parse::<u32>() {
            Ok(pid) if pid == self_pid => saw_self = true,
            _ => return false,
        }
    }
    saw_self
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn detect_delegated_cgroup_root_with<F>(
    cgroup_fs_root: &Path,
    proc_self_cgroup: &str,
    self_pid: u32,
    try_enable: F,
) -> Option<PathBuf>
where
    F: Fn(&Path),
{
    let rel = parse_proc_self_cgroup_v2_path(proc_self_cgroup)?;
    let trimmed = rel.trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = cgroup_fs_root.join(trimmed);

    // 1. Standard Linux cgroup v2 delegated layout: `<delegated>/worker` (containing
    //    `rvisor-worker`) + sibling `<delegated>/job-*` sub-cgroups. Because Linux's
    //    no-internal-processes rule forbids enabling `subtree_control` on a cgroup
    //    that directly contains processes, check `candidate.parent()` first whenever
    //    it is non-root (`parent != cgroup_fs_root`).
    if let Some(parent) = candidate.parent()
        && parent != cgroup_fs_root
        && parent.starts_with(cgroup_fs_root)
        && is_writable_cgroup_v2_dir(parent)
    {
        if !read_enabled_controllers(parent).pids {
            try_enable(parent);
        }
        if read_enabled_controllers(parent).pids {
            return Some(parent.to_path_buf());
        }
    }

    // 2. Fallback: if `candidate` itself is writable (and non-root), check whether
    //    `pids` is already enabled (or can be enabled). If `candidate` directly holds
    //    only our own process, evacuate ourselves into `candidate/worker` so
    //    `candidate/cgroup.subtree_control` can accept `+pids +memory +cpu`.
    if !is_writable_cgroup_v2_dir(&candidate) {
        return None;
    }
    if !read_enabled_controllers(&candidate).pids {
        try_enable(&candidate);
    }
    if read_enabled_controllers(&candidate).pids {
        return Some(candidate);
    }

    if can_evacuate_self(&candidate, self_pid) {
        let worker_dir = candidate.join("worker");
        let created_or_exists = match fs::create_dir(&worker_dir) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::AlreadyExists && worker_dir.is_dir() => true,
            Err(_) => false,
        };
        if created_or_exists
            && fs::write(worker_dir.join("cgroup.procs"), format!("{self_pid}\n")).is_ok()
        {
            try_enable(&candidate);
            if read_enabled_controllers(&candidate).pids {
                return Some(candidate);
            }
        }
    }

    None
}

/// Auto-detect a writable delegated cgroup v2 subtree for the current process on Linux.
///
/// Inspects `/proc/self/cgroup` for the unified v2 entry (`0::<path>`):
/// 1. First checks `candidate.parent()` (when non-root, i.e. `parent != /sys/fs/cgroup`)
///    to support the standard `<delegated>/worker` + sibling `<delegated>/job-*` layout
///    required by Linux's cgroup v2 no-internal-processes rule.
/// 2. Otherwise, if `candidate` itself is writable and non-root and contains only our own
///    PID in `cgroup.procs`, evacuates our PID into `candidate/worker/cgroup.procs` and
///    enables `+pids +memory +cpu` in `candidate/cgroup.subtree_control`.
///
/// Returns `None` on non-Linux hosts or when no writable delegated subtree with `pids`
/// enabled is available.
pub fn detect_delegated_cgroup_root() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/proc/self/cgroup").ok()?;
        detect_delegated_cgroup_root_with(
            Path::new("/sys/fs/cgroup"),
            &raw,
            std::process::id(),
            try_enable_real_cgroup_controllers,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_self_cgroup_v2_path(contents: &str) -> Option<&str> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            return Some(rest.trim());
        }
    }
    None
}
