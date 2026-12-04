use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::drain::ChildGuard;
use crate::gpu::privileged_cmd;
use crate::gpu_snapshot::{StampedLog, realtime_ns, run_command_with_timeout};

use super::report::RunRow;
use super::{METRICS, ProbeLine, SETTLE_OPS, STEP_TIMEOUT, ops_of, parse_probe_line};

pub(super) fn wait_log<T>(
    log: &StampedLog,
    timeout: Duration,
    what: &str,
    mut pred: impl FnMut(&[(u64, String)]) -> Option<Result<T, String>>,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = {
            let lines = log
                .lock()
                .map_err(|_| "probe log lock poisoned".to_owned())?;
            if let Some(bad) = lines
                .iter()
                .find(|(_, l)| matches!(parse_probe_line(l), ProbeLine::Failed(_)))
            {
                return Err(format!("probe reported a failure: `{}`", bad.1));
            }
            pred(&lines)
        };
        if let Some(res) = found {
            return res;
        }
        if Instant::now() >= deadline {
            let tail: Vec<String> = log
                .lock()
                .map(|l| l.iter().rev().take(3).map(|(_, s)| s.clone()).collect())
                .unwrap_or_default();
            return Err(format!(
                "timed out after {}s waiting for {what}; last probe lines: {tail:?}",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Waits for `READY`, the first full check, and a few launches after it.
pub(super) fn wait_serving(log: &StampedLog) -> Result<u64, String> {
    wait_log(log, STEP_TIMEOUT, "the probe to serve", |lines| {
        let mut dev_bytes = None;
        let mut full_at = None;
        for (i, (_, l)) in lines.iter().enumerate() {
            match parse_probe_line(l) {
                ProbeLine::Ready { dev_bytes: b, .. } => dev_bytes = Some(b),
                ProbeLine::Full { ok: true, .. } if full_at.is_none() => full_at = Some(i),
                ProbeLine::Full { ok: false, .. } => {
                    return Some(Err(format!("full check failed: `{l}`")));
                }
                _ => {}
            }
        }
        let settled = ops_of(&lines[full_at?..]).len() >= SETTLE_OPS;
        settled.then(|| dev_bytes.ok_or_else(|| "no READY line before serving".to_owned()))
    })
}

/// Waits for the full check that follows the gap and for a launch completed after
/// `after_real_ns`. The check can land just before the acknowledgement is read.
pub(super) fn wait_served_after(
    log: &StampedLog,
    from_line: usize,
    after_real_ns: u64,
) -> Result<(), String> {
    wait_log(
        log,
        STEP_TIMEOUT,
        "a full check and a launch after the checkpoint",
        |lines| {
            let mut op_after = false;
            let mut checked = false;
            for (_, l) in &lines[from_line.min(lines.len())..] {
                match parse_probe_line(l) {
                    ProbeLine::Op { real_done_ns, .. } => op_after |= real_done_ns > after_real_ns,
                    ProbeLine::Full { ok: false, .. } => {
                        return Some(Err(format!("full check failed: `{l}`")));
                    }
                    ProbeLine::Full { ok: true, .. } => checked = true,
                    _ => {}
                }
            }
            (op_after && checked).then_some(Ok(()))
        },
    )
}

pub(super) fn log_len(log: &StampedLog) -> usize {
    log.lock().map(|l| l.len()).unwrap_or(0)
}

pub(super) fn log_snapshot(log: &StampedLog) -> Vec<(u64, String)> {
    log.lock().map(|l| l.clone()).unwrap_or_default()
}

pub(super) fn set_clock_offsets(row: &mut RunRow, lines: &[(u64, String)]) {
    let offsets: Vec<f64> = lines
        .iter()
        .filter_map(|(read_ns, l)| match parse_probe_line(l) {
            ProbeLine::Op { real_done_ns, .. } => {
                Some((*read_ns as f64 - real_done_ns as f64) / 1e6)
            }
            _ => None,
        })
        .collect();
    if let Some(min) = offsets.iter().copied().min_by(f64::total_cmp) {
        row.set("clock_offset_min_ms", min);
    }
    if let Some(max) = offsets.iter().copied().max_by(f64::total_cmp) {
        row.set("clock_offset_max_ms", max);
    }
}

/// How long the probe's first full check took: from the end of the launch it follows to its own
/// end.
pub(super) fn first_full_check_ms(lines: &[(u64, String)]) -> Option<f64> {
    let mut last_op = None;
    for (_, l) in lines {
        match parse_probe_line(l) {
            ProbeLine::Op {
                seq, real_done_ns, ..
            } => last_op = Some((seq, real_done_ns)),
            ProbeLine::Full {
                seq, real_done_ns, ..
            } => {
                let (op_seq, op_done) = last_op?;
                return (op_seq == seq).then(|| ms_between(op_done, real_done_ns));
            }
            _ => {}
        }
    }
    None
}

pub(super) fn set_first_full_check(row: &mut RunRow, key: &'static str, lines: &[(u64, String)]) {
    if let Some(ms) = first_full_check_ms(lines) {
        row.set(key, ms);
    }
}

pub(super) fn ms_between(from_real_ns: u64, to_real_ns: u64) -> f64 {
    (to_real_ns as f64 - from_real_ns as f64) / 1e6
}

/// Every file under `dir` with its length and modification time.
pub(super) type Listing = BTreeMap<PathBuf, (u64, Option<SystemTime>)>;

pub(super) fn list_files(dir: &Path) -> Result<Listing, String> {
    let mut files = Listing::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        for entry in fs::read_dir(&d).map_err(|e| format!("read {}: {e}", d.display()))? {
            let entry = entry.map_err(|e| format!("read {}: {e}", d.display()))?;
            let meta = entry
                .metadata()
                .map_err(|e| format!("stat {}: {e}", entry.path().display()))?;
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.is_file() {
                files.insert(entry.path(), (meta.len(), meta.modified().ok()));
            }
        }
    }
    Ok(files)
}

/// The files under `dir` that `before` does not have as they are now, and their total length.
pub(super) fn new_files(dir: &Path, before: &Listing) -> Result<(Vec<PathBuf>, u64), String> {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for (path, state) in list_files(dir)? {
        if before.get(&path) != Some(&state) {
            bytes += state.0;
            files.push(path);
        }
    }
    Ok((files, bytes))
}

/// `fsync`s every file under `dir` that `before` does not have as it is now, and the
/// directories holding them. Returns those files, their total length and the milliseconds the
/// listing took.
pub(super) fn fsync_new_files(
    dir: &Path,
    before: &Listing,
) -> Result<(Vec<PathBuf>, u64, f64), String> {
    let t0 = Instant::now();
    let (files, bytes) = new_files(dir, before)?;
    let listing_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut dirs = Vec::new();
    for path in &files {
        fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("fsync {}: {e}", path.display()))?;
        dirs.extend(path.parent().map(Path::to_path_buf));
    }
    dirs.sort();
    dirs.dedup();
    for d in dirs {
        fs::File::open(&d)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("fsync {}: {e}", d.display()))?;
    }
    Ok((files, bytes, listing_ms))
}

/// Drops the page cache of each file, one file at a time (`POSIX_FADV_DONTNEED`, through
/// `dd iflag=nocache count=0` when it takes privilege to open the file), so nothing else on a
/// shared host is touched.
pub(super) fn drop_page_cache(files: &[PathBuf], use_sudo: bool) -> Result<(), String> {
    for f in files {
        if !use_sudo {
            fs::File::open(f)
                .and_then(|file| {
                    file.sync_all()?;
                    Ok(rustix::fs::fadvise(
                        &file,
                        0,
                        None,
                        rustix::fs::Advice::DontNeed,
                    )?)
                })
                .map_err(|e| format!("drop page cache of {}: {e}", f.display()))?;
            continue;
        }
        let status = privileged_cmd(use_sudo, "dd")
            .arg(format!("if={}", f.display()))
            .args(["iflag=nocache", "count=0", "status=none"])
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("dd iflag=nocache: {e}"))?;
        if !status.success() {
            return Err(format!("dd iflag=nocache {} exited {status}", f.display()));
        }
    }
    Ok(())
}

/// Drops the page cache of everything each directory has gained since its listing, whichever
/// snapshot or repeat wrote it. Returns the bytes of those files.
pub(super) fn drop_caches_since(
    stores: &[(&Path, &Listing)],
    use_sudo: bool,
) -> Result<f64, String> {
    let mut total = 0u64;
    for (dir, before) in stores {
        let (files, bytes) = new_files(dir, before)?;
        drop_page_cache(&files, use_sudo)?;
        total += bytes;
    }
    Ok(total as f64)
}

/// `root` and its descendants.
pub(super) fn tree_pids(root: u32) -> Vec<u32> {
    let mut parent_of = BTreeMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(ppid) = proc_field(pid, "status", "PPid:") {
            parent_of.insert(pid, ppid as u32);
        }
    }
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        for (&pid, &ppid) in &parent_of {
            if ppid == tree[i] && !tree.contains(&pid) {
                tree.push(pid);
            }
        }
        i += 1;
    }
    tree
}

pub(super) fn proc_field(pid: u32, file: &str, name: &str) -> Option<u64> {
    fs::read_to_string(format!("/proc/{pid}/{file}"))
        .ok()?
        .lines()
        .find_map(|l| {
            l.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
}

/// The sum of one `/proc/<pid>/<file>` field over `root` and its descendants.
pub(super) fn tree_sum(root: u32, file: &str, name: &str) -> Option<f64> {
    let values: Vec<u64> = tree_pids(root)
        .into_iter()
        .filter_map(|pid| proc_field(pid, file, name))
        .collect();
    (!values.is_empty()).then(|| values.iter().sum::<u64>() as f64)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_stat(stat: &str) -> Option<(u32, u64)> {
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    Some((fields.nth(1)?.parse().ok()?, fields.nth(17)?.parse().ok()?))
}

pub(super) type FaultTree = BTreeMap<u32, (u64, rustix::fd::OwnedFd)>;

pub(super) fn pidfd_exited(fd: &rustix::fd::OwnedFd, deadline: Instant) -> Result<bool, String> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    loop {
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))
            .expect("pidfd wait is at most five seconds");
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Ok(false),
            Ok(_) if fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP) => {
                return Ok(true);
            }
            Ok(_) => {
                return Err(format!(
                    "unexpected pidfd poll events: {:?}",
                    fds[0].revents()
                ));
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(format!("poll pidfd: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn record_tree(root: u32, tree: &mut FaultTree) -> Result<(), String> {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    for pid in tree_pids(root) {
        let raw = Pid::from_raw(pid as i32).ok_or("invalid destination PID")?;
        let fd = match pidfd_open(raw, PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => continue,
            Err(e) => return Err(format!("pidfd_open({pid}): {e}")),
        };
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read /proc/{pid}/stat: {e}")),
        };
        let (parent, start) =
            parse_proc_stat(&stat).ok_or_else(|| format!("invalid /proc/{pid}/stat"))?;
        if pid != root {
            let Some((_, parent_fd)) = tree.get(&parent) else {
                continue;
            };
            // Verify that the observed parent PID still belongs to the recorded parent.
            if pidfd_exited(parent_fd, Instant::now())? {
                continue;
            }
        }
        tree.insert(pid, (start, fd));
    }
    Ok(())
}

pub(super) fn check_running(root: u32, tree: &FaultTree) -> Result<(), String> {
    match tree.get(&root) {
        Some((_, fd)) if !pidfd_exited(fd, Instant::now())? => Ok(()),
        _ => Err(format!(
            "destination warden {root} was not seen running just before the fault"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn record_tree(_root: u32, _tree: &mut FaultTree) -> Result<(), String> {
    Err("recording destination pidfds requires Linux".to_owned())
}

pub(super) fn signal(pid: u32, sig: &str) -> Result<(), String> {
    let status = Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .map_err(|e| format!("kill {sig} {pid}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("kill {sig} {pid}: {status}"))
    }
}

pub(super) fn check_survivors(tree: FaultTree) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut errors = Vec::new();
    for (pid, (start, fd)) in tree {
        match pidfd_exited(&fd, deadline) {
            Ok(true) => continue,
            Err(e) => {
                errors.push(format!("pid {pid}: {e}"));
                continue;
            }
            Ok(false) => errors.push(format!(
                "destination pid {pid} (start {start}) survived the warden"
            )),
        }
        #[cfg(target_os = "linux")]
        if let Err(e) = rustix::process::pidfd_send_signal(&fd, rustix::process::Signal::KILL) {
            errors.push(format!("pidfd_send_signal({pid}): {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(", "))
    }
}

pub(super) fn parse_device_memory_bytes(stdout: &str) -> Option<u64> {
    stdout.trim().parse::<u64>().ok()?.checked_mul(1 << 20)
}

pub(super) fn parse_device_used_and_total_bytes(stdout: &str) -> Option<(u64, u64)> {
    let mut lines = stdout.trim().lines();
    let (used, total) = lines.next()?.split_once(',')?;
    if lines.next().is_some() {
        return None;
    }
    Some((
        parse_device_memory_bytes(used)?,
        parse_device_memory_bytes(total)?,
    ))
}

pub(super) fn query_device_memory(
    uuid: &str,
    fields: &str,
    timeout: Duration,
) -> Result<String, String> {
    if uuid.is_empty() {
        return Err("selected GPU has no UUID".to_owned());
    }
    let mut cmd = Command::new("nvidia-smi");
    cmd.args(["-i", uuid])
        .arg(format!("--query-gpu={fields}"))
        .arg("--format=csv,noheader,nounits");
    let (stdout, _, _) =
        run_command_with_timeout(cmd, timeout).map_err(|e| format!("nvidia-smi -i {uuid}: {e}"))?;
    Ok(stdout)
}

pub(super) fn device_used_bytes(uuid: &str, timeout: Duration) -> Result<u64, String> {
    let stdout = query_device_memory(uuid, "memory.used", timeout)?;
    parse_device_memory_bytes(&stdout)
        .ok_or_else(|| format!("invalid nvidia-smi memory.used for {uuid}: {stdout:?}"))
}

pub(super) fn device_used_and_total_bytes(uuid: &str) -> Result<(u64, u64), String> {
    let stdout = query_device_memory(uuid, "memory.used,memory.total", Duration::from_secs(10))?;
    parse_device_used_and_total_bytes(&stdout).ok_or_else(|| {
        format!("invalid nvidia-smi memory.used,memory.total for {uuid}: {stdout:?}")
    })
}

pub(super) fn clone_fits(row: &mut RunRow, used: u64, device_bytes: u64, total: u64) -> bool {
    if u128::from(used) + u128::from(device_bytes) + (512 << 20) <= u128::from(total) {
        return true;
    }
    let reason = format!(
        "{used} bytes used + {device_bytes} probe bytes + 512 MiB exceeds {total} bytes total"
    );
    for &(key, _, _) in METRICS {
        if key.starts_with("clone_") {
            row.lacks(&[key], &reason);
        }
    }
    false
}

pub(super) fn check_device_memory(row: &mut RunRow, uuid: &str, before: u64) -> Result<(), String> {
    let timeout = Duration::from_secs(10);
    let deadline = Instant::now() + timeout;
    let limit = before.saturating_add(64 << 20);
    let mut remaining = timeout;
    loop {
        let used = device_used_bytes(uuid, remaining)?;
        row.set("fault_device_used_bytes", used as f64);
        if used <= limit {
            return Ok(());
        }
        thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
        remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "GPU memory still above baseline + 64 MiB after 10s: {before} bytes before restore, {used} bytes after exit"
            ));
        }
    }
}

/// Sum of `VmHWM` over `root` and its descendants, in bytes.
pub(super) fn tree_peak_rss_bytes(root: u32) -> Option<f64> {
    tree_sum(root, "status", "VmHWM:").map(|kib| kib * 1024.0)
}

/// Sum of `Pss` over `root` and its descendants, in bytes: a page two of them map counts once.
pub(super) fn tree_pss_bytes(root: u32) -> Option<f64> {
    tree_sum(root, "smaps_rollup", "Pss:").map(|kib| kib * 1024.0)
}

pub(super) fn spawn_logged(mut cmd: Command) -> Result<(ChildGuard, StampedLog), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard::new(cmd.spawn().map_err(|e| format!("spawn probe: {e}"))?);
    let stdout = child
        .inner_mut()
        .stdout
        .take()
        .ok_or("missing probe stdout")?;
    let log = StampedLog::default();
    let sink = Arc::clone(&log);
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(mut g) = sink.lock() {
                g.push((realtime_ns(), line));
            }
        }
    });
    Ok((child, log))
}

pub(super) fn timed(mut cmd: Command, what: &str) -> Result<f64, String> {
    let t0 = Instant::now();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}
