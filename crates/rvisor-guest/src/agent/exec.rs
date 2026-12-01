//! Subprocess execution, bounded pipe collection, timeout enforcement, and process-group cleanup.

use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, Signal, kill_process, kill_process_group, pidfd_open};
use rvisor_protocol::{MAX_EXEC_OUTPUT_BYTES, WardenExec, WardenExecResult};

use super::{AgentConfig, DEFAULT_EXEC_TIMEOUT_MS, DEFAULT_PATH, MAX_EXEC_TIMEOUT_MS};

const READ_BATCH: usize = 16 * 1024;
const POST_EXIT_DRAIN: Duration = Duration::from_millis(50);
const MAX_ERROR_MESSAGE_BYTES: usize = 512;

const ERRNO_EIO: i32 = -5;
const ERRNO_E2BIG: i32 = -7;
const ERRNO_EINVAL: i32 = -22;
const ERRNO_ETIMEDOUT: i32 = -110;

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

/// Run one decoded `WardenExec` request. Returns `None` if cancelled by session shutdown.
pub(super) fn run_exec(
    req: WardenExec,
    config: &AgentConfig,
    active: &ActiveExecs,
) -> Option<WardenExecResult> {
    let timeout_ms = req.timeout_ms.unwrap_or(DEFAULT_EXEC_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > MAX_EXEC_TIMEOUT_MS {
        return Some(failed(
            ERRNO_EINVAL,
            format!("sandbox exec: timeout_ms {timeout_ms} outside 1..={MAX_EXEC_TIMEOUT_MS}"),
        ));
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
        Ok(c) => c,
        Err(err) => return Some(failed(io_errno(&err), format!("sandbox exec: {err}"))),
    };

    let pgid = Pid::from_child(&child);
    let mut pidfd = match pidfd_open(pgid, PidfdFlags::empty()) {
        Ok(fd) => Some(fd),
        Err(err) => {
            let _ = kill_process_group(pgid, Signal::KILL);
            let _ = child.kill();
            let _ = child.wait();
            let io_err = io::Error::from(err);
            return Some(failed(io_errno(&io_err), format!("sandbox exec: {io_err}")));
        }
    };

    let already_cancelled = {
        let mut s = control.state.lock().unwrap_or_else(|e| e.into_inner());
        s.pgid = Some(pgid);
        control.cancelled.load(Ordering::Acquire)
    };
    if already_cancelled {
        terminate_and_reap(&mut child, &control);
        return None;
    }

    let mut stdout_pipe = Some(child.stdout.take().expect("stdout piped"));
    let mut stderr_pipe = Some(child.stderr.take().expect("stderr piped"));
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status: Option<ExitStatus> = None;
    let mut drain_deadline: Option<Instant> = None;
    let mut drained_after_exit = false;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut tmp = [0u8; READ_BATCH];

    let outcome = loop {
        if control.cancelled.load(Ordering::Acquire) {
            break Err(ExecFail::Cancelled);
        }

        if stdout_pipe.is_none()
            && stderr_pipe.is_none()
            && let Some(st) = exit_status
        {
            break Ok(WardenExecResult::Exited {
                exit_code: exit_code(st),
                stdout,
                stderr,
            });
        }

        let wait = if let Some(dd) = drain_deadline {
            match dd.checked_duration_since(Instant::now()) {
                Some(rem) => rem,
                None => {
                    if drained_after_exit {
                        let st = exit_status.expect("exit_status set with drain_deadline");
                        break Ok(WardenExecResult::Exited {
                            exit_code: exit_code(st),
                            stdout,
                            stderr,
                        });
                    }
                    Duration::ZERO
                }
            }
        } else {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break Err(ExecFail::TimedOut);
            };
            rem
        };

        let already_exited = exit_status.is_some();
        let ready = match poll_fds(
            pidfd.as_ref(),
            stdout_pipe.as_ref(),
            stderr_pipe.as_ref(),
            wait,
        ) {
            Ok(ready) => ready,
            Err(e) => break Err(ExecFail::Io(e)),
        };

        if control.cancelled.load(Ordering::Acquire) {
            break Err(ExecFail::Cancelled);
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
            match try_reap(&mut child, &control) {
                Ok(Some(st)) => {
                    exit_status = Some(st);
                    pidfd = None;
                    drain_deadline = Some(
                        Instant::now()
                            .checked_add(POST_EXIT_DRAIN)
                            .map_or(deadline, |d| d.min(deadline)),
                    );
                }
                Ok(None) => {}
                Err(e) => break Err(ExecFail::Io(e)),
            }
        }

        if already_exited {
            drained_after_exit = true;
        }
    };

    drop(pidfd);
    drop(stdout_pipe);
    drop(stderr_pipe);

    match outcome {
        Ok(res) => Some(res),
        Err(reason) => {
            if exit_status.is_none() {
                terminate_and_reap(&mut child, &control);
            }
            fail_to_result(reason)
        }
    }
}

fn poll_fds(
    pidfd: Option<&OwnedFd>,
    stdout: Option<&ChildStdout>,
    stderr: Option<&ChildStderr>,
    timeout: Duration,
) -> io::Result<PollReady> {
    let first: BorrowedFd<'_> = if let Some(fd) = pidfd {
        fd.as_fd()
    } else if let Some(fd) = stdout {
        fd.as_fd()
    } else if let Some(fd) = stderr {
        fd.as_fd()
    } else {
        return Ok(PollReady::default());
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
        Ok(_) => Ok(PollReady {
            pidfd: pidfd_idx.is_some_and(|i| !fds[i].revents().is_empty()),
            stdout: stdout_idx.is_some_and(|i| !fds[i].revents().is_empty()),
            stderr: stderr_idx.is_some_and(|i| !fds[i].revents().is_empty()),
        }),
        Err(rustix::io::Errno::INTR) => Ok(PollReady::default()),
        Err(err) => Err(io::Error::from(err)),
    }
}

fn try_reap(child: &mut Child, control: &ExecControl) -> io::Result<Option<ExitStatus>> {
    let mut s = control.state.lock().unwrap_or_else(|e| e.into_inner());
    let status = child.try_wait()?;
    if status.is_some() {
        s.pgid = None;
    }
    Ok(status)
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
        Err(err) if matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
            Ok(ReadStep::More)
        }
        Err(err) => Err(ExecFail::Io(err)),
    }
}

fn terminate_and_reap(child: &mut Child, control: &ExecControl) {
    {
        let mut s = control.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = s.pgid.take() {
            let _ = kill_process_group(p, Signal::KILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn fail_to_result(reason: ExecFail) -> Option<WardenExecResult> {
    match reason {
        ExecFail::Cancelled => None,
        ExecFail::TimedOut => Some(failed(ERRNO_ETIMEDOUT, "sandbox exec: timed out")),
        ExecFail::LimitExceeded => Some(failed(ERRNO_E2BIG, "sandbox exec: output exceeded limit")),
        ExecFail::Io(err) => Some(failed(io_errno(&err), format!("sandbox exec: {err}"))),
    }
}

fn failed(code: i32, message: impl Into<String>) -> WardenExecResult {
    let mut message = message.into();
    message.truncate(message.floor_char_boundary(MAX_ERROR_MESSAGE_BYTES));
    WardenExecResult::Failed { code, message }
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
