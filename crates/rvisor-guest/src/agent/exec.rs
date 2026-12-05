//! Subprocess execution, bounded pipe collection, timeout enforcement, and process-group cleanup.

use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, kill_process_group, pidfd_open};
use rvisor_protocol::{MAX_EXEC_OUTPUT_BYTES, RuntimeExec, RuntimeExecResult};

use super::{AgentConfig, DEFAULT_PATH};

const READ_BATCH: usize = 16 * 1024;
/// How long to keep polling open pipes after the child is reaped when a detached
/// descendant still holds them open. Session shutdown during this window does not
/// interrupt the drain poll (since `pidfd` is already closed), so shutdown may
/// wait up to `POST_EXIT_DRAIN`.
const POST_EXIT_DRAIN: Duration = Duration::from_millis(50);
const MAX_ERROR_MESSAGE_BYTES: usize = 512;

const ERRNO_EIO: i32 = -Errno::IO.raw_os_error();
const ERRNO_E2BIG: i32 = -Errno::TOOBIG.raw_os_error();
const ERRNO_EINVAL: i32 = -Errno::INVAL.raw_os_error();
const ERRNO_ETIMEDOUT: i32 = -Errno::TIMEDOUT.raw_os_error();

/// Tracks active execs so session shutdown can cancel and kill every running command.
pub(super) struct ActiveExecs(Mutex<(bool, Vec<Arc<ExecControl>>)>);

impl ActiveExecs {
    pub(super) fn new() -> Self {
        Self(Mutex::new((false, Vec::new())))
    }

    fn register(&self, ctrl: Arc<ExecControl>) -> bool {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 {
            return false;
        }
        g.1.push(ctrl);
        true
    }

    pub(super) fn shutdown_all(&self) {
        let list = {
            let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = true;
            g.1.clone()
        };
        for ctrl in list {
            let s = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.cancelled.store(true, Ordering::Release);
            if let Some(pgid) = s.pgid {
                let _ = kill_process_group(pgid, Signal::KILL);
                let _ = kill_process(pgid, Signal::KILL);
            }
        }
    }
}

struct ActiveGuard<'a>(&'a ActiveExecs, Arc<ExecControl>);
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = g.1.iter().position(|c| Arc::ptr_eq(c, &self.1)) {
            g.1.swap_remove(pos);
        }
    }
}

struct ExecControl {
    cancelled: AtomicBool,
    state: Mutex<ExecState>,
}

struct ExecState {
    pgid: Option<Pid>,
}

enum ExecFail {
    Cancelled,
    TimedOut,
    LimitExceeded,
    Io(io::Error),
}

enum ReadStep {
    More,
    Eof,
}

#[derive(Default)]
struct PollReady {
    pidfd: bool,
    stdout: bool,
    stderr: bool,
}

/// Owns a spawned child until it is reaped. On drop (including unwinds), clears
/// `control.state.pgid` under the lock, kills the process group and child, and
/// reaps it; once `try_reap` succeeds, `Drop` is a no-op.
struct ChildGuard<'a> {
    child: Option<Child>,
    pgid: Pid,
    control: &'a ExecControl,
}

impl<'a> ChildGuard<'a> {
    fn new(child: Child, control: &'a ExecControl) -> Self {
        let pgid = Pid::from_child(&child);
        Self {
            child: Some(child),
            pgid,
            control,
        }
    }

    fn pgid(&self) -> Pid {
        self.pgid
    }

    fn take_pipes(&mut self) -> (ChildStdout, ChildStderr) {
        let child = self.child.as_mut().expect("child still live");
        (
            child.stdout.take().expect("stdout piped"),
            child.stderr.take().expect("stderr piped"),
        )
    }

    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let mut s = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        let status = child.try_wait()?;
        if status.is_some() {
            s.pgid = None;
            self.child = None;
        }
        Ok(status)
    }
}

impl Drop for ChildGuard<'_> {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        {
            let mut s = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            s.pgid = None;
            let _ = kill_process_group(self.pgid, Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Run one decoded `RuntimeExec` request. Returns `None` if cancelled by session shutdown.
pub(super) fn run_exec(
    req: RuntimeExec,
    config: &AgentConfig,
    active: &ActiveExecs,
) -> Option<RuntimeExecResult> {
    if let Err(err) = req.validate() {
        return Some(failed(ERRNO_EINVAL, format!("sandbox exec: {err}")));
    }

    let control = Arc::new(ExecControl {
        cancelled: AtomicBool::new(false),
        state: Mutex::new(ExecState { pgid: None }),
    });
    if !active.register(Arc::clone(&control)) {
        return None;
    }
    let _active_guard = ActiveGuard(active, Arc::clone(&control));

    let mut env = config.default_env.clone();
    env.extend(req.env);
    env.entry("PATH".into())
        .or_insert_with(|| DEFAULT_PATH.into());

    let mut cmd = Command::new(&req.argv[0]);
    cmd.args(&req.argv[1..])
        .env_clear()
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(wd) = &req.workdir {
        cmd.current_dir(wd);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => ChildGuard::new(c, &control),
        Err(err) => return Some(failed(io_errno(&err), format!("sandbox exec: {err}"))),
    };

    let mut pidfd = match pidfd_open(child.pgid(), PidfdFlags::empty()) {
        Ok(fd) => Some(fd),
        Err(err) => {
            let io_err = io::Error::from(err);
            return Some(failed(io_errno(&io_err), format!("sandbox exec: {io_err}")));
        }
    };

    let already_cancelled = {
        let mut s = control.state.lock().unwrap_or_else(|e| e.into_inner());
        s.pgid = Some(child.pgid());
        control.cancelled.load(Ordering::Acquire)
    };
    if already_cancelled {
        return None;
    }

    let (stdout_raw, stderr_raw) = child.take_pipes();
    let mut stdout_pipe = Some(stdout_raw);
    let mut stderr_pipe = Some(stderr_raw);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status: Option<ExitStatus> = None;
    let mut drain_deadline: Option<Instant> = None;
    let deadline = Instant::now() + Duration::from_millis(req.timeout_ms);
    let mut tmp = [0u8; READ_BATCH];

    // Post-exit drain: once reaped, ignore the exec deadline and keep reading while
    // poll reports a pipe ready (retrying EINTR without treating it as idle). Stop
    // with `Exited` when both pipes hit EOF or a non-EINTR poll with the remaining
    // `POST_EXIT_DRAIN` time (zero once elapsed) reports nothing ready; a writer
    // that keeps a pipe permanently ready terminates at the 1 MiB output limit (`-E2BIG`).
    let outcome = loop {
        if control.cancelled.load(Ordering::Acquire) {
            break Err(ExecFail::Cancelled);
        }

        if stdout_pipe.is_none()
            && stderr_pipe.is_none()
            && let Some(st) = exit_status
        {
            break Ok(RuntimeExecResult::Exited {
                exit_code: exit_code(st),
                stdout,
                stderr,
            });
        }

        let Some(wait) = poll_wait(Instant::now(), deadline, drain_deadline) else {
            break Err(ExecFail::TimedOut);
        };

        let ready = match poll_fds(
            pidfd.as_ref(),
            stdout_pipe.as_ref(),
            stderr_pipe.as_ref(),
            wait,
        ) {
            Ok(Some(ready)) => ready,
            Ok(None) => continue,
            Err(e) => break Err(ExecFail::Io(e)),
        };

        if control.cancelled.load(Ordering::Acquire) {
            break Err(ExecFail::Cancelled);
        }

        if let Some(st) = exit_status
            && !ready.stdout
            && !ready.stderr
        {
            break Ok(RuntimeExecResult::Exited {
                exit_code: exit_code(st),
                stdout,
                stderr,
            });
        }

        if ready.stdout
            && let Some(pipe) = stdout_pipe.as_mut()
        {
            match read_pipe_once(pipe, &mut stdout, &mut tmp) {
                Ok(ReadStep::More) => {}
                Ok(ReadStep::Eof) => stdout_pipe = None,
                Err(e) => break Err(e),
            }
        }
        if ready.stderr
            && let Some(pipe) = stderr_pipe.as_mut()
        {
            match read_pipe_once(pipe, &mut stderr, &mut tmp) {
                Ok(ReadStep::More) => {}
                Ok(ReadStep::Eof) => stderr_pipe = None,
                Err(e) => break Err(e),
            }
        }

        if ready.pidfd && exit_status.is_none() {
            match child.try_reap() {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    pidfd = None;
                    drain_deadline = Some(Instant::now() + POST_EXIT_DRAIN);
                }
                Ok(None) => {}
                Err(e) => break Err(ExecFail::Io(e)),
            }
        }
    };

    match outcome {
        Ok(res) => Some(res),
        Err(reason) => fail_to_result(reason),
    }
}

/// Next `poll` timeout, or `None` once `deadline` elapses while the child is
/// still running. Once reaped (`drain_deadline` is `Some`), `deadline` no
/// longer applies: wait at most the remaining `POST_EXIT_DRAIN` window, or
/// zero once it has elapsed so buffered pipe data still drains until idle.
fn poll_wait(now: Instant, deadline: Instant, drain_deadline: Option<Instant>) -> Option<Duration> {
    match drain_deadline {
        Some(dd) => Some(dd.saturating_duration_since(now)),
        None => (now < deadline).then(|| deadline - now),
    }
}

fn poll_fds(
    pidfd: Option<&OwnedFd>,
    stdout: Option<&ChildStdout>,
    stderr: Option<&ChildStderr>,
    timeout: Duration,
) -> io::Result<Option<PollReady>> {
    let first: BorrowedFd<'_> = if let Some(fd) = pidfd {
        fd.as_fd()
    } else if let Some(fd) = stdout {
        fd.as_fd()
    } else if let Some(fd) = stderr {
        fd.as_fd()
    } else {
        return Ok(Some(PollReady::default()));
    };

    let mut fds = [
        PollFd::from_borrowed_fd(first, PollFlags::empty()),
        PollFd::from_borrowed_fd(first, PollFlags::empty()),
        PollFd::from_borrowed_fd(first, PollFlags::empty()),
    ];
    let mut len = 0usize;
    let mut pidfd_idx = None;
    let mut stdout_idx = None;
    let mut stderr_idx = None;
    if let Some(fd) = pidfd {
        pidfd_idx = Some(len);
        fds[len] = PollFd::new(fd, PollFlags::IN);
        len += 1;
    }
    if let Some(fd) = stdout {
        stdout_idx = Some(len);
        fds[len] = PollFd::new(fd, PollFlags::IN);
        len += 1;
    }
    if let Some(fd) = stderr {
        stderr_idx = Some(len);
        fds[len] = PollFd::new(fd, PollFlags::IN);
        len += 1;
    }

    let ts = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    match poll(&mut fds[..len], Some(&ts)) {
        Ok(_) => Ok(Some(PollReady {
            pidfd: pidfd_idx.is_some_and(|i| !fds[i].revents().is_empty()),
            stdout: stdout_idx.is_some_and(|i| !fds[i].revents().is_empty()),
            stderr: stderr_idx.is_some_and(|i| !fds[i].revents().is_empty()),
        })),
        Err(Errno::INTR) => Ok(None),
        Err(err) => Err(io::Error::from(err)),
    }
}

fn read_pipe_once<R: Read>(
    pipe: &mut R,
    buf: &mut Vec<u8>,
    tmp: &mut [u8],
) -> Result<ReadStep, ExecFail> {
    match pipe.read(tmp) {
        Ok(0) => Ok(ReadStep::Eof),
        Ok(n) if n > MAX_EXEC_OUTPUT_BYTES.saturating_sub(buf.len()) => {
            Err(ExecFail::LimitExceeded)
        }
        Ok(n) => {
            buf.extend_from_slice(&tmp[..n]);
            Ok(ReadStep::More)
        }
        Err(err) if err.kind() == ErrorKind::Interrupted => Ok(ReadStep::More),
        Err(err) => Err(ExecFail::Io(err)),
    }
}

fn fail_to_result(reason: ExecFail) -> Option<RuntimeExecResult> {
    match reason {
        ExecFail::Cancelled => None,
        ExecFail::TimedOut => Some(failed(ERRNO_ETIMEDOUT, "sandbox exec: timed out")),
        ExecFail::LimitExceeded => Some(failed(ERRNO_E2BIG, "sandbox exec: output exceeded limit")),
        ExecFail::Io(err) => Some(failed(io_errno(&err), format!("sandbox exec: {err}"))),
    }
}

fn failed(code: i32, message: impl Into<String>) -> RuntimeExecResult {
    let mut message = message.into();
    message.truncate(message.floor_char_boundary(MAX_ERROR_MESSAGE_BYTES));
    RuntimeExecResult::Failed { code, message }
}

fn io_errno(err: &io::Error) -> i32 {
    err.raw_os_error().map_or(ERRNO_EIO, |e| -e)
}

fn exit_code(status: ExitStatus) -> i32 {
    match (status.code(), status.signal()) {
        (Some(c), _) => c,
        (None, Some(sig)) => 128 + sig,
        (None, None) => -1,
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::Path;

    use rustix::process::test_kill_process;

    use super::*;

    #[test]
    fn poll_wait_ignores_exec_deadline_during_post_exit_drain() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(100);

        // Before exit: wait up to deadline, then time out.
        assert_eq!(
            poll_wait(t0 + Duration::from_millis(40), deadline, None),
            Some(Duration::from_millis(60))
        );
        assert_eq!(poll_wait(deadline, deadline, None), None);
        assert_eq!(
            poll_wait(deadline + Duration::from_millis(5), deadline, None),
            None
        );

        // After exit 1 ms before deadline: drain window extends past deadline,
        // never clamping or timing out, and drops to zero once POST_EXIT_DRAIN elapses
        // so buffered pipe bytes continue draining with zero-timeout polls.
        let reaped = deadline - Duration::from_millis(1);
        let drain_deadline = Some(reaped + POST_EXIT_DRAIN);
        assert_eq!(
            poll_wait(
                deadline + Duration::from_millis(10),
                deadline,
                drain_deadline
            ),
            Some(POST_EXIT_DRAIN - Duration::from_millis(11))
        );
        assert_eq!(
            poll_wait(reaped + POST_EXIT_DRAIN, deadline, drain_deadline),
            Some(Duration::ZERO)
        );
        assert_eq!(
            poll_wait(
                reaped + POST_EXIT_DRAIN + Duration::from_millis(200),
                deadline,
                drain_deadline
            ),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn child_guard_kills_on_unwind_and_noop_after_reap() {
        if !Path::new("/bin/sh").is_file() {
            return;
        }

        // Unwind between spawn and reap: kills and reaps the child and clears pgid.
        let control = ExecControl {
            cancelled: AtomicBool::new(false),
            state: Mutex::new(ExecState { pgid: None }),
        };
        let mut raw = Command::new("/bin/sh")
            .args(["-c", "read _"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn blocked child");
        let _stdin = raw.stdin.take().expect("stdin piped");
        let pid = Pid::from_child(&raw);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let guard = ChildGuard::new(raw, &control);
            control.state.lock().unwrap().pgid = Some(guard.pgid());
            panic!("simulated unwind");
        }));
        assert!(panicked.is_err());
        assert!(control.state.lock().unwrap().pgid.is_none());
        assert_eq!(test_kill_process(pid), Err(Errno::SRCH));

        // Normal reap: try_reap clears pgid and disarms the guard so Drop is a no-op.
        let raw = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn quick child");
        let mut guard = ChildGuard::new(raw, &control);
        control.state.lock().unwrap().pgid = Some(guard.pgid());
        let pidfd = pidfd_open(guard.pgid(), PidfdFlags::empty()).expect("pidfd_open");
        loop {
            match poll_fds(Some(&pidfd), None, None, Duration::from_secs(5)).expect("poll pidfd") {
                Some(r) if r.pidfd => break,
                _ => continue,
            }
        }
        let status = guard.try_reap().expect("try_reap").expect("reaped");
        assert_eq!(status.code(), Some(0));
        assert!(guard.child.is_none());
        assert!(control.state.lock().unwrap().pgid.is_none());
        drop(guard);
    }

    #[test]
    fn run_exec_rejects_invalid_requests_with_einval() {
        let cfg = AgentConfig::default();
        let active = ActiveExecs::new();
        for bad_timeout in [0, rvisor_protocol::MAX_EXEC_TIMEOUT_MS + 1] {
            let req = RuntimeExec {
                argv: vec!["/bin/true".into()],
                env: Vec::new(),
                workdir: None,
                timeout_ms: bad_timeout,
            };
            let res = run_exec(req, &cfg, &active);
            assert!(
                matches!(res, Some(RuntimeExecResult::Failed { code, .. }) if code == ERRNO_EINVAL),
                "expected -EINVAL for timeout_ms={bad_timeout}, got {res:?}"
            );
        }
    }
}
