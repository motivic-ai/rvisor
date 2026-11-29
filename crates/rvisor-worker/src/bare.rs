#![forbid(unsafe_code)]

//! The `bare` runtime: the per-job supervisor process the worker starts in place of a warden.
//!
//! It speaks the warden control protocol on its socket, so the worker spawns, renews, terminates,
//! re-attaches and journals a bare job exactly as it does a warden, and it fences the job itself
//! when its lease runs out. The job's executable is started through a trampoline (this binary
//! again, `--exec`) that arms `PR_SET_PDEATHSIG` before `exec`, so the job dies with its
//! supervisor however the supervisor dies.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getppid, kill_process_group,
    set_parent_process_death_signal, waitid,
};
use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_protocol::{BlobClass, ExitReason, ExitRecord, RECORD_VERSION, WardenStartColdBoot};
use rvisor_warden_control::{ControlCommand, ExitJournal, WardenControlServer, WardenTerminate};

use crate::journal::now_unix_ms;

const POLL: Duration = Duration::from_millis(20);
const EXITED_FLUSH_WAIT: Duration = Duration::from_millis(500);
const EXE_NAME: &str = ".rvisor-bare-exe";
const SIGKILL: i32 = 9;

/// Directory a bare job runs in, beside its exit journal. Removed once its exit is journalled.
pub(crate) fn job_dir(exit_journal_path: &Path) -> PathBuf {
    exit_journal_path.with_extension("d")
}

/// Entry point of `rvisor-worker --personality bare`.
pub fn run_bare_main(args: &[String]) -> i32 {
    let result = if args.first().is_some_and(|a| a == "--exec") {
        run_exec(&args[1..])
    } else {
        run_supervisor(args)
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("rvisor-worker bare: {err}");
            1
        }
    }
}

struct SupervisorArgs {
    control_socket: PathBuf,
    blob_dir: PathBuf,
    exit_journal: PathBuf,
    job_dir: PathBuf,
}

fn parse_supervisor_args(args: &[String]) -> Result<SupervisorArgs, String> {
    let (mut sock, mut blob, mut journal, mut dir) = (None, None, None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let slot = match flag.as_str() {
            "--control-socket" => &mut sock,
            "--blob-dir" => &mut blob,
            "--exit-journal" => &mut journal,
            "--job-dir" => &mut dir,
            other => return Err(format!("unknown argument `{other}`")),
        };
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} requires a value"))?;
        *slot = Some(PathBuf::from(value));
    }
    let need = |v: Option<PathBuf>, flag: &str| v.ok_or_else(|| format!("{flag} is required"));
    Ok(SupervisorArgs {
        control_socket: need(sock, "--control-socket")?,
        blob_dir: need(blob, "--blob-dir")?,
        exit_journal: need(journal, "--exit-journal")?,
        job_dir: need(dir, "--job-dir")?,
    })
}

fn run_supervisor(args: &[String]) -> Result<(), String> {
    let args = parse_supervisor_args(args)?;
    let server = WardenControlServer::bind(&args.control_socket).map_err(|e| e.to_string())?;

    let (start, mut child) = loop {
        match server.recv_command_timeout(POLL * 5) {
            Ok(Some(ControlCommand::StartColdBoot(req))) => match launch(&args, &req) {
                Ok(child) => break (req, child),
                Err(msg) => {
                    eprintln!("rvisor-worker bare: start failed: {msg}");
                    let _ = server.notify_start_failed(-1, msg);
                }
            },
            Ok(Some(ControlCommand::Terminate(_))) | Err(_) => return Ok(()),
            Ok(_) => {}
        }
    };
    if let Err(err) = server.notify_ready() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err.to_string());
    }

    let (status, forced) = supervise(&server, &mut child).map_err(|e| e.to_string())?;
    let record = exit_record(&start, status, forced);
    let journaled = ExitJournal::write_atomic(&args.exit_journal, &record);
    let _ = server.notify_exited(record);
    let flush_deadline = Instant::now() + EXITED_FLUSH_WAIT;
    while server.connected_clients() > 0 && Instant::now() < flush_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    server.shutdown();
    journaled.map_err(|e| e.to_string())
}

/// Wait for the job to exit, delivering `Terminate` (SIGTERM, then SIGKILL after the grace) and
/// killing it once the lease fence passes. Signals go to the job's process group, and the group
/// is killed once its leader exits, before the leader is reaped so its pid still names the
/// group. Returns the status and whether the job was killed.
fn supervise(
    server: &WardenControlServer,
    child: &mut Child,
) -> std::io::Result<(ExitStatus, bool)> {
    let group = Pid::from_child(child);
    let signal = |sig| {
        let _ = kill_process_group(group, sig);
    };
    let mut sigterm_sent = false;
    let mut kill_at: Option<Instant> = None;
    let mut forced = false;
    loop {
        let exited = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        if waitid(WaitId::Pid(group), exited)?.is_some() {
            signal(Signal::KILL);
            return Ok((child.wait()?, forced));
        }
        let now = Instant::now();
        if !forced
            && (kill_at.is_some_and(|at| now >= at)
                || server.lease_fence().is_some_and(|f| f.is_expired_at(now)))
        {
            forced = true;
            signal(Signal::KILL);
        }
        match server.recv_command_timeout(POLL) {
            Ok(Some(ControlCommand::Terminate(WardenTerminate { grace_ms }))) if !forced => {
                if grace_ms == 0 {
                    forced = true;
                    signal(Signal::KILL);
                } else {
                    if !sigterm_sent {
                        sigterm_sent = true;
                        signal(Signal::TERM);
                    }
                    let at = Instant::now() + Duration::from_millis(u64::from(grace_ms));
                    kill_at = Some(kill_at.map_or(at, |old| old.min(at)));
                }
            }
            Ok(_) => {}
            Err(_) => thread::sleep(POLL),
        }
    }
}

fn exit_record(start: &WardenStartColdBoot, status: ExitStatus, forced: bool) -> ExitRecord {
    let (reason, exit_code) = match (status.code(), status.signal()) {
        (Some(code), _) => (ExitReason::Exited, code),
        (None, Some(SIGKILL)) if forced => (ExitReason::Killed, SIGKILL),
        (None, Some(sig)) => (ExitReason::Signaled, sig),
        (None, None) => (ExitReason::Failed, -1),
    };
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: start.job_id,
        reason,
        worker_id: start.worker_id,
        epoch: start.epoch,
        attempt: start.attempt,
        exit_code,
        exited_at_unix_ms: now_unix_ms(),
    }
}

/// Materialise the job's executable from its spec blob into the job directory and start it
/// through the trampoline, with only the spec's environment and the job directory as its cwd.
fn launch(args: &SupervisorArgs, start: &WardenStartColdBoot) -> Result<Child, String> {
    let store = LocalDirStore::open(&args.blob_dir).map_err(|e| format!("blob dir: {e}"))?;
    let spec = store
        .get_cold_boot_spec(&start.spec_blob)
        .map_err(|e| format!("spec blob: {e}"))?;
    if spec.image.tag.class() != BlobClass::Data {
        return Err("a bare job's image must be a data blob holding its executable".into());
    }
    let exe_bytes = store
        .get_verified(&spec.image)
        .map_err(|e| format!("image blob: {e}"))?;
    let mut env = Vec::with_capacity(spec.env.len());
    for entry in &spec.env {
        let kv = entry
            .split_once('=')
            .ok_or_else(|| format!("env entry `{entry}` is not KEY=VALUE"))?;
        env.push(kv);
    }

    fs::create_dir_all(&args.job_dir).map_err(|e| format!("job dir: {e}"))?;
    let exe = args.job_dir.join(EXE_NAME);
    fs::write(&exe, &exe_bytes).map_err(|e| format!("write executable: {e}"))?;
    fs::set_permissions(&exe, Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod executable: {e}"))?;

    let me = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    Command::new(me)
        .args(["--personality", "bare", "--exec"])
        .arg(&exe)
        .arg(std::process::id().to_string())
        .arg("--")
        .args(&spec.argv)
        .env_clear()
        .envs(env)
        .current_dir(&args.job_dir)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))
}

/// Trampoline: `--exec <path> <supervisor-pid> -- [argv...]`. Arms the parent-death signal, then
/// replaces itself with the job so the job keeps this PID and the supervisor's `Child`.
fn run_exec(args: &[String]) -> Result<(), String> {
    let [exe, parent, dashdash, argv @ ..] = args else {
        return Err("usage: --exec <path> <supervisor-pid> -- [argv...]".into());
    };
    if dashdash != "--" {
        return Err("usage: --exec <path> <supervisor-pid> -- [argv...]".into());
    }
    set_parent_process_death_signal(Some(Signal::KILL)).map_err(|e| e.to_string())?;
    let parent: i32 = parent
        .parse()
        .map_err(|_| format!("invalid pid `{parent}`"))?;
    if Pid::as_raw(getppid()) != parent {
        return Err("supervisor exited before the job started".into());
    }
    let mut cmd = Command::new(exe);
    if let Some((arg0, rest)) = argv.split_first() {
        cmd.arg0(arg0).args(rest);
    }
    Err(format!("exec {exe}: {}", cmd.exec()))
}
