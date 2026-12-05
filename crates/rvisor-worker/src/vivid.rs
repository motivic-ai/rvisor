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
/// `HostProbe::vivid_partial_restore`, `HostProbe::vivid_machine_view_digest`,
/// `HostProbe::vivid_cpu_tags`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VividCaps {
    pub partial_restore: bool,
    pub overlay: bool,
    pub agent: bool,
    pub machine_view_digest: [u8; 32],
    pub cpu_tags: Vec<String>,
}

#[cfg(test)]
impl VividCaps {
    /// A monitor that runs no image job.
    pub(crate) const PLAIN: Self = Self {
        partial_restore: true,
        overlay: false,
        agent: false,
        machine_view_digest: [0; 32],
        cpu_tags: Vec::new(),
    };
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], String> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(format!(
            "expected 64 hex characters for `view=`, got {}",
            bytes.len()
        ));
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = nibble(bytes[i * 2])
            .ok_or_else(|| format!("malformed hex character in `view={hex}`"))?;
        let lo = nibble(bytes[i * 2 + 1])
            .ok_or_else(|| format!("malformed hex character in `view={hex}`"))?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

/// Ask the monitor what this host can do. `Err` says why no Vivid job can run here.
///
/// `<monitor> --probe` exits 0 and prints one line of `key=value` words. The worker reads
/// `kvm=1` (required), `userfaultfd=1`, `overlay=1`, `agent=1`, optional `view=<64-hex>`,
/// and optional `cpu_tags=<csv>`.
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
    let mut machine_view_digest = [0u8; 32];
    let mut cpu_tags = Vec::new();
    for word in line.split_whitespace() {
        if let Some((key, val)) = word.split_once('=') {
            match key {
                "view" => {
                    machine_view_digest = decode_hex_32(val)?;
                }
                "cpu_tags" if !val.is_empty() => {
                    let tags: Vec<String> = val.split(',').map(ToOwned::to_owned).collect();
                    rvisor_protocol::validate_vivid_cpu_tags(&tags).map_err(|err| {
                        format!("malformed `cpu_tags={val}` in monitor probe: {err}")
                    })?;
                    cpu_tags = tags;
                }
                _ => {}
            }
        }
    }
    Ok(VividCaps {
        partial_restore: says("userfaultfd"),
        overlay: says("overlay"),
        agent: says("agent"),
        machine_view_digest,
        cpu_tags,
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
            host.vivid_machine_view_digest = caps.machine_view_digest;
            host.vivid_cpu_tags = caps.cpu_tags.clone();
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

pub struct Monitor {
    pub bin: PathBuf,
    args: Vec<String>,
    images: Result<ImageCache, String>,
    machine_view_digest: [u8; 32],
    cpu_tags: Vec<String>,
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
    pub fn new(config: VividConfig, caps: VividCaps) -> Self {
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
            machine_view_digest: caps.machine_view_digest,
            cpu_tags: caps.cpu_tags,
        }
    }

    pub fn machine_view_digest(&self) -> [u8; 32] {
        self.machine_view_digest
    }

    pub fn cpu_tags(&self) -> &[String] {
        &self.cpu_tags
    }

    pub fn supports_cpu_tag(&self, tag: &str) -> bool {
        self.cpu_tags.iter().any(|t| t == tag)
    }

    pub fn has_explicit_cpu_tag_arg(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg == "--cpu-tag" || arg.starts_with("--cpu-tag="))
    }

    pub fn explicit_cpu_tag_arg(&self) -> Option<&str> {
        let mut found = None;
        let mut iter = self.args.iter();
        while let Some(arg) = iter.next() {
            if let Some(val) = arg.strip_prefix("--cpu-tag=") {
                if !val.is_empty() {
                    found = Some(val);
                }
            } else if arg == "--cpu-tag"
                && let Some(val) = iter.next()
                && !val.is_empty()
            {
                found = Some(val.as_str());
            }
        }
        found
    }

    pub fn default_cpu_tag(&self) -> Option<&str> {
        self.explicit_cpu_tag_arg()
            .or_else(|| self.cpu_tags.last().map(String::as_str))
    }

    pub fn has_explicit_blob_dir_arg(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg == "--blob-dir" || arg.starts_with("--blob-dir="))
    }

    pub(crate) fn cache_dir(&self) -> Option<&Path> {
        self.images.as_ref().ok().map(|c| c.dir.as_path())
    }

    pub fn prepare_disks(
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

pub struct Disks {
    pub initrd: PathBuf,
    pub lower: PathBuf,
    pub upper: PathBuf,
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
pub fn monitor_args(
    monitor: &Monitor,
    job_dir: &Path,
    control_socket: &Path,
    exit_journal: &Path,
    blob_dir: &Path,
    cpu_tag: Option<&str>,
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
    if !monitor.has_explicit_blob_dir_arg() {
        args.extend(["--blob-dir".into(), blob_dir.into()]);
    }
    if let Some(tag) = cpu_tag {
        args.extend(["--cpu-tag".into(), tag.into()]);
    }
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
    if cpu_tag.is_some() {
        // Per-job `cpu_tag` (e.g., Vivid snapshot restore) overrides any operator default
        // `--cpu-tag` configured on `monitor.args` so the live VM and recorded metadata agree.
        let mut iter = monitor.args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--cpu-tag" {
                let _ = iter.next();
                continue;
            }
            if arg.starts_with("--cpu-tag=") {
                continue;
            }
            args.push(arg.into());
        }
    } else {
        args.extend(monitor.args.iter().map(Into::into));
    }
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
