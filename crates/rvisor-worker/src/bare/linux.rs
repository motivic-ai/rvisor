//! Linux per-job supervisors (`bare` and `image-build`) and the `bare` exec trampoline.
//! Linux only: `PR_SET_PDEATHSIG` has no portable equivalent and both supervisors share
//! the same control-socket lifecycle.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getppid, kill_process_group,
    set_parent_process_death_signal, waitid,
};
use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_image::BuildCacheStore;
use rvisor_infra_registry::ManifestRegistry;
use rvisor_protocol::{
    BlobClass, ExitReason, ExitRecord, ProjectId, RECORD_VERSION, RuntimeStartColdBoot,
};
use rvisor_warden_control::{ControlCommand, ExitJournal, RuntimeTerminate, WardenControlServer};

use crate::image_build::{
    ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, ImageBuildOutcome,
    NamedRegistryBaseResolver,
};
use crate::journal::now_unix_ms;

const POLL: Duration = Duration::from_millis(20);
const EXITED_FLUSH_WAIT: Duration = Duration::from_millis(500);
const EXE_NAME: &str = ".rvisor-bare-exe";
const SIGKILL: i32 = 9;

pub(super) fn run(args: &[String]) -> Result<(), String> {
    if args.first().is_some_and(|a| a == "--exec") {
        run_exec(&args[1..])
    } else {
        run_bare_supervisor(args)
    }
}

pub(super) fn run_image_build(args: &[String]) -> Result<(), String> {
    run_image_build_supervisor(args)
}

#[derive(Debug)]
struct SupervisorArgs {
    control_socket: PathBuf,
    blob_dir: PathBuf,
    exit_journal: PathBuf,
    job_dir: PathBuf,
    build_cache_dir: Option<PathBuf>,
    registry_dir: Option<PathBuf>,
    tenant_id: ProjectId,
}

fn parse_supervisor_args(args: &[String]) -> Result<SupervisorArgs, String> {
    let (mut sock, mut blob, mut journal, mut dir) = (None, None, None, None);
    let (mut build_cache_dir, mut registry_dir) = (None, None);
    let mut tenant_id: ProjectId = 0;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} requires a value"));
        match flag.as_str() {
            "--control-socket" => sock = Some(PathBuf::from(value()?)),
            "--blob-dir" => blob = Some(PathBuf::from(value()?)),
            "--exit-journal" => journal = Some(PathBuf::from(value()?)),
            "--job-dir" => dir = Some(PathBuf::from(value()?)),
            "--build-cache-dir" => build_cache_dir = Some(PathBuf::from(value()?)),
            "--registry-dir" => registry_dir = Some(PathBuf::from(value()?)),
            "--tenant-id" => {
                let raw = value()?;
                tenant_id = raw
                    .parse::<ProjectId>()
                    .map_err(|e| format!("invalid --tenant-id `{raw}`: {e}"))?;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let need = |v: Option<PathBuf>, flag: &str| v.ok_or_else(|| format!("{flag} is required"));
    Ok(SupervisorArgs {
        control_socket: need(sock, "--control-socket")?,
        blob_dir: need(blob, "--blob-dir")?,
        exit_journal: need(journal, "--exit-journal")?,
        job_dir: need(dir, "--job-dir")?,
        build_cache_dir,
        registry_dir,
        tenant_id,
    })
}

/// Wait for `StartColdBoot` on `server` and invoke `start_fn` to initialize the job.
/// Returns `None` if the worker terminated or disconnected before a job started.
fn await_start<T>(
    server: &WardenControlServer,
    role: &str,
    mut start_fn: impl FnMut(&RuntimeStartColdBoot) -> Result<T, String>,
) -> Option<(RuntimeStartColdBoot, T)> {
    loop {
        match server.recv_command_timeout(POLL * 5) {
            Ok(Some(ControlCommand::StartColdBoot(req))) => match start_fn(&req) {
                Ok(started) => return Some((req, started)),
                Err(msg) => {
                    eprintln!("rvisor-worker {role}: start failed: {msg}");
                    let _ = server.notify_start_failed(-1, msg);
                }
            },
            Ok(Some(ControlCommand::Terminate(_))) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// Atomically journal `record`, notify connected control clients, flush briefly, and shut down.
fn finish_exit(
    server: WardenControlServer,
    exit_journal: &Path,
    record: ExitRecord,
) -> Result<(), String> {
    let journaled = ExitJournal::write_atomic(exit_journal, &record);
    let _ = server.notify_exited(record);
    let flush_deadline = Instant::now() + EXITED_FLUSH_WAIT;
    while server.connected_clients() > 0 && Instant::now() < flush_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    server.shutdown();
    journaled.map_err(|e| e.to_string())
}

fn run_bare_supervisor(args: &[String]) -> Result<(), String> {
    let args = parse_supervisor_args(args)?;
    let server = WardenControlServer::bind(&args.control_socket).map_err(|e| e.to_string())?;

    let Some((start, mut child)) = await_start(&server, "bare", |req| launch(&args, req)) else {
        return Ok(());
    };
    if let Err(err) = server.notify_ready() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err.to_string());
    }

    let (status, forced) = supervise(&server, &mut child).map_err(|e| e.to_string())?;
    let record = exit_record(&start, status, forced);
    finish_exit(server, &args.exit_journal, record)
}

enum BuildSuperviseOutcome {
    Completed(Result<ImageBuildOutcome, ImageBuildError>),
    FencedOrKilled,
}

fn run_image_build_supervisor(args: &[String]) -> Result<(), String> {
    let args = parse_supervisor_args(args)?;
    let server = WardenControlServer::bind(&args.control_socket).map_err(|e| e.to_string())?;

    let Some((start, (rx, cancel))) =
        await_start(&server, "image-build", |req| launch_image_build(&args, req))
    else {
        return Ok(());
    };
    if let Err(err) = server.notify_ready() {
        cancel.store(true, Ordering::Release);
        return Err(err.to_string());
    }

    let outcome = supervise_image_build(&server, &rx, &cancel);
    let record = match outcome {
        BuildSuperviseOutcome::Completed(Ok(build_outcome)) => {
            if cancel.load(Ordering::Acquire)
                || server
                    .lease_fence()
                    .is_some_and(|f| f.is_expired_at(Instant::now()))
            {
                ImageBuildError::Cancelled.to_exit_record(
                    start.job_id,
                    start.worker_id,
                    start.epoch,
                    start.attempt,
                    now_unix_ms(),
                )
            } else if let Err(err) =
                super::write_result_atomic(&args.job_dir, build_outcome.receipt_id)
            {
                eprintln!("rvisor-worker image-build: write result failed: {err}");
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason: ExitReason::Failed,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code: 1,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                }
            } else {
                build_outcome.to_exit_record(
                    start.worker_id,
                    start.epoch,
                    start.attempt,
                    now_unix_ms(),
                )
            }
        }
        BuildSuperviseOutcome::Completed(Err(err)) => err.to_exit_record(
            start.job_id,
            start.worker_id,
            start.epoch,
            start.attempt,
            now_unix_ms(),
        ),
        BuildSuperviseOutcome::FencedOrKilled => ImageBuildError::Cancelled.to_exit_record(
            start.job_id,
            start.worker_id,
            start.epoch,
            start.attempt,
            now_unix_ms(),
        ),
    };
    finish_exit(server, &args.exit_journal, record)
}

fn default_build_cache_dir(blob_dir: &Path) -> PathBuf {
    blob_dir.join("build-cache")
}

fn default_registry_dir(blob_dir: &Path) -> PathBuf {
    blob_dir.join("registry")
}

fn build_image_build_runner(
    args: &SupervisorArgs,
    store: Arc<dyn BlobStore>,
) -> Result<ImageBuildJobRunner, String> {
    let cache_dir = args
        .build_cache_dir
        .clone()
        .unwrap_or_else(|| default_build_cache_dir(&args.blob_dir));
    let cache_store = BuildCacheStore::open(&cache_dir)
        .map_err(|e| format!("build cache dir `{}`: {e}", cache_dir.display()))?;

    let mut runner = ImageBuildJobRunner::new(store, ImageBuildConfig::new())
        .with_cache_store(Arc::new(cache_store));

    let registry_dir = match &args.registry_dir {
        Some(dir) => Some(dir.clone()),
        None => {
            let candidate = default_registry_dir(&args.blob_dir);
            candidate.is_dir().then_some(candidate)
        }
    };
    if let Some(dir) = registry_dir {
        let registry = ManifestRegistry::open(&dir)
            .map_err(|e| format!("registry dir `{}`: {e}", dir.display()))?;
        let resolver = NamedRegistryBaseResolver::new(Arc::new(registry), args.tenant_id);
        runner = runner.with_base_resolver(Arc::new(resolver));
    }

    Ok(runner)
}

/// Run the image build directly against the worker's shared blob store (no per-build step
/// store) so step images can be reused across workers; blobs of a failed build remain
/// unreferenced and are left to collection.
#[allow(clippy::type_complexity)]
fn launch_image_build(
    args: &SupervisorArgs,
    start: &RuntimeStartColdBoot,
) -> Result<
    (
        mpsc::Receiver<Result<ImageBuildOutcome, ImageBuildError>>,
        Arc<AtomicBool>,
    ),
    String,
> {
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&args.blob_dir).map_err(|e| format!("blob dir: {e}"))?);
    let runner = build_image_build_runner(args, store)?;
    fs::create_dir_all(&args.job_dir).map_err(|e| format!("job dir: {e}"))?;
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let job_id = start.job_id;
    let spec_blob = start.spec_blob;
    let tenant_id = args.tenant_id;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("imgbuild-{}-{}", job_id.shard, job_id.sequence))
        .spawn(move || {
            let _ =
                tx.send(runner.execute_job_for_tenant(job_id, tenant_id, spec_blob, cancel_thread));
        })
        .map_err(|e| format!("spawn build thread: {e}"))?;
    Ok((rx, cancel))
}

fn supervise_image_build(
    server: &WardenControlServer,
    rx: &mpsc::Receiver<Result<ImageBuildOutcome, ImageBuildError>>,
    cancel: &AtomicBool,
) -> BuildSuperviseOutcome {
    let mut kill_at: Option<Instant> = None;
    loop {
        match rx.try_recv() {
            Ok(res) => return BuildSuperviseOutcome::Completed(res),
            Err(mpsc::TryRecvError::Disconnected) => {
                return BuildSuperviseOutcome::Completed(Err(ImageBuildError::Execution(
                    rvisor_image::ImageError::BuildPlan("image build worker thread exited".into()),
                )));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let now = Instant::now();
        if kill_at.is_some_and(|at| now >= at)
            || server.lease_fence().is_some_and(|f| f.is_expired_at(now))
        {
            cancel.store(true, Ordering::Release);
            return BuildSuperviseOutcome::FencedOrKilled;
        }
        let wait = match kill_at {
            Some(at) => POLL.min(at.saturating_duration_since(now)),
            None => POLL,
        };
        match server.recv_command_timeout(wait) {
            Ok(Some(ControlCommand::Terminate(RuntimeTerminate { grace_ms }))) => {
                cancel.store(true, Ordering::Release);
                if grace_ms == 0 {
                    return BuildSuperviseOutcome::FencedOrKilled;
                }
                let at = Instant::now() + Duration::from_millis(u64::from(grace_ms));
                kill_at = Some(kill_at.map_or(at, |old| old.min(at)));
            }
            Ok(_) => {}
            Err(_) => thread::sleep(wait),
        }
    }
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
            Ok(Some(ControlCommand::Terminate(RuntimeTerminate { grace_ms }))) if !forced => {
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

fn exit_record(start: &RuntimeStartColdBoot, status: ExitStatus, forced: bool) -> ExitRecord {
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
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

/// Materialise the job's executable from its spec blob into the job directory and start it
/// through the trampoline, with only the spec's environment and the job directory as its cwd.
fn launch(args: &SupervisorArgs, start: &RuntimeStartColdBoot) -> Result<Child, String> {
    let store = LocalDirStore::open(&args.blob_dir).map_err(|e| format!("blob dir: {e}"))?;
    let spec = store
        .get_cold_boot_spec(&start.spec_blob)
        .map_err(|e| format!("spec blob: {e}"))?;
    let mut unapplied = spec.options.set_names();
    if spec.tty {
        unapplied.insert(0, "tty");
    }
    if !unapplied.is_empty() {
        return Err(format!(
            "a bare job cannot apply these spec settings: {}",
            unapplied.join(", ")
        ));
    }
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

#[cfg(test)]
#[path = "linux_test.rs"]
mod tests;
