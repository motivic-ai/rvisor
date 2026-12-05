//! What the worker knows about the `vivid` runtime: whether this host can run the monitor,
//! and the monitor's command line. Device and ioctl knowledge stays in the monitor.

use std::fs;
use std::io::{self, ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, hex_encode};
use rvisor_image::{RootLower, build_root_upper, ensure_root_lower};
use rvisor_protocol::{HostProbe, SpawnSource};

use crate::cli::VividConfig;

/// Host tools a Vivid job's writable root disk is made and read with.
const DISK_TOOLS: [&str; 2] = ["mke2fs", "debugfs"];
const MAX_PROBE_LINE: usize = 4096;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// What this worker advertises for the runtime (`HostProbe::vivid`,
/// `HostProbe::vivid_partial_restore`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VividCaps {
    pub partial_restore: bool,
    pub overlay: bool,
    pub agent: bool,
}

#[cfg(test)]
impl VividCaps {
    /// A monitor that runs no image job.
    pub(crate) const PLAIN: Self = Self {
        partial_restore: true,
        overlay: false,
        agent: false,
    };
}

/// Ask the monitor what this host can do. `Err` says why no Vivid job can run here.
///
/// `<monitor> --probe` exits 0 and prints one line of `key=value` words. The worker reads
/// `kvm=1` (required), `userfaultfd=1`, `overlay=1` and `agent=1`.
pub fn probe(
    config: &VividConfig,
    has_kvm: bool,
    tool_dirs: &[PathBuf],
) -> Result<VividCaps, String> {
    if !has_kvm {
        return Err("/dev/kvm is not usable".into());
    }
    for tool in DISK_TOOLS {
        if !tool_dirs.iter().any(|dir| may_execute(&dir.join(tool))) {
            return Err(format!("no executable `{tool}` on PATH"));
        }
    }
    let line = run_probe(&config.monitor_bin, PROBE_TIMEOUT)?;
    let says = |key: &str| {
        line.split_whitespace()
            .any(|word| word.split_once('=') == Some((key, "1")))
    };
    if !says("kvm") {
        return Err(format!(
            "the monitor's probe does not say `kvm=1`: `{line}`"
        ));
    }
    Ok(VividCaps {
        partial_restore: says("userfaultfd"),
        overlay: says("overlay"),
        agent: says("agent"),
    })
}

/// Sets in `host` what the probe found, and returns the monitor to run Vivid jobs with.
/// A job is placed only on a worker with both capabilities, so the monitor is kept only then.
pub(crate) fn advertise(
    config: Option<VividConfig>,
    host: &mut HostProbe,
    tool_dirs: &[PathBuf],
) -> Option<Monitor> {
    let config = config?;
    match probe(&config, host.has_kvm, tool_dirs) {
        Ok(caps) => {
            host.vivid = true;
            host.vivid_partial_restore = caps.partial_restore;
            if !caps.partial_restore {
                eprintln!(
                    "rvisor-worker: this worker will not run vivid jobs: the monitor's probe does not say `userfaultfd=1`"
                );
            }
            caps.partial_restore.then(|| Monitor::new(config, caps))
        }
        Err(why) => {
            eprintln!("rvisor-worker: this worker will not run vivid jobs: {why}");
            None
        }
    }
}

pub(crate) struct Monitor {
    pub bin: PathBuf,
    args: Vec<String>,
    images: Result<ImageCache, String>,
}

struct ImageCache {
    dir: PathBuf,
    initrd: PathBuf,
    upper_mib: u64,
}

fn link_root_lower(lower: RootLower, dest: &Path) -> io::Result<()> {
    let path = lower.path.display();
    lower
        .file
        .set_permissions(fs::Permissions::from_mode(0o444))
        .map_err(|e| io::Error::other(format!("chmod {path}: {e}")))?;
    let verified = lower
        .file
        .metadata()
        .map_err(|e| io::Error::other(format!("stat {path}: {e}")))?;
    fs::hard_link(&lower.path, dest).map_err(|e| {
        let why = format!("hard link {path} to {}: {e}", dest.display());
        io::Error::new(e.kind(), why)
    })?;
    let linked = fs::symlink_metadata(dest);
    if linked
        .as_ref()
        .is_ok_and(|m| m.is_file() && m.dev() == verified.dev() && m.ino() == verified.ino())
    {
        return Ok(());
    }
    let _ = fs::remove_file(dest);
    Err(io::Error::other(format!(
        "{} is not the verified lower {path}",
        dest.display()
    )))
}

fn link_job_lower(
    dest: &Path,
    mut ensure: impl FnMut() -> Result<RootLower, String>,
) -> Result<(), String> {
    match link_root_lower(ensure()?, dest) {
        Err(e) if e.kind() == ErrorKind::NotFound => link_root_lower(ensure()?, dest),
        result => result,
    }
    .map_err(|e| e.to_string())
}

impl Monitor {
    pub(crate) fn new(config: VividConfig, caps: VividCaps) -> Self {
        let images = (|| {
            let dir = config.cache_dir.ok_or("missing --vivid-cache-dir")?;
            let initrd = config.initrd.ok_or("missing --vivid-initrd")?;
            if !initrd.is_file() {
                return Err(format!("missing --vivid-initrd file {}", initrd.display()));
            }
            fs::File::open(&initrd)
                .map_err(|e| format!("--vivid-initrd {}: {e}", initrd.display()))?;
            for (word, said) in [("overlay=1", caps.overlay), ("agent=1", caps.agent)] {
                if !said {
                    return Err(format!("the monitor's probe does not say `{word}`"));
                }
            }
            Ok(ImageCache {
                dir,
                initrd,
                upper_mib: config.upper_mib,
            })
        })();
        if let Err(why) = &images {
            eprintln!("rvisor-worker: this worker will not run vivid image jobs: {why}");
        }
        Self {
            bin: config.monitor_bin,
            args: config.monitor_args,
            images,
        }
    }

    pub(crate) fn cache_dir(&self) -> Option<&Path> {
        self.images.as_ref().ok().map(|c| c.dir.as_path())
    }

    pub(crate) fn prepare_disks(
        &self,
        source: SpawnSource,
        blob_dir: &Path,
        job_dir: &Path,
    ) -> Result<Option<Disks>, String> {
        let SpawnSource::ColdBoot { spec } = source else {
            return Ok(None);
        };
        if spec.is_zero() {
            return Ok(None);
        }
        let store = LocalDirStore::open(blob_dir).map_err(|e| format!("blob directory: {e}"))?;
        let image = store
            .get_cold_boot_spec(&spec)
            .map_err(|e| format!("cold-boot spec {}: {e}", hex_encode(&spec.digest)))?
            .image;
        let cache = self.images.as_ref().map_err(Clone::clone)?;
        let lower = job_dir.join("lower.erofs");
        link_job_lower(&lower, || {
            ensure_root_lower(&store, &image, &cache.dir).map_err(|e| {
                format!(
                    "image {} in cache {}: {e}",
                    hex_encode(&image.digest),
                    cache.dir.display()
                )
            })
        })?;
        let upper = job_dir.join("upper.ext4");
        build_root_upper(cache.upper_mib << 20, &upper).map_err(|e| e.to_string())?;
        Ok(Some(Disks {
            initrd: cache.initrd.clone(),
            lower,
            upper,
        }))
    }
}

pub(crate) struct Disks {
    initrd: PathBuf,
    lower: PathBuf,
    upper: PathBuf,
}

/// Whether this process may execute the file at `path`. The mode bits alone do not say: an
/// owner without its own execute bit is refused whatever the other classes have.
fn may_execute(path: &Path) -> bool {
    if !path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Access, AtFlags, CWD, accessat};
        accessat(CWD, path, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    true
}

fn run_probe(monitor_bin: &Path, timeout: Duration) -> Result<String, String> {
    let name = monitor_bin.display();
    let deadline = Instant::now() + timeout;
    // A socket and not a pipe: its reads take a timeout, so this thread reads it, and nothing
    // of the worker's reads on when a process the probe started keeps the other end open.
    let start = || -> io::Result<(Child, UnixStream)> {
        let (ours, theirs) = UnixStream::pair()?;
        let child = Command::new(monitor_bin)
            .arg("--probe")
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::inherit())
            .spawn()?;
        Ok((child, ours))
    };
    let (mut child, mut out) =
        start().map_err(|err| format!("`{name} --probe` did not start: {err}"))?;
    let result = read_probe(&mut child, &mut out, deadline, timeout);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result.map_err(|err| format!("`{name} --probe`: {err}"))
}

/// The first line the probe wrote, once it has exited with status 0. What follows the line is
/// read and dropped while the probe runs, so a probe that writes more is not left blocked.
fn read_probe(
    child: &mut Child,
    out: &mut UnixStream,
    deadline: Instant,
    timeout: Duration,
) -> io::Result<String> {
    let mut line = Vec::new();
    let mut line_ended = false;
    let mut buf = [0u8; 4096];
    loop {
        let exited = match child.try_wait()? {
            Some(status) if !status.success() => {
                return Err(io::Error::other(format!("ended with {status}")));
            }
            status => status.is_some(),
        };
        if exited && line_ended {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::other(format!("did not finish in {timeout:?}")));
        }
        let wait = remaining.min(Duration::from_millis(5));
        out.set_read_timeout(Some(wait))?;
        match out.read(&mut buf) {
            // A probe that has exited wrote all it had: what a process it left behind writes
            // later is not its line.
            Ok(0) if exited => break,
            Ok(0) => thread::sleep(wait),
            Ok(n) if !line_ended => {
                let end = buf[..n].iter().position(|&b| b == b'\n');
                line.extend_from_slice(&buf[..end.unwrap_or(n)]);
                line_ended = end.is_some();
                if line.len() > MAX_PROBE_LINE {
                    return Err(io::Error::other("probe line exceeds 4096 bytes"));
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if exited {
                    break;
                }
            }
            Err(err) => return Err(err),
        }
    }
    if line.is_empty() {
        return Err(io::Error::other("empty probe line"));
    }
    String::from_utf8(line).map_err(io::Error::other)
}

/// The monitor's arguments for one job, before the configured ones. Not a warden's: the
/// monitor refuses every warden flag it does not know.
pub(crate) fn monitor_args(
    monitor: &Monitor,
    job_dir: &Path,
    control_socket: &Path,
    exit_journal: &Path,
    disks: Option<Disks>,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "--job-dir".into(),
        job_dir.into(),
        "--control-socket".into(),
        control_socket.into(),
        "--exit-journal".into(),
        exit_journal.into(),
    ];
    if let Some(disks) = disks {
        args.extend([
            "--initrd".into(),
            disks.initrd.into(),
            "--lower-disk".into(),
            disks.lower.into(),
            "--upper-disk".into(),
            disks.upper.into(),
            // The image's init serves the guest agent, and Ready waits for it.
            "--agent".into(),
        ]);
    }
    args.extend(monitor.args.iter().map(Into::into));
    args
}

#[cfg(test)]
pub(crate) fn write_script(path: &Path, body: &str) {
    assert!(
        Command::new("/bin/sh")
            .args([
                "-c",
                r#"printf '%s' "$2" > "$1" && chmod 755 "$1""#,
                "write-script"
            ])
            .arg(path)
            .arg(format!("#!/bin/sh\n{body}\n"))
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(all(test, unix))]
#[path = "vivid_test.rs"]
mod tests;
