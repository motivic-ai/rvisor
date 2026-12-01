//! Subprocess execution, bounded pipe collection, timeout enforcement, and process-group cleanup.

use std::io::{self, ErrorKind, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{MAX_EXEC_OUTPUT_BYTES, WardenExec, WardenExecResult};

use super::{AgentConfig, DEFAULT_EXEC_TIMEOUT_MS, DEFAULT_PATH, MAX_EXEC_TIMEOUT_MS};

const READ_BATCH: usize = 16 * 1024;
const EXIT_WAIT_SLICE: Duration = Duration::from_millis(5);
const MAX_ERROR_MESSAGE_BYTES: usize = 512;

const ERRNO_EIO: i32 = -5;
const ERRNO_E2BIG: i32 = -7;
const ERRNO_EINVAL: i32 = -22;
const ERRNO_ETIMEDOUT: i32 = -110;

/// Tracks active execs so session shutdown can kill and wake every running command.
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
            let mut s = ctrl.lock();
            s.cancelled = true;
            if let Some(pgid) = s.pgid {
                platform::kill_group(pgid);
            }
            ctrl.cvar.notify_all();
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
    state: Mutex<ExecState>,
    cvar: Condvar,
}

impl ExecControl {
    fn lock(&self) -> MutexGuard<'_, ExecState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_until<T>(
        &self,
        deadline: Instant,
        max_slice: Option<Duration>,
        mut check: impl FnMut(&mut ExecState) -> Option<Result<T, ExecFail>>,
    ) -> Result<T, ExecFail> {
        let mut s = self.lock();
        loop {
            if s.cancelled {
                return Err(ExecFail::Cancelled);
            }
            if let Some(res) = check(&mut s) {
                return res;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(ExecFail::TimedOut);
            };
            let wait = max_slice.map_or(rem, |m| rem.min(m));
            s = self
                .cvar
                .wait_timeout(s, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

struct ExecState {
    pgid: Option<platform::GroupId>,
    cancelled: bool,
    pipes: [Option<Result<Vec<u8>, ExecFail>>; 2],
}

enum ExecFail {
    Cancelled,
    TimedOut,
    LimitExceeded,
    Io(io::Error),
}

/// Run one validated `WardenExec` request. Returns `None` if cancelled by session shutdown.
pub(super) fn run_exec(
    req: WardenExec,
    config: &AgentConfig,
    active: &ActiveExecs,
) -> Option<WardenExecResult> {
    if req.validate().is_err() {
        return Some(failed(ERRNO_EINVAL, "sandbox exec: invalid arguments"));
    }
    let timeout_ms = req.timeout_ms.unwrap_or(DEFAULT_EXEC_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > MAX_EXEC_TIMEOUT_MS {
        return Some(failed(
            ERRNO_EINVAL,
            format!("sandbox exec: timeout_ms {timeout_ms} outside 1..={MAX_EXEC_TIMEOUT_MS}"),
        ));
    }

    let control = Arc::new(ExecControl {
        state: Mutex::new(ExecState {
            pgid: None,
            cancelled: false,
            pipes: [None, None],
        }),
        cvar: Condvar::new(),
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
        .stderr(Stdio::piped());
    if let Some(wd) = &req.workdir {
        cmd.current_dir(wd);
    }
    platform::set_process_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return Some(failed(io_errno(&err), format!("sandbox exec: {err}"))),
    };

    let pgid = platform::group_id(&child);
    {
        let mut s = control.lock();
        s.pgid = Some(pgid);
        if s.cancelled {
            drop(s);
            terminate_and_reap(&mut child, &control, pgid);
            return None;
        }
    }

    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    thread::scope(|scope| {
        let out_t = spawn_reader(scope, "vivid-exec-stdout", stdout_pipe, &control, 0);
        let err_t = spawn_reader(scope, "vivid-exec-stderr", stderr_pipe, &control, 1);
        let (Ok(out_t), Ok(err_t)) = (out_t, err_t) else {
            terminate_and_reap(&mut child, &control, pgid);
            return Some(failed(
                ERRNO_EIO,
                "sandbox exec: failed to spawn pipe reader",
            ));
        };

        let pipe_res = control.wait_until(deadline, None, |s| {
            if let Some(slot) = s.pipes.iter_mut().find(|p| matches!(p, Some(Err(_)))) {
                return Some(Err(slot.take()?.err()?));
            }
            if s.pipes[0].is_some() && s.pipes[1].is_some() {
                return Some(Ok((s.pipes[0].take()?.ok()?, s.pipes[1].take()?.ok()?)));
            }
            None
        });
        let (stdout, stderr) = match pipe_res {
            Ok(pair) => {
                let _ = out_t.join();
                let _ = err_t.join();
                pair
            }
            Err(reason) => {
                platform::kill_group(pgid);
                let _ = out_t.join();
                let _ = err_t.join();
                terminate_and_reap(&mut child, &control, pgid);
                return fail_to_result(reason);
            }
        };

        let status = match control.wait_until(deadline, Some(EXIT_WAIT_SLICE), |s| {
            match child.try_wait() {
                Ok(Some(st)) => {
                    s.pgid = None;
                    Some(Ok(st))
                }
                Ok(None) => None,
                Err(e) => Some(Err(ExecFail::Io(e))),
            }
        }) {
            Ok(status) => status,
            Err(reason) => {
                terminate_and_reap(&mut child, &control, pgid);
                return fail_to_result(reason);
            }
        };
        Some(WardenExecResult::Exited {
            exit_code: platform::exit_code(status),
            stdout,
            stderr,
        })
    })
}

fn spawn_reader<'scope, R: Read + Send + 'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    name: &str,
    pipe: R,
    control: &Arc<ExecControl>,
    slot: usize,
) -> io::Result<thread::ScopedJoinHandle<'scope, ()>> {
    let ctrl = Arc::clone(control);
    thread::Builder::new()
        .name(name.into())
        .spawn_scoped(scope, move || {
            let res = read_bounded(pipe, MAX_EXEC_OUTPUT_BYTES);
            ctrl.lock().pipes[slot] = Some(res);
            ctrl.cvar.notify_all();
        })
}

fn terminate_and_reap(child: &mut Child, control: &ExecControl, pgid: platform::GroupId) {
    {
        let mut s = control.lock();
        platform::kill_group(s.pgid.unwrap_or(pgid));
        s.pgid = None;
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_bounded<R: Read>(mut pipe: R, limit: usize) -> Result<Vec<u8>, ExecFail> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; READ_BATCH];
    loop {
        match pipe.read(&mut tmp) {
            Ok(0) => return Ok(buf),
            Ok(n) if n > limit.saturating_sub(buf.len()) => return Err(ExecFail::LimitExceeded),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(ExecFail::Io(err)),
        }
    }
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

#[cfg(unix)]
mod platform {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, ExitStatus};

    pub(super) type GroupId = rustix::process::Pid;
    pub(super) fn set_process_group(cmd: &mut Command) {
        cmd.process_group(0);
    }
    pub(super) fn group_id(child: &Child) -> GroupId {
        rustix::process::Pid::from_child(child)
    }
    pub(super) fn kill_group(pgid: GroupId) {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
    pub(super) fn exit_code(status: ExitStatus) -> i32 {
        match (status.code(), status.signal()) {
            (Some(c), _) => c,
            (None, Some(sig)) => 128 + sig,
            (None, None) => -1,
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use std::process::{Child, Command, ExitStatus};

    pub(super) type GroupId = u32;
    pub(super) fn set_process_group(_cmd: &mut Command) {}
    pub(super) fn group_id(child: &Child) -> GroupId {
        child.id()
    }
    pub(super) fn kill_group(_pgid: GroupId) {}
    pub(super) fn exit_code(status: ExitStatus) -> i32 {
        status.code().unwrap_or(-1)
    }
}
