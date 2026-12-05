#![forbid(unsafe_code)]

//! Core `rvisor-worker` state machine, one-round-trip `join`, batched `spawn`
//! with independent per-item replies, fencing, cancellation tombstones,
//! termination routing, drain handling, and exit outbox delivery.

mod console_cache;
mod exec;
mod exec_handle;
mod exit_outbox;
mod fs_proxy;
mod gpu_reconcile;
mod inbound;
mod lifecycle;
mod loops;
mod runtime_io;
mod session;
mod shared;
mod snapshot;
mod spawn;
mod state;

#[cfg(test)]
mod tests;

pub use exec::{EXEC_REPLAY_CACHE_CAPACITY, ExecReplayCache, ExecReplayError};
pub(crate) use session::signal_shutdown;
pub use session::{run, run_with_worker_binary};
pub use shared::WorkerShared;

use crate::bare;
pub(super) use crate::journal::now_unix_ms;
use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rvisor_protocol::{Attempt, HostProbe, JobId, PROTOCOL_VERSION, PlacementEpoch, ProjectId};

use state::WorkerState;

/// Initial retry cadence for unacknowledged `ExitReport` outbox entries.
pub(super) const EXIT_OUTBOX_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Maximum per-entry backoff cap for unacknowledged `ExitReport` outbox entries.
pub(super) const EXIT_OUTBOX_MAX_RETRY_INTERVAL: Duration = Duration::from_secs(4);

/// Maximum number of recently exited job epochs retained in memory for
/// `TerminateStatus::AlreadyExited` replies (entries still in `exit_outbox`
/// are never evicted).
pub(super) const MAX_EXITED_SANDBOXES: usize = 4096;

/// Maximum number of pre-spawn `(JobId, PlacementEpoch)` terminate tombstones
/// retained in memory so a `TerminateRequest` that beats `SpawnBatch` causes
/// the late spawn to be refused with `RefusalReason::Tombstoned` (FIFO-evicted
/// to bound memory against unauthenticated `--listen` peers).
pub(super) const MAX_TERMINATE_TOMBSTONES: usize = 8192;

/// Output kept in total for exited jobs; the oldest consoles are dropped beyond it.
pub(super) const EXITED_CONSOLE_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Maximum UTF-8 byte length persisted for a startup-failure message in
/// `completed_requests`.
pub(super) const MAX_COMPLETED_ERROR_MESSAGE_BYTES: usize = 512;

/// Write timeout applied to the control-plane connection so a stalled peer
/// cannot block shutdown or the outbox flusher indefinitely.
pub(super) const CP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of concurrently handled inbound `--listen` peer connections.
pub(super) const MAX_INBOUND_PEERS: usize = 32;

/// Read/write timeouts applied to accepted inbound `--listen` peer sockets.
pub(super) const INBOUND_PEER_READ_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const INBOUND_PEER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval for the non-blocking inbound listener when idle.
pub(super) const LISTENER_IDLE_POLL: Duration = Duration::from_millis(10);

/// Maximum number of in-flight `LeaseRenewRequest` timestamps retained for
/// exact `correlation_id -> sent_at` matching.
pub(super) const MAX_PENDING_LEASE_RENEWS: usize = 32;

/// Maximum number of concurrent `SnapshotRequest` executions permitted off the
/// control-plane read loop.
pub(super) const MAX_CONCURRENT_SNAPSHOTS: usize = 8;
/// How long a `Stop`/`Move` snapshot waits for the killed sandbox's exit before replying.
pub(super) const STOP_EXIT_WAIT: Duration = Duration::from_secs(10);
/// How long an inbound `TerminateRequest` that rewrote a pending `Moved` exit in
/// `exit_outbox` waits for the scheduler's `ExitAck` before replying.
pub(super) const REWRITTEN_EXIT_ACK_WAIT: Duration = Duration::from_secs(2);

/// Default prefix for per-tenant `--data-namespace` passed to `rvisor-warden`.
pub const DEFAULT_DATA_NAMESPACE_PREFIX: &str = "tenant";

/// Maximum byte length for `--data-namespace-prefix` so `"{prefix}-{u64::MAX}"`
/// (with `"-18446744073709551615"` = 21 bytes) never exceeds `rvisor_worker_data::MAX_NAME_LEN`.
pub const MAX_DATA_NAMESPACE_PREFIX_LEN: usize = rvisor_worker_data::MAX_NAME_LEN - 21;

/// Validate a `--data-namespace-prefix` value.
///
/// Must be non-empty, fit within [`MAX_DATA_NAMESPACE_PREFIX_LEN`], and contain only
/// printable ASCII namespace characters (`[A-Za-z0-9._:/-]`), guaranteeing every
/// formatted `"{prefix}-{tenant_id}"` passes `rvisor-warden`'s `--data-namespace`
/// validation (`DataScope` / `MAX_NAME_LEN`, no NUL bytes).
pub fn validate_data_namespace_prefix(prefix: &str) -> Result<(), String> {
    if prefix.is_empty() {
        return Err("`--data-namespace-prefix` must not be empty".into());
    }
    if prefix.len() > MAX_DATA_NAMESPACE_PREFIX_LEN {
        return Err(format!(
            "`--data-namespace-prefix` length {} exceeds maximum {MAX_DATA_NAMESPACE_PREFIX_LEN} bytes",
            prefix.len()
        ));
    }
    if !prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
    {
        return Err(
            "`--data-namespace-prefix` must contain only ASCII letters, digits, '-', '_', '.', ':', or '/'"
                .into(),
        );
    }
    Ok(())
}

/// Format the per-tenant `--data-namespace` passed to `rvisor-warden`.
///
/// `tenant_id` MUST come from `SpawnItem::tenant_id` (never from the guest spec).
pub fn format_data_namespace(prefix: Option<&str>, tenant_id: ProjectId) -> String {
    let prefix = prefix.unwrap_or(DEFAULT_DATA_NAMESPACE_PREFIX);
    format!("{prefix}-{tenant_id}")
}

/// Which data endpoint `rvisor-worker` wires into `rvisor-warden`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WardenDataEndpoint {
    /// Forward `/run/rvisor/data` to an `rvisor-infra-data` host Unix socket (`--data-socket`).
    DataSocket(PathBuf),
    /// Connect `/run/rvisor/data` to a local `WorkerDataDaemon` relay socket (`--data-worker-socket`).
    DataWorkerSocket(PathBuf),
}

/// Validated worker-wide `/run/rvisor/data` configuration for `JobRuntime::Warden` sandboxes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenDataConfig {
    pub endpoint: WardenDataEndpoint,
    pub namespace_prefix: String,
}

impl WardenDataConfig {
    /// Validate and construct a [`WardenDataConfig`] from worker CLI/config options.
    ///
    /// Fails closed if both `data_socket` and `data_worker_socket` are set, if a configured
    /// socket path is empty, if `namespace_prefix` is set without a data socket, or if
    /// `namespace_prefix` is invalid. Returns `Ok(None)` when neither socket nor prefix is
    /// configured.
    pub fn from_options(
        data_socket: Option<PathBuf>,
        data_worker_socket: Option<PathBuf>,
        namespace_prefix: Option<String>,
    ) -> Result<Option<Self>, String> {
        if let Some(ref prefix) = namespace_prefix {
            validate_data_namespace_prefix(prefix)?;
        }
        match (data_socket, data_worker_socket) {
            (Some(_), Some(_)) => {
                Err("`--data-socket` and `--data-worker-socket` are mutually exclusive".into())
            }
            (Some(path), None) => {
                if path.as_os_str().is_empty() {
                    return Err("`--data-socket` path must not be empty".into());
                }
                Ok(Some(Self {
                    endpoint: WardenDataEndpoint::DataSocket(path),
                    namespace_prefix: namespace_prefix
                        .unwrap_or_else(|| DEFAULT_DATA_NAMESPACE_PREFIX.to_owned()),
                }))
            }
            (None, Some(path)) => {
                if path.as_os_str().is_empty() {
                    return Err("`--data-worker-socket` path must not be empty".into());
                }
                Ok(Some(Self {
                    endpoint: WardenDataEndpoint::DataWorkerSocket(path),
                    namespace_prefix: namespace_prefix
                        .unwrap_or_else(|| DEFAULT_DATA_NAMESPACE_PREFIX.to_owned()),
                }))
            }
            (None, None) => {
                if namespace_prefix.is_some() {
                    return Err("`--data-namespace-prefix` requires `--data-socket` or \
                         `--data-worker-socket`"
                        .into());
                }
                Ok(None)
            }
        }
    }

    /// Format the per-tenant `--data-namespace` for `tenant_id`.
    pub fn namespace_for_tenant(&self, tenant_id: ProjectId) -> String {
        format_data_namespace(Some(&self.namespace_prefix), tenant_id)
    }

    /// Build the exact `rvisor-warden` CLI flags for `tenant_id`.
    pub fn to_warden_args(&self, tenant_id: ProjectId) -> Vec<String> {
        let (flag, path) = match &self.endpoint {
            WardenDataEndpoint::DataSocket(p) => ("--data-socket", p),
            WardenDataEndpoint::DataWorkerSocket(p) => ("--data-worker-socket", p),
        };
        vec![
            flag.to_owned(),
            path.to_string_lossy().into_owned(),
            "--data-namespace".to_owned(),
            self.namespace_for_tenant(tenant_id),
        ]
    }
}

/// Build `rvisor-warden` CLI arguments for `/run/rvisor/data` isolation.
///
/// Returns an empty `Vec` when neither `data_socket` nor `data_worker_socket` is set.
/// Rejects mutually exclusive sockets, empty socket paths, and invalid namespace prefixes.
/// `tenant_id` MUST come from `SpawnItem::tenant_id` (never from the guest spec).
pub fn warden_data_args(
    data_socket: Option<&Path>,
    data_worker_socket: Option<&Path>,
    namespace_prefix: Option<&str>,
    tenant_id: ProjectId,
) -> Result<Vec<String>, String> {
    let cfg = WardenDataConfig::from_options(
        data_socket.map(Path::to_path_buf),
        data_worker_socket.map(Path::to_path_buf),
        namespace_prefix.map(str::to_owned),
    )?;
    Ok(cfg.map(|c| c.to_warden_args(tenant_id)).unwrap_or_default())
}

/// Wire protocol version used to frame `JoinRequest`.
///
/// Always [`PROTOCOL_VERSION`]; every `JoinRequest` carries `tunnel_addr` and `gpu_classes`.
pub const fn join_request_frame_version(_probe: &HostProbe) -> u16 {
    PROTOCOL_VERSION
}

/// Measured phase timings for the one-round-trip worker `join` path.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct JoinTrace {
    pub probe_us: u64,
    pub bind_us: u64,
    pub connect_us: u64,
    pub join_rtt_us: u64,
    pub total_us: u64,
}

/// Summary of executing spot reclaim drain across all live sandboxes on a worker.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ReclaimDrainReport {
    /// Total number of live sandboxes present when reclaim drain began.
    pub total_jobs: usize,
    /// Sandboxes checkpointed cleanly (`Move`/`Stop`) during reclaim drain.
    pub checkpointed: usize,
    /// Sandboxes terminated immediately because they were non-checkpointable or
    /// had [`PreemptionOutcome::Terminate`].
    pub terminated: usize,
    /// Initially checkpointable sandboxes that fell back to `Terminate` after a
    /// `NotCheckpointable` refusal or snapshot execution failure.
    pub fallback_terminated: usize,
    /// Sandboxes neither checkpointed nor terminated (invariant: always `0`).
    pub unaccounted_jobs: usize,
}

pub(super) fn sandbox_paths(
    dir: &Path,
    job_id: JobId,
    attempt: Attempt,
    epoch: PlacementEpoch,
) -> (PathBuf, PathBuf) {
    let tag = format!(
        "{:x}-{:x}-{:x}-{:x}",
        job_id.shard, job_id.sequence, attempt.0, epoch.0
    );
    (
        dir.join(format!("s-{tag}.sock")),
        dir.join(format!("s-{tag}.exit")),
    )
}

fn is_job_dir_name(name: &str) -> bool {
    let Some(tag) = name.strip_prefix("s-").and_then(|s| s.strip_suffix(".d")) else {
        return false;
    };
    let mut fields = tag.split('-');
    // Hex widths of the shard, sequence, attempt and placement epoch.
    [4, 16, 8, 16].into_iter().all(|width| {
        fields.next().is_some_and(|field| {
            !field.is_empty()
                && field.len() <= width
                && (field == "0" || !field.starts_with('0'))
                && field
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }) && fields.next().is_none()
}

fn remove_inactive_job_dirs(dir: &Path, state: &WorkerState) {
    let active: HashSet<_> = state
        .sandboxes
        .values()
        .map(|job| {
            let r = &job.record;
            bare::job_dir(&sandbox_paths(dir, r.job_id, r.attempt, r.epoch).1)
        })
        .collect();
    let entries = match fs::read_dir(dir).and_then(Iterator::collect::<io::Result<Vec<_>>>) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!(
                "rvisor-worker: job directories in {} are not swept: {err}",
                dir.display()
            );
            return;
        }
    };
    for entry in entries {
        let path = entry.path();
        if entry.file_name().to_str().is_some_and(is_job_dir_name)
            && !active.contains(&path)
            && fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir())
        {
            remove_job_dir(&path);
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MountIdentity {
    dev_major: u32,
    dev_minor: u32,
    mnt_id: Option<u64>,
}

#[cfg(target_os = "linux")]
fn statx_mount_identity(stx: &rustix::fs::Statx) -> MountIdentity {
    let mnt_id = if stx.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() != 0 {
        Some(stx.stx_mnt_id)
    } else {
        None
    };
    MountIdentity {
        dev_major: stx.stx_dev_major,
        dev_minor: stx.stx_dev_minor,
        mnt_id,
    }
}

#[cfg(target_os = "linux")]
fn remove_dir_same_mount_with<F>(
    dir: &Path,
    log: &mut impl Write,
    is_mount_override: &F,
) -> io::Result<bool>
where
    F: Fn(&Path) -> bool,
{
    use rustix::fs::{
        AtFlags, CWD, Dir, FileType, Mode, OFlags, StatxFlags, openat, statx, unlinkat,
    };
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    fn map_err(err: rustix::io::Errno) -> io::Error {
        io::Error::from_raw_os_error(err.raw_os_error())
    }

    let Some(parent_path) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path has no parent",
        ));
    };
    let Some(dir_name) = dir.file_name() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path has no file name",
        ));
    };

    let parent_fd = match openat(
        CWD,
        parent_path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            let io_err = map_err(err);
            return if io_err.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(io_err)
            };
        }
    };
    let parent_stx = statx(
        &parent_fd,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    )
    .map_err(map_err)?;
    let root_mount = statx_mount_identity(&parent_stx);

    let dir_stx = match statx(
        &parent_fd,
        dir_name,
        AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    ) {
        Ok(stx) => stx,
        Err(err) => {
            let io_err = map_err(err);
            return if io_err.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(io_err)
            };
        }
    };
    if FileType::from_raw_mode(dir_stx.stx_mode.into()) != FileType::Directory {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path is not a directory",
        ));
    }
    if statx_mount_identity(&dir_stx) != root_mount || is_mount_override(dir) {
        let _ = writeln!(
            log,
            "rvisor-worker: leaving job directory {} untouched because it crosses a mount boundary",
            dir.display()
        );
        return Ok(true);
    }

    let dir_fd = match openat(
        &parent_fd,
        dir_name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            let io_err = map_err(err);
            return if io_err.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(io_err)
            };
        }
    };
    let opened_stx = statx(
        &dir_fd,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::TYPE | StatxFlags::MNT_ID,
    )
    .map_err(map_err)?;
    if statx_mount_identity(&opened_stx) != root_mount || is_mount_override(dir) {
        let _ = writeln!(
            log,
            "rvisor-worker: leaving job directory {} untouched because it crosses a mount boundary",
            dir.display()
        );
        return Ok(true);
    }

    #[allow(clippy::too_many_arguments)]
    fn clean_dir_fd<F: Fn(&Path) -> bool>(
        dir_fd: &rustix::fd::OwnedFd,
        dir_path: &Path,
        root_mount: MountIdentity,
        log: &mut impl Write,
        is_mount_override: &F,
    ) -> io::Result<bool> {
        let mut names = Vec::new();
        {
            let mut entries = Dir::read_from(dir_fd).map_err(map_err)?;
            for entry in &mut entries {
                let entry = entry.map_err(map_err)?;
                let raw = entry.file_name().to_bytes();
                if raw == b"." || raw == b".." {
                    continue;
                }
                names.push(raw.to_vec());
            }
        }

        let mut left_any = false;
        let mut first_err: Option<io::Error> = None;
        for raw_name in names {
            let os_name = OsStr::from_bytes(&raw_name);
            let child_path = dir_path.join(os_name);
            let stx = match statx(
                dir_fd,
                os_name,
                AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
                StatxFlags::TYPE | StatxFlags::MNT_ID,
            ) {
                Ok(stx) => stx,
                Err(err) => {
                    let io_err = map_err(err);
                    if io_err.kind() != ErrorKind::NotFound {
                        left_any = true;
                        first_err.get_or_insert(io_err);
                    }
                    continue;
                }
            };

            if FileType::from_raw_mode(stx.stx_mode.into()) == FileType::Directory {
                if statx_mount_identity(&stx) != root_mount || is_mount_override(&child_path) {
                    let _ = writeln!(
                        log,
                        "rvisor-worker: leaving mounted directory {} untouched while removing job directory",
                        child_path.display()
                    );
                    left_any = true;
                    continue;
                }
                let child_fd = match openat(
                    dir_fd,
                    os_name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Ok(fd) => fd,
                    Err(err) => {
                        let io_err = map_err(err);
                        if io_err.kind() != ErrorKind::NotFound {
                            left_any = true;
                            first_err.get_or_insert(io_err);
                        }
                        continue;
                    }
                };
                let child_opened = match statx(
                    &child_fd,
                    "",
                    AtFlags::EMPTY_PATH,
                    StatxFlags::TYPE | StatxFlags::MNT_ID,
                ) {
                    Ok(stx) => stx,
                    Err(err) => {
                        left_any = true;
                        first_err.get_or_insert(map_err(err));
                        continue;
                    }
                };
                if statx_mount_identity(&child_opened) != root_mount
                    || is_mount_override(&child_path)
                {
                    let _ = writeln!(
                        log,
                        "rvisor-worker: leaving mounted directory {} untouched while removing job directory",
                        child_path.display()
                    );
                    left_any = true;
                    continue;
                }
                match clean_dir_fd(&child_fd, &child_path, root_mount, log, is_mount_override) {
                    Ok(true) => {
                        left_any = true;
                    }
                    Ok(false) => {
                        drop(child_fd);
                        if let Err(err) = unlinkat(dir_fd, os_name, AtFlags::REMOVEDIR) {
                            let io_err = map_err(err);
                            if io_err.kind() != ErrorKind::NotFound {
                                left_any = true;
                                first_err.get_or_insert(io_err);
                            }
                        }
                    }
                    Err(err) => {
                        left_any = true;
                        first_err.get_or_insert(err);
                    }
                }
            } else if let Err(err) = unlinkat(dir_fd, os_name, AtFlags::empty()) {
                let io_err = map_err(err);
                if io_err.kind() != ErrorKind::NotFound {
                    left_any = true;
                    first_err.get_or_insert(io_err);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(left_any)
    }

    let left_any = clean_dir_fd(&dir_fd, dir, root_mount, log, is_mount_override)?;
    drop(dir_fd);
    if !left_any && let Err(err) = unlinkat(&parent_fd, dir_name, AtFlags::REMOVEDIR) {
        let io_err = map_err(err);
        if io_err.kind() != ErrorKind::NotFound {
            return Err(io_err);
        }
    }
    Ok(left_any)
}

#[cfg(not(target_os = "linux"))]
fn remove_dir_same_mount_with<F>(
    dir: &Path,
    log: &mut impl Write,
    is_mount_override: &F,
) -> io::Result<bool>
where
    F: Fn(&Path) -> bool,
{
    use std::os::unix::fs::MetadataExt;

    let Some(parent_path) = dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path has no parent",
        ));
    };
    let parent_dev = match fs::symlink_metadata(parent_path) {
        Ok(m) => m.dev(),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !dir_meta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "job directory path is not a directory",
        ));
    }
    if dir_meta.dev() != parent_dev || is_mount_override(dir) {
        let _ = writeln!(
            log,
            "rvisor-worker: leaving job directory {} untouched because it crosses a mount boundary",
            dir.display()
        );
        return Ok(true);
    }

    fn clean_dir_path<F: Fn(&Path) -> bool>(
        dir_path: &Path,
        root_dev: u64,
        log: &mut impl Write,
        is_mount_override: &F,
    ) -> io::Result<bool> {
        let mut left_any = false;
        let mut first_err: Option<io::Error> = None;
        for entry in fs::read_dir(dir_path)? {
            let entry = entry?;
            let child_path = entry.path();
            let meta = match fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    left_any = true;
                    first_err.get_or_insert(err);
                    continue;
                }
            };
            if meta.file_type().is_dir() {
                if meta.dev() != root_dev || is_mount_override(&child_path) {
                    let _ = writeln!(
                        log,
                        "rvisor-worker: leaving mounted directory {} untouched while removing job directory",
                        child_path.display()
                    );
                    left_any = true;
                    continue;
                }
                match clean_dir_path(&child_path, root_dev, log, is_mount_override) {
                    Ok(true) => left_any = true,
                    Ok(false) => {
                        if let Err(err) = fs::remove_dir(&child_path)
                            && err.kind() != ErrorKind::NotFound
                        {
                            left_any = true;
                            first_err.get_or_insert(err);
                        }
                    }
                    Err(err) => {
                        left_any = true;
                        first_err.get_or_insert(err);
                    }
                }
            } else if let Err(err) = fs::remove_file(&child_path)
                && err.kind() != ErrorKind::NotFound
            {
                left_any = true;
                first_err.get_or_insert(err);
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(left_any)
    }

    let left_any = clean_dir_path(dir, parent_dev, log, is_mount_override)?;
    if !left_any
        && let Err(err) = fs::remove_dir(dir)
        && err.kind() != ErrorKind::NotFound
    {
        return Err(err);
    }
    Ok(left_any)
}

/// Remove a job directory without descending into symlinks or across mount boundaries (#2552).
///
/// Compares the device (and on Linux `statx` `mnt_id`, catching same-filesystem bind mounts)
/// of `dir` against its parent and of each subdirectory against `dir`, logging anything left
/// behind instead of emptying a mounted filesystem.
pub(crate) fn remove_job_dir(dir: &Path) {
    let mut stderr = io::stderr();
    if let Err(err) = remove_dir_same_mount_with(dir, &mut stderr, &|_| false)
        && err.kind() != ErrorKind::NotFound
    {
        eprintln!(
            "rvisor-worker: failed to remove job directory {}: {err}",
            dir.display()
        );
    }
}

/// Raise the process's `RLIMIT_NOFILE` soft limit up to its hard limit so the
/// worker can hold console pipes, sockets, and per-attempt cgroup series
/// descriptors (up to 3 per live attempt) for many concurrent sandboxes.
/// Best-effort: logs a warning and continues if raising is denied.
#[cfg(target_os = "linux")]
pub(super) fn raise_nofile_soft_limit_to_hard() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let current = getrlimit(Resource::Nofile);
    if current.current == current.maximum {
        return;
    }
    let desired = Rlimit {
        current: current.maximum,
        maximum: current.maximum,
    };
    if let Err(err) = setrlimit(Resource::Nofile, desired) {
        eprintln!(
            "rvisor-worker: warning: failed to raise RLIMIT_NOFILE soft limit from {:?} to {:?}: {err}",
            current.current, current.maximum
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn raise_nofile_soft_limit_to_hard() {}

pub(super) fn bind_tcp_fast(addr: &str) -> io::Result<TcpListener> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpListener::bind(sock)
    } else {
        TcpListener::bind(addr)
    }
}

pub(super) fn connect_tcp_fast(addr: &str) -> io::Result<TcpStream> {
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        TcpStream::connect(sock)
    } else {
        TcpStream::connect(addr)
    }
}

pub(super) fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

pub(super) fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}
