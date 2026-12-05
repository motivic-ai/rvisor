//! Command-line argument parsing for `rvisor-warden`.
//!
//! Supports three execution modes:
//! 1. Control-socket supervision mode (worker / Gate G1 contract):
//!    `rvisor-warden --control-socket <path> --blob-dir <dir> --exit-journal <path> [--export-root <file> [--export-blob-dir <dir>]]`
//! 2. Direct local execution mode (Issue #6 conformance/benchmark contract):
//!    `rvisor-warden [--rootfs <dir>] --run <elf-path> [-- <guest-args...>]`
//! 3. Direct boot from an `RVIM` image served as the guest's `/`:
//!    `rvisor-warden --image <blob-id-hex> --blob-dir <dir> [--env <KEY=VALUE>]... [--cwd <path>] [--export-root <file> [--export-blob-dir <dir>]] [-- <argv...>]`, or with the
//!    blobs read through the worker pager:
//!    `rvisor-warden --image <blob-id-hex> --pager-socket <path> --job-id <job_id> [--volume <id>,<path>[,ro]]... [--volume-epoch <n>] [--env <KEY=VALUE>]... [--cwd <path>] [--export-root <file> [--export-blob-dir <dir>]] [-- <argv...>]`
//!
//! All modes accept `--platform=auto|systrap|kvm|ptrace` (overrides `RVISOR_PLATFORM`);
//! `--run` also takes `--tty [--tty-size <rows>x<cols>]` (the guest console is a terminal).
//! Control-socket and `--image` modes accept repeatable `--volume <volume-id>,<guest-path>[,ro]`
//! when paired with `--pager-socket <path>` (plus `--job-id` in `--image` mode).

use std::ffi::OsString;
use std::path::PathBuf;

use rvisor_blob::VolumeMountSpec;
use rvisor_protocol::{
    BlobId, JobId, MAX_EXEC_TIMEOUT_MS, PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION,
};
use rvisor_warden_control::{WARDEN_BINARY_VERSION_TAG, WardenJobDir};
use rvisor_warden_data::{DataScope, MAX_NAME_LEN};
use rvisor_warden_gpu::sandbox::{GPU_FLAGS, GpuFlags, SandboxGpus};

use crate::bucket::{WardenBucketMountSpec, validate_bucket_mount_specs};
use crate::gpu_snapshot::GPU_RESUME_STALL_TIMEOUT_MS;
use crate::guestfs_bridge::parse_blob_id_hex;
use crate::runtime::PlatformBackend;
use crate::tty::TtySize;
use crate::volume::{validate_volume_mount_path, volume_mount_paths_overlap};

/// Arguments for control-socket supervision mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlSocketArgs {
    pub control_socket: PathBuf,
    pub blob_dir: PathBuf,
    pub exit_journal: PathBuf,
    /// `--pager-socket`: a cold boot reads its spec and image through the worker pager as
    /// the started job instead of from `blob_dir`.
    pub pager_socket: Option<PathBuf>,
    /// `--platform`; [`PlatformBackend::Auto`] when absent (falls back to `RVISOR_PLATFORM`).
    pub platform: PlatformBackend,
    /// `--nic-socket`: Unix socket the warden listens on; the worker connects and sends
    /// the switch's shared-memory NIC (`eth0`) before its start message.
    pub nic_socket: Option<PathBuf>,
    /// `--net-policy-enforced`: starter enforces a cold-boot spec's `net_policy` at the NIC
    /// before sending the start message (requires `--nic-socket`).
    pub net_policy_enforced: bool,
    /// Optional `--data-socket <path>`: exposes `/run/rvisor/data` forwarding to this host Unix
    /// socket. Mutually exclusive with `--data-worker-socket`. Absent by default; untrusted
    /// multi-tenant jobs must pass `--data-namespace <ns>` or a per-sandbox scoped endpoint.
    pub data_socket: Option<PathBuf>,
    /// Optional `--data-worker-socket <path>`: exposes `/run/rvisor/data` backed by a local
    /// `WorkerDataDaemon` over `rvisor-ring` shared memory (`WorkerRelayDataFile`). Mutually
    /// exclusive with `--data-socket`.
    pub data_worker_socket: Option<PathBuf>,
    /// Optional `--data-namespace <ns>`: pins `/run/rvisor/data` to a single tenant namespace
    /// via `DataScope` (requires `--data-socket` or `--data-worker-socket`).
    pub data_namespace: Option<String>,
    /// Optional `--guest-cgroup <path>`: host nested `<job_cgroup>/guest` directory used to
    /// seed and synchronize `/sys/fs/cgroup` limits, PSI, and `memory.events`.
    pub guest_cgroup: Option<PathBuf>,
    /// The GPU flags (`rvisor_warden_gpu::sandbox`); `None` for a sandbox without GPUs.
    pub gpus: Option<SandboxGpus>,
    /// `--gpu-resume-stall-ms <n>`: the longest the GPU resume after a start from a manifest
    /// may go without snapshot backing activity (a page read, zero-filled or served warm).
    pub gpu_resume_stall_ms: u64,
    /// `--export-root <file>`: export the `RVIM` root on exit 0 and write its 66-hex `BlobId`.
    pub export_root: Option<PathBuf>,
    /// True when `export_root` is the `--job-dir` default (`<job-dir>/root-export.id`) rather
    /// than an explicit `--export-root` flag, so startup may create its parent job directory.
    pub export_root_from_job_dir: bool,
    /// `--export-blob-dir <dir>`: layer `<dir>` over the base store (no promotion; export writes here).
    pub export_blob_dir: Option<PathBuf>,
    /// Repeatable `--volume <volume-id>,<guest-path>[,ro]` shared volume mounts (requires `--pager-socket`).
    pub volumes: Vec<VolumeMountSpec>,
    /// Repeatable `--bucket <grant-id>,<guest-path>[,ro|rw][,prefix=<prefix>][,max-bytes=<n>]` cloud bucket mounts (requires `--pager-socket`).
    pub buckets: Vec<WardenBucketMountSpec>,
}

/// Arguments for direct standalone ELF execution (`--run`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectRunArgs {
    /// Host path of the ELF, or its guest path inside `rootfs` when that is set.
    pub elf_path: PathBuf,
    /// `--rootfs <dir>`: host directory copied into the sandbox's in-memory root.
    pub rootfs: Option<PathBuf>,
    pub platform: PlatformBackend,
    /// Optional `--data-socket <path>`: exposes `/run/rvisor/data` forwarding to this host Unix
    /// socket. Mutually exclusive with `--data-worker-socket`. Absent by default.
    pub data_socket: Option<PathBuf>,
    /// Optional `--data-worker-socket <path>`: exposes `/run/rvisor/data` backed by a local
    /// `WorkerDataDaemon` over `rvisor-ring` shared memory. Mutually exclusive with `--data-socket`.
    pub data_worker_socket: Option<PathBuf>,
    /// Optional `--data-namespace <ns>`: pins `/run/rvisor/data` to a single tenant namespace
    /// (requires `--data-socket` or `--data-worker-socket`).
    pub data_namespace: Option<String>,
    /// Optional `--guest-cgroup <path>`: host nested `<job_cgroup>/guest` directory used to
    /// seed and synchronize `/sys/fs/cgroup` limits, PSI, and `memory.events`.
    pub guest_cgroup: Option<PathBuf>,
    /// `--tty`: the guest console is a terminal pumped to the warden's stdin and
    /// stdout. The size is `--tty-size` (default 24x80) unless the warden's stdin is
    /// itself a terminal, whose size is then used and followed.
    pub tty: Option<TtySize>,
    pub gpus: Option<SandboxGpus>,
    pub guest_args: Vec<OsString>,
    pub net: DirectNetArgs,
}

/// `--job-id <job_id>` and `--nic-socket <path>` for `--run`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectNetArgs {
    /// Job identity; `eth0`'s addresses and `/run/rvisor/meta` derive from it.
    pub job_id: Option<JobId>,
    /// Unix socket to receive the switch's shared-memory NIC from.
    pub nic_socket: Option<PathBuf>,
}

/// Where `--image` reads its blobs from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlobSource {
    /// `--blob-dir <dir>`.
    Dir(PathBuf),
    /// `--pager-socket <path> --job-id <job_id>`: the worker pager, as that job.
    Pager { socket: PathBuf, job_id: JobId },
}

/// Arguments for booting directly from an `RVIM` image (`--image`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectImageArgs {
    pub image: BlobId,
    pub blobs: BlobSource,
    pub platform: PlatformBackend,
    /// Optional `--data-socket <path>`: exposes `/run/rvisor/data` forwarding to this host Unix
    /// socket. Mutually exclusive with `--data-worker-socket`. Absent by default.
    pub data_socket: Option<PathBuf>,
    /// Optional `--data-worker-socket <path>`: exposes `/run/rvisor/data` backed by a local
    /// `WorkerDataDaemon` over `rvisor-ring` shared memory. Mutually exclusive with `--data-socket`.
    pub data_worker_socket: Option<PathBuf>,
    /// Optional `--data-namespace <ns>`: pins `/run/rvisor/data` to a single tenant namespace
    /// (requires `--data-socket` or `--data-worker-socket`).
    pub data_namespace: Option<String>,
    /// Optional `--guest-cgroup <path>`: host nested `<job_cgroup>/guest` directory used to
    /// seed and synchronize `/sys/fs/cgroup` limits, PSI, and `memory.events`.
    pub guest_cgroup: Option<PathBuf>,
    /// The GPU flags (`rvisor_warden_gpu::sandbox`); `None` for a sandbox without GPUs.
    pub gpus: Option<SandboxGpus>,
    /// `--export-root <file>`: export the `RVIM` root on exit 0 and write its 66-hex `BlobId`.
    pub export_root: Option<PathBuf>,
    /// `--export-blob-dir <dir>`: layer `<dir>` over the base store (no promotion; export writes here).
    pub export_blob_dir: Option<PathBuf>,
    /// Repeatable `--env KEY=VALUE` overrides merged over the image `env`.
    pub env: Vec<String>,
    /// `--cwd <path>`: absolute initial working directory replacing the image `working_dir`.
    pub cwd: Option<String>,
    /// Repeatable `--volume <volume-id>,<guest-path>[,ro]` shared volume mounts (requires `--pager-socket` and `--job-id`).
    pub volumes: Vec<VolumeMountSpec>,
    /// `--volume-epoch <n>` (default `1`): placement epoch passed when mounting shared volumes.
    pub volume_epoch: PlacementEpoch,
    /// Repeatable `--bucket <grant-id>,<guest-path>[,ro|rw][,prefix=<prefix>][,max-bytes=<n>]` cloud bucket mounts (requires `--pager-socket` and `--job-id`).
    pub buckets: Vec<WardenBucketMountSpec>,
    /// Guest `argv` (empty: the image's `entrypoint` + `cmd`).
    pub guest_args: Vec<OsString>,
}

/// Parsed top-level CLI command for `rvisor-warden`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WardenCommand {
    /// Bind `--control-socket` and supervise a sandbox driven by `RuntimeControlMessage`.
    ControlSocket(ControlSocketArgs),
    /// Execute a static ELF directly without a control socket or blob directory.
    DirectRun(DirectRunArgs),
    /// Boot the entry program of an `RVIM` image with the image mounted as `/`.
    DirectImage(DirectImageArgs),
    /// Print CLI help text and exit 0.
    Help,
    /// Print binary version and exit 0.
    Version,
    /// Print supported wire protocol and record versions and exit 0.
    WireVersion,
}

/// Parse CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, T>(args: I) -> Result<WardenCommand, String>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into).peekable();

    let mut job_dir: Option<PathBuf> = None;
    let mut control_socket: Option<PathBuf> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut exit_journal: Option<PathBuf> = None;
    let mut run_elf: Option<PathBuf> = None;
    let mut rootfs: Option<PathBuf> = None;
    let mut platform: Option<PathBuf> = None;
    let mut data_socket: Option<PathBuf> = None;
    let mut data_worker_socket: Option<PathBuf> = None;
    let mut data_namespace: Option<String> = None;
    let mut guest_cgroup: Option<PathBuf> = None;
    let mut tty = false;
    let mut tty_size: Option<PathBuf> = None;
    let mut gpu_flags = GpuFlags::default();
    let mut image: Option<PathBuf> = None;
    let mut pager_socket: Option<PathBuf> = None;
    let mut job_id: Option<PathBuf> = None;
    let mut nic_socket: Option<PathBuf> = None;
    let mut net_policy_enforced = false;
    let mut export_root: Option<PathBuf> = None;
    let mut export_blob_dir: Option<PathBuf> = None;
    let mut env: Vec<String> = Vec::new();
    let mut cwd: Option<String> = None;
    let mut volumes: Vec<VolumeMountSpec> = Vec::new();
    let mut volume_epoch: Option<u64> = None;
    let mut buckets: Vec<WardenBucketMountSpec> = Vec::new();
    let mut gpu_resume_stall_ms: Option<u64> = None;
    let mut guest_args: Vec<OsString> = Vec::new();
    let mut saw_double_dash = false;

    while let Some(arg) = iter.next() {
        if arg == "--" {
            saw_double_dash = true;
            guest_args.extend(iter);
            break;
        }

        if let Some(s) = arg.to_str() {
            match s {
                "-h" | "--help" => return Ok(WardenCommand::Help),
                "-V" | "--version" => return Ok(WardenCommand::Version),
                "--wire-version" => return Ok(WardenCommand::WireVersion),
                "--job-dir" => {
                    let val = take_path_value("--job-dir", iter.next())?;
                    set_once(&mut job_dir, "--job-dir", val)?;
                    continue;
                }
                "--control-socket" => {
                    let val = take_path_value("--control-socket", iter.next())?;
                    set_once(&mut control_socket, "--control-socket", val)?;
                    continue;
                }
                "--blob-dir" => {
                    let val = take_path_value("--blob-dir", iter.next())?;
                    set_once(&mut blob_dir, "--blob-dir", val)?;
                    continue;
                }
                "--exit-journal" => {
                    let val = take_path_value("--exit-journal", iter.next())?;
                    set_once(&mut exit_journal, "--exit-journal", val)?;
                    continue;
                }
                "--run" => {
                    let val = take_path_value("--run", iter.next())?;
                    set_once(&mut run_elf, "--run", val)?;
                    continue;
                }
                "--rootfs" => {
                    let val = take_path_value("--rootfs", iter.next())?;
                    set_once(&mut rootfs, "--rootfs", val)?;
                    continue;
                }
                "--platform" => {
                    let val = take_path_value("--platform", iter.next())?;
                    set_once(&mut platform, "--platform", val)?;
                    continue;
                }
                "--data-socket" => {
                    let val = take_path_value("--data-socket", iter.next())?;
                    set_once(&mut data_socket, "--data-socket", val)?;
                    continue;
                }
                "--data-worker-socket" => {
                    let val = take_path_value("--data-worker-socket", iter.next())?;
                    set_once(&mut data_worker_socket, "--data-worker-socket", val)?;
                    continue;
                }
                "--data-namespace" => {
                    let val = iter.next().ok_or_else(|| {
                        "`--data-namespace` requires a namespace value".to_owned()
                    })?;
                    let ns = validate_data_namespace(utf8("--data-namespace", val)?)?;
                    set_once_string(&mut data_namespace, "--data-namespace", ns)?;
                    continue;
                }
                "--tty" => {
                    tty = true;
                    continue;
                }
                "--tty-size" => {
                    let val = take_path_value("--tty-size", iter.next())?;
                    set_once(&mut tty_size, "--tty-size", val)?;
                    continue;
                }
                "--image" => {
                    let val = take_path_value("--image", iter.next())?;
                    set_once(&mut image, "--image", val)?;
                    continue;
                }
                "--pager-socket" => {
                    let val = take_path_value("--pager-socket", iter.next())?;
                    set_once(&mut pager_socket, "--pager-socket", val)?;
                    continue;
                }
                "--job-id" => {
                    let val = take_path_value("--job-id", iter.next())?;
                    set_once(&mut job_id, "--job-id", val)?;
                    continue;
                }
                "--nic-socket" => {
                    let val = take_path_value("--nic-socket", iter.next())?;
                    set_once(&mut nic_socket, "--nic-socket", val)?;
                    continue;
                }
                "--net-policy-enforced" => {
                    net_policy_enforced = true;
                    continue;
                }
                "--guest-cgroup" => {
                    let val = take_path_value("--guest-cgroup", iter.next())?;
                    set_once(&mut guest_cgroup, "--guest-cgroup", val)?;
                    continue;
                }
                "--export-root" => {
                    let val = take_path_value("--export-root", iter.next())?;
                    set_once(&mut export_root, "--export-root", val)?;
                    continue;
                }
                "--export-blob-dir" => {
                    let val = take_path_value("--export-blob-dir", iter.next())?;
                    set_once(&mut export_blob_dir, "--export-blob-dir", val)?;
                    continue;
                }
                "--env" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "`--env` requires a `KEY=VALUE` value".to_owned())?;
                    env.push(validate_env_entry(utf8("--env", val)?)?);
                    continue;
                }
                "--cwd" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "`--cwd` requires a path value".to_owned())?;
                    let dir = validate_cwd(utf8("--cwd", val)?)?;
                    set_once_string(&mut cwd, "--cwd", dir)?;
                    continue;
                }
                "--volume" => {
                    let val = iter.next().ok_or_else(|| {
                        "`--volume` requires `<volume-id>,<guest-path>[,ro]`".to_owned()
                    })?;
                    push_volume_spec(&mut volumes, &utf8("--volume", val)?)?;
                    continue;
                }
                "--bucket" => {
                    let val = iter.next().ok_or_else(|| {
                        "`--bucket` requires `<grant-id>,<guest-path>[,ro|rw][,prefix=<prefix>][,max-bytes=<n>]`"
                            .to_owned()
                    })?;
                    push_bucket_spec(&mut buckets, &utf8("--bucket", val)?)?;
                    continue;
                }
                "--volume-epoch" => {
                    let val = iter
                        .next()
                        .ok_or_else(|| "`--volume-epoch` requires an integer value".to_owned())?;
                    set_once_u64(
                        &mut volume_epoch,
                        "--volume-epoch",
                        parse_u64_flag("--volume-epoch", &utf8("--volume-epoch", val)?)?,
                    )?;
                    continue;
                }
                "--gpu-resume-stall-ms" => {
                    let val = iter.next().ok_or_else(|| {
                        "`--gpu-resume-stall-ms` requires an integer value".to_owned()
                    })?;
                    set_once_u64(
                        &mut gpu_resume_stall_ms,
                        "--gpu-resume-stall-ms",
                        parse_u64_flag(
                            "--gpu-resume-stall-ms",
                            &utf8("--gpu-resume-stall-ms", val)?,
                        )?,
                    )?;
                    continue;
                }
                flag if GPU_FLAGS.contains(&flag) => {
                    let val = iter
                        .next()
                        .ok_or_else(|| format!("`{flag}` requires a value"))?;
                    gpu_flags.set(flag, utf8(flag, val)?)?;
                    continue;
                }
                _ => {}
            }
        }

        if let Some(val) = split_flag_equals(&arg, "--job-dir=") {
            set_once(&mut job_dir, "--job-dir", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--control-socket=") {
            set_once(&mut control_socket, "--control-socket", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--blob-dir=") {
            set_once(&mut blob_dir, "--blob-dir", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--exit-journal=") {
            set_once(&mut exit_journal, "--exit-journal", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--run=") {
            set_once(&mut run_elf, "--run", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--rootfs=") {
            set_once(&mut rootfs, "--rootfs", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--platform=") {
            set_once(&mut platform, "--platform", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--data-socket=") {
            set_once(&mut data_socket, "--data-socket", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--data-worker-socket=") {
            set_once(&mut data_worker_socket, "--data-worker-socket", val)?;
        } else if let Some(val) = arg
            .to_str()
            .and_then(|s| s.strip_prefix("--data-namespace="))
        {
            let ns = validate_data_namespace(val.to_owned())?;
            set_once_string(&mut data_namespace, "--data-namespace", ns)?;
        } else if let Some(val) = split_flag_equals(&arg, "--tty-size=") {
            set_once(&mut tty_size, "--tty-size", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--image=") {
            set_once(&mut image, "--image", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--pager-socket=") {
            set_once(&mut pager_socket, "--pager-socket", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--job-id=") {
            set_once(&mut job_id, "--job-id", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--nic-socket=") {
            set_once(&mut nic_socket, "--nic-socket", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--guest-cgroup=") {
            set_once(&mut guest_cgroup, "--guest-cgroup", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--export-root=") {
            set_once(&mut export_root, "--export-root", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--export-blob-dir=") {
            set_once(&mut export_blob_dir, "--export-blob-dir", val)?;
        } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--env=")) {
            env.push(validate_env_entry(val.to_owned())?);
        } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--cwd=")) {
            let dir = validate_cwd(val.to_owned())?;
            set_once_string(&mut cwd, "--cwd", dir)?;
        } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--volume=")) {
            push_volume_spec(&mut volumes, val)?;
        } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--bucket=")) {
            push_bucket_spec(&mut buckets, val)?;
        } else if let Some(val) = arg.to_str().and_then(|s| s.strip_prefix("--volume-epoch=")) {
            set_once_u64(
                &mut volume_epoch,
                "--volume-epoch",
                parse_u64_flag("--volume-epoch", val)?,
            )?;
        } else if let Some(val) = arg
            .to_str()
            .and_then(|s| s.strip_prefix("--gpu-resume-stall-ms="))
        {
            set_once_u64(
                &mut gpu_resume_stall_ms,
                "--gpu-resume-stall-ms",
                parse_u64_flag("--gpu-resume-stall-ms", val)?,
            )?;
        } else if let Some((flag, val)) = arg
            .to_str()
            .and_then(|s| s.split_once('='))
            .filter(|(flag, _)| GPU_FLAGS.contains(flag))
        {
            gpu_flags.set(flag, val.to_owned())?;
        } else {
            return Err(format!("unexpected argument `{}`", arg.to_string_lossy()));
        }
    }
    let gpus = gpu_flags.resolve()?;

    if data_socket.is_some() && data_worker_socket.is_some() {
        return Err("`--data-socket` and `--data-worker-socket` are mutually exclusive".into());
    }
    if data_namespace.is_some() && data_socket.is_none() && data_worker_socket.is_none() {
        return Err(
            "`--data-namespace` requires `--data-socket <path>` or `--data-worker-socket <path>`"
                .into(),
        );
    }
    if data_worker_socket.is_some() && job_id.is_none() && (image.is_some() || run_elf.is_some()) {
        return Err(
            "`--data-worker-socket` requires `--job-id <job_id>` (with `--image`, together with `--pager-socket`)"
                .into(),
        );
    }
    if export_blob_dir.is_some() && export_root.is_none() && job_dir.is_none() {
        return Err(
            "`--export-blob-dir <dir>` requires `--export-root <file>` or `--job-dir <dir>`".into(),
        );
    }
    if export_root.is_some() && !volumes.is_empty() {
        return Err("`--export-root` cannot be combined with `--volume`".into());
    }
    if export_root.is_some() && !buckets.is_empty() {
        return Err("`--export-root` cannot be combined with `--bucket`".into());
    }
    if !buckets.is_empty() {
        validate_bucket_mount_specs(&buckets, &volumes)?;
    }

    if gpu_resume_stall_ms.is_some() && (image.is_some() || run_elf.is_some()) {
        return Err("`--gpu-resume-stall-ms` is only valid in control-socket mode".into());
    }
    if gpu_resume_stall_ms.is_some_and(|ms| !(1..=MAX_EXEC_TIMEOUT_MS).contains(&ms)) {
        return Err(format!(
            "`--gpu-resume-stall-ms` must be between 1 and {MAX_EXEC_TIMEOUT_MS}"
        ));
    }
    let has_control_flags = job_dir.is_some()
        || control_socket.is_some()
        || blob_dir.is_some()
        || exit_journal.is_some();
    let platform = match platform {
        None => PlatformBackend::Auto,
        Some(name) => PlatformBackend::parse(&name.to_string_lossy())
            .map_err(|e| format!("`--platform`: {e}"))?,
    };
    let tty = match (tty, tty_size) {
        (false, Some(_)) => return Err("`--tty-size` is only valid with `--tty`".into()),
        (false, None) => None,
        (true, None) => Some(TtySize::default()),
        (true, Some(size)) => Some(
            TtySize::parse(&size.to_string_lossy()).map_err(|e| format!("`--tty-size`: {e}"))?,
        ),
    };

    if let Some(image) = image {
        if run_elf.is_some()
            || job_dir.is_some()
            || control_socket.is_some()
            || exit_journal.is_some()
            || rootfs.is_some()
            || tty.is_some()
        {
            return Err(
                "`--image` cannot be combined with `--run`, `--rootfs`, `--job-dir`, `--control-socket`, `--exit-journal`, or `--tty`"
                    .into(),
            );
        }
        if nic_socket.is_some() {
            return Err("`--nic-socket` is only valid with `--run <elf-path>`".into());
        }
        if net_policy_enforced {
            return Err("`--net-policy-enforced` is only valid in control-socket mode".into());
        }
        let blobs = match (blob_dir, pager_socket, job_id) {
            (Some(dir), None, None) => {
                if !volumes.is_empty() {
                    return Err(
                        "`--volume` in `--image` mode requires `--pager-socket <path>` and `--job-id <job_id>`"
                            .into(),
                    );
                }
                if !buckets.is_empty() {
                    return Err(
                        "`--bucket` in `--image` mode requires `--pager-socket <path>` and `--job-id <job_id>`"
                            .into(),
                    );
                }
                BlobSource::Dir(dir)
            }
            (None, Some(socket), Some(job_id)) => BlobSource::Pager {
                socket,
                job_id: job_id
                    .to_str()
                    .and_then(|s| s.parse::<JobId>().ok())
                    .ok_or("`--job-id` must be a job id (`job-...`)")?,
            },
            _ => {
                return Err(
                    "`--image` requires `--blob-dir <dir>` or `--pager-socket <path> --job-id <job_id>`"
                        .into(),
                );
            }
        };
        let image = image
            .to_str()
            .and_then(parse_blob_id_hex)
            .ok_or("`--image` must be a 66-hex-digit blob id (tag byte + digest)")?;
        return Ok(WardenCommand::DirectImage(DirectImageArgs {
            image,
            blobs,
            platform,
            data_socket,
            data_worker_socket,
            data_namespace,
            guest_cgroup,
            gpus,
            export_root,
            export_blob_dir,
            env,
            cwd,
            volumes,
            volume_epoch: PlacementEpoch(volume_epoch.unwrap_or(1)),
            buckets,
            guest_args,
        }));
    }

    if !env.is_empty() {
        return Err("`--env` is only valid with `--image`".into());
    }
    if cwd.is_some() {
        return Err("`--cwd` is only valid with `--image`".into());
    }

    if let Some(elf_path) = run_elf {
        if has_control_flags || pager_socket.is_some() {
            return Err(
                "`--run` cannot be combined with `--job-dir`, `--control-socket`, `--blob-dir`, `--exit-journal`, or `--pager-socket`"
                    .into(),
            );
        }
        if export_root.is_some() {
            return Err(
                "`--export-root <file>` is only valid with `--image` or control-socket mode".into(),
            );
        }
        if !volumes.is_empty() {
            return Err("`--volume` is only valid with `--image` or control-socket mode".into());
        }
        if !buckets.is_empty() {
            return Err("`--bucket` is only valid with `--image` or control-socket mode".into());
        }
        if volume_epoch.is_some() {
            return Err("`--volume-epoch` is only valid with `--image`".into());
        }
        if nic_socket.is_some() && job_id.is_none() {
            return Err("`--nic-socket` requires `--job-id <job_id>`".into());
        }
        if net_policy_enforced {
            return Err("`--net-policy-enforced` is only valid in control-socket mode".into());
        }
        let job_id = job_id
            .map(|v| {
                v.to_str()
                    .and_then(|s| s.parse::<JobId>().ok())
                    .ok_or_else(|| {
                        format!(
                            "invalid `--job-id {}`: expected a job id (`job-...`)",
                            v.to_string_lossy()
                        )
                    })
            })
            .transpose()?;
        return Ok(WardenCommand::DirectRun(DirectRunArgs {
            elf_path,
            rootfs,
            platform,
            data_socket,
            data_worker_socket,
            data_namespace,
            guest_cgroup,
            tty,
            gpus,
            guest_args,
            net: DirectNetArgs { job_id, nic_socket },
        }));
    }

    if job_id.is_some() {
        return Err(
            "`--job-id` is only valid with `--run <elf-path>` or `--image` with `--pager-socket`"
                .into(),
        );
    }

    if rootfs.is_some() {
        return Err("`--rootfs <dir>` is only valid with `--run <elf-path>`".into());
    }

    if tty.is_some() {
        return Err("`--tty` is only valid with `--run <elf-path>`".into());
    }

    if saw_double_dash {
        return Err("`-- <guest-args...>` is only valid with `--run <elf-path>`".into());
    }

    if !has_control_flags {
        return Err(
            "missing required mode: pass `--job-dir <dir> --blob-dir <dir>` (or `--control-socket <path> --blob-dir <dir> --exit-journal <path>`) or `--run <elf-path>`"
                .into(),
        );
    }

    let mut export_root_from_job_dir = false;
    if let Some(dir) = job_dir {
        let layout = WardenJobDir::new(dir);
        if control_socket.is_none() {
            control_socket = Some(layout.control_socket_path());
        }
        if exit_journal.is_none() {
            exit_journal = Some(layout.exit_journal_path());
        }
        if export_root.is_none() {
            export_root = Some(layout.root_export_path());
            export_root_from_job_dir = true;
        }
    }

    let mut missing = Vec::new();
    if control_socket.is_none() {
        missing.push("--control-socket");
    }
    if blob_dir.is_none() {
        missing.push("--blob-dir");
    }
    if exit_journal.is_none() {
        missing.push("--exit-journal");
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing required control-socket argument(s): {}",
            missing.join(", ")
        ));
    }

    if volume_epoch.is_some() {
        return Err(
            "`--volume-epoch` is only valid with `--image` (in control mode the placement epoch comes from the start message)"
                .into(),
        );
    }

    if !volumes.is_empty() && pager_socket.is_none() {
        return Err("`--volume` in control-socket mode requires `--pager-socket <path>`".into());
    }
    if !buckets.is_empty() && pager_socket.is_none() {
        return Err("`--bucket` in control-socket mode requires `--pager-socket <path>`".into());
    }
    if net_policy_enforced && nic_socket.is_none() {
        return Err("`--net-policy-enforced` requires `--nic-socket <unix-socket-path>`".into());
    }

    Ok(WardenCommand::ControlSocket(ControlSocketArgs {
        control_socket: control_socket.expect("checked"),
        blob_dir: blob_dir.expect("checked"),
        exit_journal: exit_journal.expect("checked"),
        pager_socket,
        platform,
        nic_socket,
        net_policy_enforced,
        data_socket,
        data_worker_socket,
        data_namespace,
        guest_cgroup,
        gpus,
        gpu_resume_stall_ms: gpu_resume_stall_ms.unwrap_or(GPU_RESUME_STALL_TIMEOUT_MS),
        export_root,
        export_root_from_job_dir,
        export_blob_dir,
        volumes,
        buckets,
    }))
}

fn utf8(flag: &str, value: OsString) -> Result<String, String> {
    value
        .into_string()
        .map_err(|_| format!("`{flag}` value must be UTF-8"))
}

fn take_path_value(flag: &str, value: Option<OsString>) -> Result<PathBuf, String> {
    let Some(val) = value else {
        return Err(format!("`{flag}` requires a path value"));
    };
    if val.is_empty() {
        return Err(format!("`{flag}` path must not be empty"));
    }
    Ok(PathBuf::from(val))
}

fn set_once(slot: &mut Option<PathBuf>, flag: &str, value: PathBuf) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag `{flag}`"));
    }
    *slot = Some(value);
    Ok(())
}

fn set_once_string(slot: &mut Option<String>, flag: &str, value: String) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag `{flag}`"));
    }
    *slot = Some(value);
    Ok(())
}

fn set_once_u64(slot: &mut Option<u64>, flag: &str, value: u64) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag `{flag}`"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_u64_flag(flag: &str, raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid `{flag}` value {raw:?}: expected unsigned integer"
        ));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("invalid `{flag}` value {raw:?}: integer out of range"))
}

fn push_volume_spec(volumes: &mut Vec<VolumeMountSpec>, raw: &str) -> Result<(), String> {
    let mut parts = raw.split(',');
    let id_str = parts.next().unwrap_or("");
    let Some(path) = parts.next() else {
        return Err(format!(
            "invalid `--volume` value {raw:?}: expected `<volume-id>,<guest-path>[,ro]`"
        ));
    };
    let read_only = match parts.next() {
        None => false,
        Some("ro") => true,
        Some(other) => {
            return Err(format!(
                "invalid `--volume` option {other:?} in {raw:?}: expected `ro`"
            ));
        }
    };
    if parts.next().is_some() {
        return Err(format!(
            "invalid `--volume` value {raw:?}: expected `<volume-id>,<guest-path>[,ro]`"
        ));
    }
    let volume_id = parse_u64_flag("--volume volume-id", id_str)?;
    validate_volume_mount_path(path)?;
    for existing in volumes.iter() {
        if existing.path == path {
            return Err(format!("duplicate `--volume` guest path {path:?}"));
        }
        if volume_mount_paths_overlap(&existing.path, path) {
            return Err(format!(
                "overlapping `--volume` guest paths {:?} and {path:?}",
                existing.path
            ));
        }
    }
    volumes.push(VolumeMountSpec {
        volume_id,
        path: path.to_owned(),
        read_only,
    });
    Ok(())
}

fn push_bucket_spec(buckets: &mut Vec<WardenBucketMountSpec>, raw: &str) -> Result<(), String> {
    let mut parts = raw.split(',');
    let id_str = parts.next().unwrap_or("");
    let Some(path) = parts.next() else {
        return Err(format!(
            "invalid `--bucket` value {raw:?}: expected `<grant-id>,<guest-path>[,ro|rw][,prefix=<prefix>][,max-bytes=<n>]`"
        ));
    };
    let grant_id_u64 = parse_u64_flag("--bucket grant-id", id_str)?;
    let grant_id = u32::try_from(grant_id_u64)
        .map_err(|_| format!("invalid `--bucket` grant-id {id_str:?}: exceeds u32::MAX"))?;
    validate_volume_mount_path(path)?;

    let mut read_only: Option<bool> = None;
    let mut prefix: Option<String> = None;
    let mut max_object_bytes: Option<u64> = None;

    for opt in parts {
        if opt == "ro" {
            if read_only.is_some() {
                return Err(format!(
                    "duplicate access mode option in `--bucket` {raw:?}"
                ));
            }
            read_only = Some(true);
        } else if opt == "rw" {
            if read_only.is_some() {
                return Err(format!(
                    "duplicate access mode option in `--bucket` {raw:?}"
                ));
            }
            read_only = Some(false);
        } else if let Some(val) = opt.strip_prefix("prefix=") {
            if prefix.is_some() {
                return Err(format!("duplicate `prefix=` option in `--bucket` {raw:?}"));
            }
            prefix = Some(val.to_owned());
        } else if let Some(val) = opt.strip_prefix("max-bytes=") {
            if max_object_bytes.is_some() {
                return Err(format!(
                    "duplicate `max-bytes=` option in `--bucket` {raw:?}"
                ));
            }
            let n = parse_u64_flag("--bucket max-bytes", val)?;
            if n == 0 {
                return Err(format!(
                    "invalid `--bucket` option {opt:?} in {raw:?}: max-bytes must be greater than 0"
                ));
            }
            max_object_bytes = Some(n);
        } else {
            return Err(format!(
                "invalid `--bucket` option {opt:?} in {raw:?}: expected `ro`, `rw`, `prefix=<prefix>`, or `max-bytes=<n>`"
            ));
        }
    }

    buckets.push(WardenBucketMountSpec {
        grant_id,
        path: path.to_owned(),
        prefix: prefix.unwrap_or_default(),
        read_only: read_only.unwrap_or(true),
        max_object_bytes,
    });
    Ok(())
}

/// Validate a `--data-namespace` value against [`DataScope`] and wire length limits.
pub(crate) fn validate_data_namespace(ns: String) -> Result<String, String> {
    if ns.is_empty() {
        return Err("`--data-namespace` must not be empty".into());
    }
    if ns.len() > MAX_NAME_LEN {
        return Err(format!(
            "`--data-namespace` length {} exceeds maximum {MAX_NAME_LEN} bytes",
            ns.len()
        ));
    }
    if ns.bytes().any(|b| b == 0) {
        return Err("`--data-namespace` must not contain NUL bytes".into());
    }
    let scope = DataScope::new(ns);
    Ok(scope.namespace)
}

fn validate_env_entry(entry: String) -> Result<String, String> {
    if entry.bytes().any(|b| b == 0) {
        return Err("`--env` must not contain NUL bytes".into());
    }
    let Some((key, _)) = entry.split_once('=') else {
        return Err("`--env` must be `KEY=VALUE`".into());
    };
    if key.is_empty() {
        return Err("`--env` key must not be empty".into());
    }
    Ok(entry)
}

fn validate_cwd(dir: String) -> Result<String, String> {
    if dir.is_empty() {
        return Err("`--cwd` path must not be empty".into());
    }
    if dir.bytes().any(|b| b == 0) {
        return Err("`--cwd` must not contain NUL bytes".into());
    }
    if !dir.starts_with('/') {
        return Err("`--cwd` must be an absolute path".into());
    }
    Ok(dir)
}

#[cfg(unix)]
fn split_flag_equals(arg: &OsString, prefix: &str) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bytes = arg.as_bytes();
    let rest = bytes.strip_prefix(prefix.as_bytes())?;
    if rest.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(rest)))
}

#[cfg(not(unix))]
fn split_flag_equals(arg: &OsString, prefix: &str) -> Option<PathBuf> {
    let rest = arg.to_str()?.strip_prefix(prefix)?;
    if rest.is_empty() {
        return None;
    }
    Some(PathBuf::from(rest))
}

/// Human-readable usage message for `--help` and CLI errors.
pub fn usage_text() -> &'static str {
    "Usage:\n  \
     rvisor-warden [--platform <p>] [--guest-cgroup <path>] [(--data-socket <path> | --data-worker-socket <path>) [--data-namespace <ns>]] (--job-dir <dir> | --control-socket <unix-socket-path> --exit-journal <file-path>) --blob-dir <dir> [--pager-socket <path> [--volume <volume-id>,<guest-path>[,ro]]...] [--nic-socket <unix-socket-path> [--net-policy-enforced]] [--export-root <file>] [--export-blob-dir <dir>]\n  \
     rvisor-warden [--platform <p>] [--guest-cgroup <path>] [(--data-socket <path> | --data-worker-socket <path>) [--data-namespace <ns>]] [--tty [--tty-size <rows>x<cols>]] [--rootfs <dir>] --run <elf-path> [--job-id <job_id> [--nic-socket <unix-socket-path>]] [-- <guest-args...>]\n  \
     rvisor-warden [--platform <p>] [--guest-cgroup <path>] [(--data-socket <path> | --data-worker-socket <path>) [--data-namespace <ns>]] --image <blob-id-hex> (--blob-dir <dir> | --pager-socket <path> --job-id <job_id> [--volume <volume-id>,<guest-path>[,ro]]... [--volume-epoch <n>]) [--env <KEY=VALUE>]... [--cwd <path>] [--export-root <file> [--export-blob-dir <dir>]] [-- <argv...>]\n  \
     rvisor-warden [--wire-version | --version | --help]\n\n\
     <p> is auto|systrap|kvm|ptrace (default: RVISOR_PLATFORM, else auto)\n\
     --job-dir <dir> defaults --control-socket to <dir>/warden.sock, --exit-journal to <dir>/exit.journal, and --export-root to <dir>/root-export.id\n\
     --guest-cgroup <path> mirrors host nested cgroup v2 limits, PSI, and memory.events into /sys/fs/cgroup\n\
     --env <KEY=VALUE> (repeatable, --image only) sets or overrides a guest environment variable\n\
     --cwd <path> (--image only) sets the init working directory (must be absolute and exist in the root)\n\
     --export-root <file> exports the RVIM root overlay on exit status 0 and writes its 66-hex BlobId to <file>\n\
     --export-blob-dir <dir> (with --export-root or --job-dir) reads <dir> before the base store (no promotion) and writes exported blobs only to <dir>\n\
     --volume <volume-id>,<guest-path>[,ro] mounts a shared volume over --pager-socket (repeatable;\n\
     <guest-path> must be absolute, normalized, not /, and not under /proc, /sys, /dev, /run/rvisor)\n\
     --volume-epoch <n> sets the placement epoch for shared volumes in --image mode (default: 1)\n\
     --bucket <grant-id>,<guest-path>[,ro|rw][,prefix=<prefix>][,max-bytes=<n>] mounts a cloud bucket\n\
     over --pager-socket (repeatable; defaults to ro and empty prefix)\n\
     --data-worker-socket in direct mode (--run, --image) requires --job-id: the relay refuses the zero job id\n\
     --gpu-resume-stall-ms <n> (control-socket mode): after a start from a manifest, the GPU resume fails\n\
     after this long with no snapshot backing activity in the sandbox (default: 180000)\n\
     --tty makes the guest console a terminal on the warden's stdin/stdout; its size is\n\
     --tty-size (default 24x80), or the host terminal's when stdin is one\n\
     --nic-socket: with --control-socket the warden listens on it and the worker sends the NIC;\n\
     with --run the warden connects to it\n\
     --net-policy-enforced (control-socket mode, with --nic-socket): starter enforces a cold-boot spec's net_policy at the NIC\n\n\
     Direct-mode exit status (--run, --rootfs, --image): guest exit n&0xFF, guest signal 128+signo,\n\
     CLI usage error 2, warden failure 125\n\n\
     GPUs (any mode): --gpu-broker <socket> with --nvidia-driver <version> and\n  \
     --nvidia-gpu minor=<n>,id=<gpu id>,uuid=GPU-<uuid>,pci=<addr>[,pci-id=..][,vram=..][,model=..]\n  \
     (repeatable) [--nvidia-dev-dir <dir>] [--nvidia-driver-layer <dir>], or --dxg-adapter <high:low> (repeatable)\n"
}

/// Version banner printed for `--version`.
pub fn version_text() -> String {
    format!("rvisor-warden {WARDEN_BINARY_VERSION_TAG}")
}

/// Wire protocol version line printed for `--wire-version`.
pub fn wire_version_text() -> String {
    format!("protocol={PROTOCOL_VERSION} min_protocol={PROTOCOL_VERSION} record={RECORD_VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_control_socket_mode() {
        let cmd = parse_args([
            "--control-socket",
            "/tmp/w.sock",
            "--blob-dir=/tmp/blobs",
            "--exit-journal",
            "/tmp/exit.journal",
        ])
        .unwrap();
        assert_eq!(
            cmd,
            WardenCommand::ControlSocket(ControlSocketArgs {
                control_socket: PathBuf::from("/tmp/w.sock"),
                blob_dir: PathBuf::from("/tmp/blobs"),
                exit_journal: PathBuf::from("/tmp/exit.journal"),
                pager_socket: None,
                platform: PlatformBackend::Auto,
                nic_socket: None,
                net_policy_enforced: false,
                data_socket: None,
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                gpus: None,
                gpu_resume_stall_ms: 180_000,
                export_root: None,
                export_root_from_job_dir: false,
                export_blob_dir: None,
                volumes: vec![],
                buckets: vec![],
            })
        );
        let WardenCommand::ControlSocket(with_nic) = parse_args([
            "--control-socket=/tmp/w.sock",
            "--blob-dir=/tmp/blobs",
            "--exit-journal=/tmp/exit.journal",
            "--nic-socket=/tmp/w.nic",
        ])
        .unwrap() else {
            panic!("expected control-socket mode");
        };
        assert_eq!(with_nic.nic_socket, Some(PathBuf::from("/tmp/w.nic")));
        assert!(!with_nic.net_policy_enforced);
    }

    #[test]
    fn parses_and_validates_net_policy_enforced_flag() {
        let cmd = parse_args([
            "--control-socket=/tmp/w.sock",
            "--blob-dir=/tmp/blobs",
            "--exit-journal=/tmp/exit.journal",
            "--nic-socket=/tmp/w.nic",
            "--net-policy-enforced",
        ])
        .expect("--net-policy-enforced with --nic-socket in control mode must parse");
        let WardenCommand::ControlSocket(args) = cmd else {
            panic!("expected control-socket mode");
        };
        assert_eq!(args.nic_socket, Some(PathBuf::from("/tmp/w.nic")));
        assert!(args.net_policy_enforced);

        // Requires --nic-socket in control mode.
        let err = parse_args([
            "--control-socket=/tmp/w.sock",
            "--blob-dir=/tmp/blobs",
            "--exit-journal=/tmp/exit.journal",
            "--net-policy-enforced",
        ])
        .unwrap_err();
        assert!(err.contains("--nic-socket"), "{err}");

        // Rejected in --run mode even with --nic-socket.
        let err = parse_args([
            "--run=/bin/guest",
            "--job-id=1:1",
            "--nic-socket=/tmp/w.nic",
            "--net-policy-enforced",
        ])
        .unwrap_err();
        assert!(err.contains("--net-policy-enforced"), "{err}");

        // Rejected in --image mode.
        let hex = "01".repeat(BlobId::WIRE_LEN);
        let err = parse_args([
            "--image",
            &hex,
            "--blob-dir=/tmp/blobs",
            "--net-policy-enforced",
        ])
        .unwrap_err();
        assert!(err.contains("--net-policy-enforced"), "{err}");
    }

    #[test]
    fn parses_direct_run_mode_with_and_without_guest_args() {
        let bare = parse_args(["--run", "/bin/guest"]).unwrap();
        assert_eq!(
            bare,
            WardenCommand::DirectRun(DirectRunArgs {
                elf_path: PathBuf::from("/bin/guest"),
                rootfs: None,
                platform: PlatformBackend::Auto,
                data_socket: None,
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                tty: None,
                gpus: None,
                guest_args: vec![],
                net: DirectNetArgs::default(),
            })
        );

        let with_args = parse_args([
            "--run=/bin/guest",
            "--data-socket=/tmp/data.sock",
            "--data-namespace=tenant-a",
            "--",
            "--gtest_filter=Read.*",
            "--control-socket",
            "literal",
        ])
        .unwrap();
        assert_eq!(
            with_args,
            WardenCommand::DirectRun(DirectRunArgs {
                elf_path: PathBuf::from("/bin/guest"),
                rootfs: None,
                platform: PlatformBackend::Auto,
                data_socket: Some(PathBuf::from("/tmp/data.sock")),
                data_worker_socket: None,
                data_namespace: Some("tenant-a".into()),
                guest_cgroup: None,
                tty: None,
                gpus: None,
                guest_args: vec![
                    OsString::from("--gtest_filter=Read.*"),
                    OsString::from("--control-socket"),
                    OsString::from("literal"),
                ],
                net: DirectNetArgs::default(),
            })
        );

        let with_nic = parse_args([
            "--run",
            "/bin/guest",
            "--job-id=job-001g00000000001a",
            "--nic-socket",
            "/tmp/nic.sock",
        ])
        .unwrap();
        assert_eq!(
            with_nic,
            WardenCommand::DirectRun(DirectRunArgs {
                elf_path: PathBuf::from("/bin/guest"),
                rootfs: None,
                platform: PlatformBackend::Auto,
                data_socket: None,
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                tty: None,
                gpus: None,
                guest_args: vec![],
                net: DirectNetArgs {
                    job_id: Some(JobId::new(3, 42)),
                    nic_socket: Some(PathBuf::from("/tmp/nic.sock")),
                },
            })
        );
    }

    #[test]
    fn parses_info_flags() {
        assert_eq!(parse_args(["--help"]).unwrap(), WardenCommand::Help);
        assert_eq!(parse_args(["-h"]).unwrap(), WardenCommand::Help);
        assert_eq!(parse_args(["--version"]).unwrap(), WardenCommand::Version);
        assert_eq!(parse_args(["-V"]).unwrap(), WardenCommand::Version);
        assert_eq!(
            parse_args(["--wire-version"]).unwrap(),
            WardenCommand::WireVersion
        );
    }

    #[test]
    fn rejects_invalid_flag_combinations() {
        assert!(parse_args(std::iter::empty::<&str>()).is_err());
        assert!(parse_args(["--control-socket", "/tmp/a.sock"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--blob-dir", "/tmp/b"]).is_err());
        assert!(parse_args(["--snapshot-roundtrip", "/tmp/b"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--snapshot-roundtrip", "/tmp/b"]).is_err());
        assert!(parse_args(["--", "foo"]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["--run"]).is_err());
        assert!(parse_args(["--run", ""]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--run", "/bin/b"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--nic-socket", "/tmp/n"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--job-id", "1"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--job-id", "x:1"]).is_err());
        assert!(
            parse_args([
                "--control-socket=/a",
                "--blob-dir=/b",
                "--exit-journal=/c",
                "--job-id=job-000g000000000002"
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--rootfs",
                "/r",
                "--control-socket",
                "/a",
                "--blob-dir",
                "/b",
                "--exit-journal",
                "/c"
            ])
            .is_err()
        );
        assert!(parse_args(["--run", "/bin/a", "--platform", "bogus"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--platform"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--platform=ptrace", "--platform=ptrace"]).is_err());
    }

    #[test]
    fn parses_tty_for_run_only() {
        let run = |extra: &[&str]| {
            let args = [&["--run", "/bin/sh"], extra].concat();
            match parse_args(args)? {
                WardenCommand::DirectRun(a) => Ok(a.tty),
                other => panic!("expected DirectRun, got {other:?}"),
            }
        };
        let size = |rows, cols| Ok::<_, String>(Some(TtySize { rows, cols }));
        assert_eq!(run(&[]), Ok(None));
        assert_eq!(run(&["--tty"]), size(24, 80));
        assert_eq!(run(&["--tty", "--tty-size", "50x132"]), size(50, 132));
        assert_eq!(run(&["--tty-size=40x100", "--tty"]), size(40, 100));
        // After `--`, `--tty` belongs to the guest.
        assert_eq!(run(&["--", "--tty"]), Ok(None));
        assert!(run(&["--tty-size", "50x132"]).is_err());
        assert!(run(&["--tty", "--tty-size", "50"]).is_err());
        assert!(run(&["--tty", "--tty-size", "0x80"]).is_err());
        let control = [
            "--tty",
            "--control-socket",
            "/tmp/w.sock",
            "--blob-dir",
            "/tmp/b",
            "--exit-journal",
            "/tmp/j",
        ];
        assert!(parse_args(control).is_err());
    }

    #[test]
    fn parses_gpu_flags_in_both_modes() {
        let dxg = ["--gpu-broker", "/run/gpuio.sock", "--dxg-adapter=0:2a"];
        let run = |extra: &[&str]| {
            let mut args = vec!["--run", "/bin/guest"];
            args.extend_from_slice(extra);
            parse_args(args)
        };
        let Ok(WardenCommand::DirectRun(direct)) = run(&dxg) else {
            panic!("expected DirectRun");
        };
        let gpus = direct.gpus.expect("GPUs");
        assert_eq!(gpus.broker, PathBuf::from("/run/gpuio.sock"));

        let mut control = vec![
            "--control-socket=/a",
            "--blob-dir=/b",
            "--exit-journal=/c",
            "--gpu-broker=/run/gpuio.sock",
            "--nvidia-driver",
            "580.196.11",
            "--nvidia-gpu",
            "minor=1,id=0x100,uuid=GPU-01020304-0506-0708-090a-0b0c0d0e0f10,pci=0000:01:00.0",
        ];
        let Ok(WardenCommand::ControlSocket(args)) = parse_args(control.clone()) else {
            panic!("expected ControlSocket");
        };
        assert!(args.gpus.is_some());

        control.push("--dxg-adapter=0:1");
        assert!(parse_args(control).is_err());
        assert!(run(&["--gpu-broker", "/run/gpuio.sock"]).is_err());
        let no_value = run(&["--dxg-adapter"]).unwrap_err();
        assert!(
            no_value.contains("`--dxg-adapter` requires a value"),
            "{no_value}"
        );
        let empty = run(&["--gpu-broker=", "--dxg-adapter=0:1"]).unwrap_err();
        assert!(empty.contains("`--gpu-broker` needs a value"), "{empty}");
    }

    #[test]
    fn parses_platform_and_rootfs_in_both_modes() {
        let run = |extra: &[&str]| {
            let mut args = vec!["--run", "/bin/guest"];
            args.extend_from_slice(extra);
            match parse_args(args).unwrap() {
                WardenCommand::DirectRun(a) => a,
                other => panic!("expected DirectRun, got {other:?}"),
            }
        };
        assert_eq!(
            run(&["--platform", "ptrace"]).platform,
            PlatformBackend::Ptrace
        );
        assert_eq!(
            run(&["--platform=auto"]).platform,
            PlatformBackend::host_default()
        );
        let rooted = run(&["--rootfs=/srv/root"]);
        assert_eq!(rooted.rootfs, Some(PathBuf::from("/srv/root")));
        assert_eq!(rooted.platform, PlatformBackend::Auto);

        let control = |p: &str| match parse_args([
            "--control-socket",
            "/tmp/w.sock",
            "--blob-dir",
            "/tmp/b",
            "--exit-journal",
            "/tmp/j",
            p,
        ])
        .unwrap()
        {
            WardenCommand::ControlSocket(a) => a.platform,
            other => panic!("expected ControlSocket, got {other:?}"),
        };
        assert_eq!(control("--platform=ptrace"), PlatformBackend::Ptrace);
        assert_eq!(control("--platform=AUTO"), PlatformBackend::host_default());

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            assert_eq!(run(&["--platform=kvm"]).platform, PlatformBackend::Kvm);
            assert_eq!(
                run(&["--platform", "systrap"]).platform,
                PlatformBackend::SeccompTrap
            );
            assert_eq!(control("--platform=kvm"), PlatformBackend::Kvm);
            assert_eq!(control("--platform=systrap"), PlatformBackend::SeccompTrap);
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            assert!(parse_args(["--run", "/bin/guest", "--platform=kvm"]).is_err());
            assert_eq!(
                run(&["--platform", "systrap"]).platform,
                PlatformBackend::SeccompTrap
            );
            assert_eq!(control("--platform=systrap"), PlatformBackend::SeccompTrap);
        }
    }

    #[test]
    fn parses_direct_image_mode() {
        let hex = format!("01{}", "ab".repeat(32));
        // Leading '+' in any 2-char chunk (which u8::from_str_radix accepted) must be rejected.
        let plus_hex = format!("+0{}", "ab".repeat(32));
        assert!(parse_args(["--image", &plus_hex, "--blob-dir", "/b"]).is_err());
        let cmd =
            parse_args(["--image", &hex, "--blob-dir", "/b", "--", "/bin/cat", "/x"]).unwrap();
        let mut wire = [0xabu8; BlobId::WIRE_LEN];
        wire[0] = 1;
        assert_eq!(
            cmd,
            WardenCommand::DirectImage(DirectImageArgs {
                image: BlobId::from_bytes(wire),
                blobs: BlobSource::Dir(PathBuf::from("/b")),
                platform: PlatformBackend::Auto,
                data_socket: None,
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                gpus: None,
                export_root: None,
                export_blob_dir: None,
                env: vec![],
                cwd: None,
                volumes: vec![],
                volume_epoch: PlacementEpoch(1),
                buckets: vec![],
                guest_args: vec![OsString::from("/bin/cat"), OsString::from("/x")],
            })
        );
        let with_data = parse_args([
            "--image",
            &hex,
            "--blob-dir",
            "/b",
            "--data-socket",
            "/tmp/d.sock",
        ])
        .unwrap();
        assert_eq!(
            with_data,
            WardenCommand::DirectImage(DirectImageArgs {
                image: BlobId::from_bytes(wire),
                blobs: BlobSource::Dir(PathBuf::from("/b")),
                platform: PlatformBackend::Auto,
                data_socket: Some(PathBuf::from("/tmp/d.sock")),
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                gpus: None,
                export_root: None,
                export_blob_dir: None,
                env: vec![],
                cwd: None,
                volumes: vec![],
                volume_epoch: PlacementEpoch(1),
                buckets: vec![],
                guest_args: vec![],
            })
        );
        let with_gpu = parse_args([
            "--image",
            &hex,
            "--blob-dir",
            "/b",
            "--gpu-broker",
            "/run/gpuio.sock",
            "--nvidia-driver",
            "580.196.11",
            "--nvidia-gpu",
            "minor=0,id=0x100,uuid=GPU-01020304-0506-0708-090a-0b0c0d0e0f10,pci=0000:01:00.0",
            "--nvidia-driver-layer",
            "/var/lib/rvisor/driver-layer",
        ])
        .unwrap();
        let WardenCommand::DirectImage(img_gpu) = with_gpu else {
            panic!("expected DirectImage");
        };
        let gpus = img_gpu.gpus.expect("GPUs parsed for --image");
        assert_eq!(gpus.broker, PathBuf::from("/run/gpuio.sock"));
        assert_eq!(
            gpus.driver_layer(),
            Some(std::path::Path::new("/var/lib/rvisor/driver-layer"))
        );
        assert!(
            parse_args([
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--gpu-broker",
                "/run/gpuio.sock",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--nvidia-driver-layer",
                "relative/path",
                "--gpu-broker",
                "/run/gpuio.sock",
                "--nvidia-driver",
                "580.196.11",
                "--nvidia-gpu",
                "minor=0,id=0x100,uuid=GPU-01020304-0506-0708-090a-0b0c0d0e0f10,pci=0000:01:00.0",
            ])
            .is_err()
        );
        assert!(parse_args(["--run", "/bin/a", "--data-socket"]).is_err());
        assert!(
            parse_args([
                "--run",
                "/bin/a",
                "--data-socket=/tmp/1",
                "--data-socket=/tmp/2"
            ])
            .is_err()
        );
        assert!(parse_args(["--image", &hex]).is_err());
        assert!(parse_args(["--image", "zz", "--blob-dir", "/b"]).is_err());
        assert!(parse_args(["--image", &hex, "--blob-dir", "/b", "--run", "/a"]).is_err());
        assert!(parse_args(["--image", &hex, "--blob-dir", "/b", "--rootfs", "/r"]).is_err());
        for net in [
            ["--job-id", "job-000g000000000002"],
            ["--nic-socket", "/n.sock"],
        ] {
            let err =
                parse_args(["--image", &hex, "--blob-dir", "/b", net[0], net[1]]).unwrap_err();
            assert!(err.contains(net[0]), "{err}");
        }

        let paged = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id",
            "job-001g00000000001a",
        ]);
        assert_eq!(
            paged.unwrap(),
            WardenCommand::DirectImage(DirectImageArgs {
                image: BlobId::from_bytes(wire),
                blobs: BlobSource::Pager {
                    socket: PathBuf::from("/p.sock"),
                    job_id: JobId::new(3, 42),
                },
                platform: PlatformBackend::Auto,
                data_socket: None,
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                gpus: None,
                export_root: None,
                export_blob_dir: None,
                env: vec![],
                cwd: None,
                volumes: vec![],
                volume_epoch: PlacementEpoch(1),
                buckets: vec![],
                guest_args: vec![],
            })
        );
        assert!(parse_args(["--image", &hex, "--pager-socket", "/p"]).is_err());
        assert!(parse_args(["--image", &hex, "--pager-socket", "/p", "--job-id", "x"]).is_err());
        for old_form in ["3:42", "JOB-001G00000000001A", "job-1a"] {
            let err = parse_args([
                "--image",
                &hex,
                "--pager-socket",
                "/p",
                "--job-id",
                old_form,
            ])
            .unwrap_err();
            assert!(err.contains("`--job-id` must be a job id"), "{err}");
        }
        assert!(
            parse_args([
                "--image",
                &hex,
                "--pager-socket",
                "/p",
                "--job-id",
                "job-000g000000000001",
                "--nic-socket",
                "/n.sock"
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--pager-socket",
                "/p",
                "--job-id",
                "job-000g000000000001"
            ])
            .is_err()
        );
        assert!(parse_args(["--run", "/a", "--pager-socket", "/p"]).is_err());
    }

    #[test]
    fn gpu_resume_stall_ms_is_a_control_mode_flag_within_the_exec_limit() {
        let control = |extra: &[&str]| {
            let base = [
                "--control-socket=/w.sock",
                "--blob-dir=/b",
                "--exit-journal=/j",
            ];
            parse_args(base.iter().chain(extra).copied())
        };
        for (extra, want) in [
            (&[][..], 180_000),
            (&["--gpu-resume-stall-ms", "500"][..], 500),
            (&["--gpu-resume-stall-ms=3600000"][..], 3_600_000),
        ] {
            let WardenCommand::ControlSocket(args) = control(extra).unwrap() else {
                panic!("expected ControlSocket");
            };
            assert_eq!(args.gpu_resume_stall_ms, want);
        }
        for bad in ["0", "3600001"] {
            let err = control(&["--gpu-resume-stall-ms", bad]).unwrap_err();
            assert!(err.contains("between 1 and 3600000"), "{err}");
        }
        let err = parse_args(["--run", "/bin/guest", "--gpu-resume-stall-ms=5"]).unwrap_err();
        assert!(err.contains("control-socket mode"), "{err}");
    }

    #[test]
    fn parses_pager_socket_in_control_mode() {
        let cmd = parse_args([
            "--control-socket=/w.sock",
            "--blob-dir=/b",
            "--exit-journal=/j",
            "--pager-socket=/p.sock",
        ])
        .unwrap();
        let WardenCommand::ControlSocket(args) = cmd else {
            panic!("expected ControlSocket, got {cmd:?}");
        };
        assert_eq!(args.pager_socket, Some(PathBuf::from("/p.sock")));
        assert!(
            parse_args([
                "--control-socket=/w.sock",
                "--blob-dir=/b",
                "--exit-journal=/j",
                "--pager-socket=/p.sock",
                "--job-id=job-000g000000000001",
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_job_dir_defaults_and_overrides() {
        let cmd = parse_args([
            "--job-dir",
            "/run/rvisor/jobs/0001-000000000000002a",
            "--blob-dir",
            "/var/lib/rvisor/blobs",
        ])
        .unwrap();
        assert_eq!(
            cmd,
            WardenCommand::ControlSocket(ControlSocketArgs {
                control_socket: PathBuf::from("/run/rvisor/jobs/0001-000000000000002a/warden.sock"),
                blob_dir: PathBuf::from("/var/lib/rvisor/blobs"),
                exit_journal: PathBuf::from("/run/rvisor/jobs/0001-000000000000002a/exit.journal"),
                pager_socket: None,
                platform: PlatformBackend::Auto,
                nic_socket: None,
                net_policy_enforced: false,
                data_socket: None,
                data_worker_socket: None,
                data_namespace: None,
                guest_cgroup: None,
                gpus: None,
                gpu_resume_stall_ms: 180_000,
                export_root: Some(PathBuf::from(
                    "/run/rvisor/jobs/0001-000000000000002a/root-export.id"
                )),
                export_root_from_job_dir: true,
                export_blob_dir: None,
                volumes: vec![],
                buckets: vec![],
            })
        );

        let overridden = parse_args([
            "--job-dir=/run/rvisor/jobs/0001-000000000000002a",
            "--control-socket=/custom/ctrl.sock",
            "--exit-journal=/custom/exit.journal",
            "--blob-dir=/var/lib/rvisor/blobs",
        ])
        .unwrap();
        let WardenCommand::ControlSocket(args) = overridden else {
            panic!("expected ControlSocket");
        };
        assert_eq!(args.control_socket, PathBuf::from("/custom/ctrl.sock"));
        assert_eq!(args.exit_journal, PathBuf::from("/custom/exit.journal"));
        assert_eq!(
            args.export_root,
            Some(PathBuf::from(
                "/run/rvisor/jobs/0001-000000000000002a/root-export.id"
            ))
        );

        // --job-dir without --blob-dir fails; combining with --run or --image fails.
        assert!(parse_args(["--job-dir", "/tmp/job"]).is_err());
        assert!(parse_args(["--job-dir", "/tmp/job", "--run", "/bin/a"]).is_err());
        assert!(parse_args(["--job-dir", "/tmp/a", "--job-dir", "/tmp/b"]).is_err());
    }

    #[test]
    fn version_text_uses_monotonic_vn_tag() {
        assert_eq!(version_text(), "rvisor-warden v1");
    }

    #[test]
    fn data_worker_socket_requires_a_job_id_in_direct_modes() {
        let hex = format!("01{}", "ab".repeat(32));
        for args in [
            vec!["--run", "/bin/guest", "--data-worker-socket=/tmp/wd.sock"],
            vec![
                "--image",
                hex.as_str(),
                "--blob-dir=/b",
                "--data-worker-socket=/tmp/wd.sock",
            ],
            vec![
                "--image",
                hex.as_str(),
                "--pager-socket=/p.sock",
                "--data-worker-socket=/tmp/wd.sock",
            ],
        ] {
            let err = parse_args(args.clone()).unwrap_err();
            assert!(
                err.contains("`--data-worker-socket` requires `--job-id"),
                "{args:?}: {err}"
            );
        }

        let WardenCommand::DirectImage(img) = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-001g00000000001a",
            "--data-worker-socket=/tmp/wd.sock",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(
            img.blobs,
            BlobSource::Pager {
                socket: PathBuf::from("/p.sock"),
                job_id: JobId::new(3, 42),
            }
        );
        assert_eq!(img.data_worker_socket, Some(PathBuf::from("/tmp/wd.sock")));

        // `--data-socket` reaches the data service as the guest's own client and needs no job id.
        assert!(parse_args(["--run", "/bin/guest", "--data-socket=/tmp/d.sock"]).is_ok());
    }

    #[test]
    fn parses_and_validates_data_worker_socket_and_namespace() {
        let cmd = parse_args([
            "--run",
            "/bin/guest",
            "--job-id",
            "job-001g00000000001a",
            "--data-worker-socket",
            "/tmp/worker-data.sock",
            "--data-namespace",
            "ns-alpha",
        ])
        .unwrap();
        let WardenCommand::DirectRun(args) = cmd else {
            panic!("expected DirectRun");
        };
        assert_eq!(args.net.job_id, Some(JobId::new(3, 42)));
        assert_eq!(args.data_socket, None);
        assert_eq!(
            args.data_worker_socket,
            Some(PathBuf::from("/tmp/worker-data.sock"))
        );
        assert_eq!(args.data_namespace.as_deref(), Some("ns-alpha"));

        let ctrl = parse_args([
            "--control-socket=/w.sock",
            "--blob-dir=/b",
            "--exit-journal=/j",
            "--data-worker-socket=/tmp/wd.sock",
            "--data-namespace=ns-beta",
        ])
        .unwrap();
        let WardenCommand::ControlSocket(cargs) = ctrl else {
            panic!("expected ControlSocket");
        };
        assert_eq!(
            cargs.data_worker_socket,
            Some(PathBuf::from("/tmp/wd.sock"))
        );
        assert_eq!(cargs.data_namespace.as_deref(), Some("ns-beta"));

        // Mutually exclusive: --data-socket and --data-worker-socket
        let err = parse_args([
            "--run",
            "/bin/guest",
            "--data-socket=/tmp/a.sock",
            "--data-worker-socket=/tmp/b.sock",
        ])
        .unwrap_err();
        assert!(err.contains("mutually exclusive"), "{err}");

        // --data-namespace without either data socket
        let err = parse_args(["--run", "/bin/guest", "--data-namespace=ns-a"]).unwrap_err();
        assert!(err.contains("--data-namespace"), "{err}");

        // Empty namespace rejected (both forms)
        assert!(
            parse_args([
                "--run",
                "/bin/guest",
                "--data-socket=/tmp/a.sock",
                "--data-namespace",
                ""
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--run",
                "/bin/guest",
                "--data-socket=/tmp/a.sock",
                "--data-namespace="
            ])
            .is_err()
        );
        // Oversized namespace rejected
        let long_ns = "a".repeat(MAX_NAME_LEN + 1);
        assert!(
            parse_args([
                "--run",
                "/bin/guest",
                "--data-socket=/tmp/a.sock",
                "--data-namespace",
                &long_ns
            ])
            .is_err()
        );
        // Duplicate flags rejected
        assert!(
            parse_args([
                "--run",
                "/bin/guest",
                "--data-worker-socket=/tmp/a",
                "--data-worker-socket=/tmp/b"
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--run",
                "/bin/guest",
                "--data-socket=/tmp/a",
                "--data-namespace=a",
                "--data-namespace=b"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_guest_cgroup_flag_in_all_modes_and_rejects_duplicates() {
        // Control-socket mode: `--guest-cgroup <path>`
        let WardenCommand::ControlSocket(ctrl) = parse_args([
            "--job-dir",
            "/run/rvisor/jobs/job-1",
            "--blob-dir",
            "/var/lib/rvisor/blobs",
            "--guest-cgroup",
            "/sys/fs/cgroup/rvisor.slice/job-1-2-0-3/guest",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(
            ctrl.guest_cgroup,
            Some(PathBuf::from(
                "/sys/fs/cgroup/rvisor.slice/job-1-2-0-3/guest"
            ))
        );

        // Direct run mode: `--guest-cgroup=<path>`
        let WardenCommand::DirectRun(run) = parse_args([
            "--run",
            "/bin/guest",
            "--guest-cgroup=/sys/fs/cgroup/rvisor.slice/job-1-2-0-3/guest",
        ])
        .unwrap() else {
            panic!("expected DirectRun");
        };
        assert_eq!(
            run.guest_cgroup,
            Some(PathBuf::from(
                "/sys/fs/cgroup/rvisor.slice/job-1-2-0-3/guest"
            ))
        );

        // Direct image mode: `--guest-cgroup <path>`
        let hex = format!("01{}", "ab".repeat(32));
        let WardenCommand::DirectImage(img) = parse_args([
            "--image",
            &hex,
            "--blob-dir",
            "/b",
            "--guest-cgroup",
            "/sys/fs/cgroup/rvisor.slice/job-1-2-0-3/guest",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(
            img.guest_cgroup,
            Some(PathBuf::from(
                "/sys/fs/cgroup/rvisor.slice/job-1-2-0-3/guest"
            ))
        );

        // Missing value, empty value, and duplicates rejected.
        assert!(parse_args(["--run", "/bin/guest", "--guest-cgroup"]).is_err());
        assert!(parse_args(["--run", "/bin/guest", "--guest-cgroup", ""]).is_err());
        assert!(parse_args(["--run", "/bin/guest", "--guest-cgroup="]).is_err());
        assert!(
            parse_args([
                "--run",
                "/bin/guest",
                "--guest-cgroup",
                "/sys/fs/cgroup/a/guest",
                "--guest-cgroup=/sys/fs/cgroup/b/guest",
            ])
            .is_err()
        );
    }

    #[test]
    fn root_export_cli_parses_in_image_and_control_modes_and_rejects_elsewhere() {
        let hex = format!("01{}", "ab".repeat(32));

        let WardenCommand::DirectImage(img) = parse_args([
            "--image",
            &hex,
            "--blob-dir",
            "/b",
            "--export-root",
            "/tmp/exported.id",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(img.export_root, Some(PathBuf::from("/tmp/exported.id")));

        let WardenCommand::DirectImage(img_eq) = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-000g000000000002",
            "--export-root=/tmp/exported2.id",
            "--",
            "--export-root",
            "guest-arg",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(img_eq.export_root, Some(PathBuf::from("/tmp/exported2.id")));
        assert_eq!(
            img_eq.guest_args,
            vec![OsString::from("--export-root"), OsString::from("guest-arg")]
        );

        let WardenCommand::ControlSocket(ctrl_job) = parse_args([
            "--job-dir",
            "/run/rvisor/jobs/job-1",
            "--blob-dir",
            "/var/lib/rvisor/blobs",
            "--export-root",
            "/run/rvisor/jobs/job-1/export.id",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(
            ctrl_job.export_root,
            Some(PathBuf::from("/run/rvisor/jobs/job-1/export.id"))
        );

        let WardenCommand::ControlSocket(ctrl_sock) = parse_args([
            "--control-socket=/w.sock",
            "--blob-dir=/b",
            "--exit-journal=/j",
            "--export-root=/e",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(ctrl_sock.export_root, Some(PathBuf::from("/e")));

        // Rejected with `--run`, `--rootfs`, alone, empty, missing, or duplicated.
        assert!(parse_args(["--run", "/bin/guest", "--export-root", "/tmp/out"]).is_err());
        assert!(
            parse_args([
                "--rootfs",
                "/srv/root",
                "--run",
                "/bin/guest",
                "--export-root=/tmp/out",
            ])
            .is_err()
        );
        assert!(parse_args(["--rootfs", "/srv/root", "--export-root", "/tmp/out"]).is_err());
        assert!(parse_args(["--export-root", "/tmp/out"]).is_err());
        assert!(parse_args(["--image", &hex, "--blob-dir", "/b", "--export-root"]).is_err());
        assert!(parse_args(["--image", &hex, "--blob-dir", "/b", "--export-root", ""]).is_err());
        assert!(parse_args(["--image", &hex, "--blob-dir", "/b", "--export-root="]).is_err());
        assert!(
            parse_args([
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--export-root",
                "/a",
                "--export-root=/b",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--job-dir",
                "/j",
                "--blob-dir",
                "/b",
                "--export-root=/a",
                "--export-root=/b",
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_and_rejects_image_env_cwd_and_export_blob_dir() {
        let hex = format!("01{}", "ab".repeat(32));

        // --env: repeatable, both forms, empty value and embedded '=' allowed, -- passes through.
        let WardenCommand::DirectImage(img) = parse_args([
            "--image",
            &hex,
            "--blob-dir",
            "/b",
            "--env",
            "FOO=bar",
            "--env=EMPTY=",
            "--env",
            "EQ=a=b",
            "--cwd",
            "/app/sub",
            "--export-root",
            "/tmp/out.id",
            "--export-blob-dir",
            "/tmp/export-blobs",
            "--",
            "--env",
            "not-a-flag",
            "--cwd",
            "rel",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(img.env, vec!["FOO=bar", "EMPTY=", "EQ=a=b"]);
        assert_eq!(img.cwd.as_deref(), Some("/app/sub"));
        assert_eq!(img.export_root, Some(PathBuf::from("/tmp/out.id")));
        assert_eq!(
            img.export_blob_dir,
            Some(PathBuf::from("/tmp/export-blobs"))
        );
        assert_eq!(
            img.guest_args,
            vec![
                OsString::from("--env"),
                OsString::from("not-a-flag"),
                OsString::from("--cwd"),
                OsString::from("rel"),
            ]
        );

        // --cwd= and --export-blob-dir= forms, and control-socket mode with --export-blob-dir.
        let WardenCommand::DirectImage(img_eq) = parse_args([
            "--image",
            &hex,
            "--blob-dir",
            "/b",
            "--cwd=/",
            "--export-root=/tmp/out.id",
            "--export-blob-dir=/tmp/exp",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(img_eq.cwd.as_deref(), Some("/"));
        assert_eq!(img_eq.export_blob_dir, Some(PathBuf::from("/tmp/exp")));

        let WardenCommand::ControlSocket(ctrl) = parse_args([
            "--job-dir=/j",
            "--blob-dir=/b",
            "--export-root=/tmp/out.id",
            "--export-blob-dir=/tmp/exp",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(ctrl.export_root, Some(PathBuf::from("/tmp/out.id")));
        assert!(!ctrl.export_root_from_job_dir);
        assert_eq!(ctrl.export_blob_dir, Some(PathBuf::from("/tmp/exp")));

        let WardenCommand::ControlSocket(ctrl_default) = parse_args([
            "--job-dir=/j",
            "--blob-dir=/b",
            "--export-blob-dir=/tmp/exp",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(
            ctrl_default.export_root,
            Some(PathBuf::from("/j/root-export.id"))
        );
        assert!(ctrl_default.export_root_from_job_dir);
        assert_eq!(
            ctrl_default.export_blob_dir,
            Some(PathBuf::from("/tmp/exp"))
        );

        // --env rejections: missing value, missing '=', empty key, NUL, wrong mode.
        for bad in [
            vec!["--image", &hex, "--blob-dir", "/b", "--env"],
            vec!["--image", &hex, "--blob-dir", "/b", "--env", "NO_EQUALS"],
            vec!["--image", &hex, "--blob-dir", "/b", "--env=NO_EQUALS"],
            vec!["--image", &hex, "--blob-dir", "/b", "--env", "=val"],
            vec!["--image", &hex, "--blob-dir", "/b", "--env==val"],
            vec!["--image", &hex, "--blob-dir", "/b", "--env="],
            vec!["--image", &hex, "--blob-dir", "/b", "--env", "A=b\0c"],
            vec!["--image", &hex, "--blob-dir", "/b", "--env=A\0=b"],
            vec!["--run", "/bin/guest", "--env", "A=1"],
            vec!["--job-dir=/j", "--blob-dir=/b", "--env", "A=1"],
            vec!["--env", "A=1"],
        ] {
            assert!(parse_args(bad.clone()).is_err(), "expected err for {bad:?}");
        }

        // --cwd rejections: missing, empty, relative, NUL, duplicate, wrong mode.
        for bad in [
            vec!["--image", &hex, "--blob-dir", "/b", "--cwd"],
            vec!["--image", &hex, "--blob-dir", "/b", "--cwd", ""],
            vec!["--image", &hex, "--blob-dir", "/b", "--cwd="],
            vec!["--image", &hex, "--blob-dir", "/b", "--cwd", "rel/dir"],
            vec!["--image", &hex, "--blob-dir", "/b", "--cwd=rel/dir"],
            vec!["--image", &hex, "--blob-dir", "/b", "--cwd", "/a\0b"],
            vec![
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--cwd",
                "/a",
                "--cwd=/b",
            ],
            vec!["--run", "/bin/guest", "--cwd", "/tmp"],
            vec!["--job-dir=/j", "--blob-dir=/b", "--cwd", "/tmp"],
            vec!["--cwd", "/tmp"],
        ] {
            assert!(parse_args(bad.clone()).is_err(), "expected err for {bad:?}");
        }

        // --export-blob-dir rejections: without --export-root, empty, missing, duplicate, --run.
        for bad in [
            vec![
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--export-blob-dir",
                "/e",
            ],
            vec![
                "--control-socket=/s",
                "--blob-dir=/b",
                "--exit-journal=/j",
                "--export-blob-dir=/e",
            ],
            vec![
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--export-root=/o",
                "--export-blob-dir",
            ],
            vec![
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--export-root=/o",
                "--export-blob-dir",
                "",
            ],
            vec![
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--export-root=/o",
                "--export-blob-dir=",
            ],
            vec![
                "--image",
                &hex,
                "--blob-dir",
                "/b",
                "--export-root=/o",
                "--export-blob-dir=/a",
                "--export-blob-dir=/b",
            ],
            vec![
                "--run",
                "/bin/guest",
                "--export-root=/o",
                "--export-blob-dir=/e",
            ],
            vec!["--run", "/bin/guest", "--export-blob-dir=/e"],
        ] {
            assert!(parse_args(bad.clone()).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn parses_volume_flags_in_image_and_control_modes() {
        let hex = format!("01{}", "ab".repeat(32));
        let WardenCommand::DirectImage(img) = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-0010000000000009",
            "--volume",
            "42,/mnt/data",
            "--volume=99,/mnt/ro,ro",
            "--volume-epoch",
            "7",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(img.volume_epoch, PlacementEpoch(7));
        assert_eq!(
            img.volumes,
            vec![
                VolumeMountSpec {
                    volume_id: 42,
                    path: "/mnt/data".into(),
                    read_only: false,
                },
                VolumeMountSpec {
                    volume_id: 99,
                    path: "/mnt/ro".into(),
                    read_only: true,
                },
            ]
        );

        // Default epoch in `--image` mode is 1, and `--volume-epoch=` form works.
        let WardenCommand::DirectImage(default_epoch) = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-0010000000000009",
            "--volume=7,/data/vol",
        ])
        .unwrap() else {
            panic!("expected DirectImage");
        };
        assert_eq!(default_epoch.volume_epoch, PlacementEpoch(1));

        // Control-socket mode accepts repeatable `--volume` with `--pager-socket`.
        let WardenCommand::ControlSocket(ctrl) = parse_args([
            "--control-socket=/w.sock",
            "--blob-dir=/b",
            "--exit-journal=/j",
            "--pager-socket=/p.sock",
            "--volume",
            "10,/var/shared",
            "--volume=11,/var/shared-ro,ro",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(ctrl.volumes.len(), 2);
        assert_eq!(ctrl.volumes[0].volume_id, 10);
        assert!(!ctrl.volumes[0].read_only);
        assert_eq!(ctrl.volumes[1].volume_id, 11);
        assert!(ctrl.volumes[1].read_only);

        let WardenCommand::ControlSocket(ctrl_explicit) =
            parse_args(["--job-dir=/j", "--blob-dir=/b", "--export-root=/x/out.id"]).unwrap()
        else {
            panic!("expected ControlSocket");
        };
        assert_eq!(ctrl_explicit.export_root, Some(PathBuf::from("/x/out.id")));
        assert!(!ctrl_explicit.export_root_from_job_dir);

        // `--job-dir` with `--pager-socket` and `--volume` parses: the export-with-volume check
        // runs before the `--job-dir` default `root-export.id` path is filled in.
        let WardenCommand::ControlSocket(ctrl_job) = parse_args([
            "--job-dir=/j",
            "--blob-dir=/b",
            "--pager-socket=/p.sock",
            "--volume=10,/var/shared",
        ])
        .unwrap() else {
            panic!("expected ControlSocket");
        };
        assert_eq!(
            ctrl_job.export_root,
            Some(PathBuf::from("/j/root-export.id"))
        );
        assert!(ctrl_job.export_root_from_job_dir);
        assert_eq!(ctrl_job.volumes.len(), 1);
        assert_eq!(ctrl_job.volumes[0].volume_id, 10);

        // Paths that merely share a prefix with reserved dirs are allowed.
        assert!(
            parse_args([
                "--image",
                &hex,
                "--pager-socket=/p.sock",
                "--job-id=job-000g000000000001",
                "--volume=1,/proc2",
                "--volume=2,/system",
                "--volume=3,/device",
                "--volume=4,/run/rvisor2",
            ])
            .is_ok()
        );
    }

    #[test]
    fn rejects_invalid_volume_flags_and_paths() {
        let hex = format!("01{}", "ab".repeat(32));

        // Malformed specs and options.
        for bad in [
            "",
            "42",
            ",/mnt/v",
            "abc,/mnt/v",
            "-1,/mnt/v",
            "42,/mnt/v,rw",
            "42,/mnt/v,",
            "42,/mnt/v,ro,extra",
            "42,relative/path",
            "42,/",
            "42,/mnt/v/",
            "42,/mnt//v",
            "42,/mnt/./v",
            "42,/mnt/../v",
            "42,/proc",
            "42,/proc/foo",
            "42,/sys",
            "42,/sys/fs",
            "42,/dev",
            "42,/dev/shm",
            "42,/run/rvisor",
            "42,/run/rvisor/data",
        ] {
            let err = parse_args([
                "--image",
                &hex,
                "--pager-socket=/p.sock",
                "--job-id=job-000g000000000001",
                "--volume",
                bad,
            ])
            .unwrap_err();
            assert!(!err.is_empty(), "bad={bad:?}");
        }

        // Duplicate guest paths are rejected (even for different volume IDs).
        let dup_err = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-000g000000000001",
            "--volume=1,/mnt/shared",
            "--volume=2,/mnt/shared",
        ])
        .unwrap_err();
        assert!(dup_err.contains("duplicate"), "{dup_err}");

        // Mode & dependency checks.
        assert!(parse_args(["--run", "/bin/guest", "--volume=1,/mnt/v"]).is_err());
        assert!(parse_args(["--run", "/bin/guest", "--volume-epoch=2"]).is_err());
        assert!(parse_args(["--image", &hex, "--blob-dir=/b", "--volume=1,/mnt/v"]).is_err());
        assert!(
            parse_args([
                "--control-socket=/w.sock",
                "--blob-dir=/b",
                "--exit-journal=/j",
                "--volume=1,/mnt/v",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--control-socket=/w.sock",
                "--blob-dir=/b",
                "--exit-journal=/j",
                "--pager-socket=/p.sock",
                "--volume=1,/mnt/v",
                "--volume-epoch=2",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--image",
                &hex,
                "--pager-socket=/p.sock",
                "--job-id=job-000g000000000001",
                "--volume-epoch=1",
                "--volume-epoch=2",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--image",
                &hex,
                "--pager-socket=/p.sock",
                "--job-id=job-000g000000000001",
                "--volume-epoch=nope",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--image",
                &hex,
                "--pager-socket=/p.sock",
                "--job-id=job-000g000000000001",
                "--volume=1,/mnt/v",
                "--export-root=/o",
            ])
            .is_err()
        );
        assert!(parse_args(["--image", &hex, "--volume"]).is_err());
        assert!(parse_args(["--image", &hex, "--volume-epoch"]).is_err());
    }

    #[test]
    fn rejects_overlapping_volume_paths_and_allows_sibling_prefix() {
        let hex = format!("01{}", "ab".repeat(32));

        let parent_then_child = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-000g000000000001",
            "--volume=1,/mnt/v",
            "--volume=2,/mnt/v/sub",
        ])
        .unwrap_err();
        assert!(
            parent_then_child.contains("overlapping"),
            "{parent_then_child}"
        );

        let child_then_parent = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-000g000000000001",
            "--volume=1,/mnt/v/sub",
            "--volume=2,/mnt/v",
        ])
        .unwrap_err();
        assert!(
            child_then_parent.contains("overlapping"),
            "{child_then_parent}"
        );

        let sibling_ok = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-000g000000000001",
            "--volume=1,/mnt/v",
            "--volume=2,/mnt/v2",
        ]);
        assert!(sibling_ok.is_ok(), "{sibling_ok:?}");

        let sibling_rev_ok = parse_args([
            "--image",
            &hex,
            "--pager-socket=/p.sock",
            "--job-id=job-000g000000000001",
            "--volume=1,/mnt/v2",
            "--volume=2,/mnt/v",
        ]);
        assert!(sibling_rev_ok.is_ok(), "{sibling_rev_ok:?}");
    }
}
