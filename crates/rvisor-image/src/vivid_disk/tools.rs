use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{self, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::Digest;
use sha2::{Digest as _, Sha256};

use crate::error::ImageError;

use super::tree::target_inode_count;
use super::{MAX_CAPTURED_STDERR_BYTES, ROOT_DISK_BLOCK_SIZE, UNIQUE_SEQ};

// ---------------------------------------------------------------------------
// Deterministic UUID derivation
// ---------------------------------------------------------------------------

pub(super) fn derive_uuid_bytes(domain: &[u8], key: &Digest) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(domain);
    h.update(key);
    let digest: [u8; 32] = h.finalize().into();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // Set RFC 4122 version 4 and variant 1 bits.
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

pub(super) fn derive_uuid(domain: &[u8], key: &Digest) -> String {
    let b = derive_uuid_bytes(domain, key);
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

// ---------------------------------------------------------------------------
// External tool execution (mke2fs, debugfs) with timeout & cleanup
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn run_mke2fs(
    mke2fs: &Path,
    mke2fs_conf: &Path,
    staging_dir: &Path,
    img_path: &Path,
    fs_uuid: &str,
    hash_seed: &str,
    fake_time: &str,
    size_bytes: u64,
    reachable_inodes: u64,
    min_size: u64,
    timeout: Duration,
) -> Result<(), ImageError> {
    let mut cmd = Command::new(mke2fs);
    cmd.env_clear()
        .env("MKE2FS_CONFIG", mke2fs_conf)
        .env("E2FSPROGS_FAKE_TIME", fake_time)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .args(["-t", "ext4", "-b", "4096", "-U", fs_uuid, "-E"])
        .arg(format!(
            "hash_seed={hash_seed},root_owner=0:0,lazy_itable_init=0,lazy_journal_init=0,nodiscard"
        ));

    // `MKE2FS_CONF` gives one inode per 16 KiB at every size. If the merged tree needs more
    // inodes than that, request an explicit inode count.
    let needed_inodes = target_inode_count(reachable_inodes);
    let default_inodes_floor = size_bytes / 16_384;
    if needed_inodes > default_inodes_floor {
        let n = u32::try_from(needed_inodes).map_err(|_| ImageError::RootDiskTooSmall {
            requested: size_bytes,
            required: min_size,
            detail: format!("inode count {needed_inodes} exceeds ext4 u32 limit"),
        })?;
        cmd.arg("-N").arg(n.to_string());
    }

    cmd.arg("-d").arg(staging_dir).arg("-F").arg(img_path);

    let (status, stderr) = run_command_with_timeout(cmd, "mke2fs", timeout)?;
    if !status.success() {
        let msg = stderr.trim().to_owned();
        if is_mke2fs_out_of_space(&msg) {
            return Err(ImageError::RootDiskTooSmall {
                requested: size_bytes,
                required: min_size.max(size_bytes.saturating_add(ROOT_DISK_BLOCK_SIZE)),
                detail: msg,
            });
        }
        return Err(ImageError::RootDiskToolFailed {
            tool: "mke2fs",
            detail: format!("exited with {status}: {msg}"),
        });
    }
    Ok(())
}

pub(super) fn is_mke2fs_out_of_space(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "could not allocate block",
        "could not allocate inode",
        "not enough space",
        "no space left on device",
        "filesystem too small",
        "blocks_count too small",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn run_debugfs(
    debugfs: &Path,
    script_path: &Path,
    xattr_dir: &Path,
    img_path: &Path,
    fake_time: &str,
    timeout: Duration,
) -> Result<(), ImageError> {
    // It runs in `xattr_dir`, where a path relative to this process means something else.
    let mut cmd = Command::new(debugfs);
    cmd.current_dir(xattr_dir)
        .env_clear()
        .env("E2FSPROGS_FAKE_TIME", fake_time)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .arg("-w")
        .arg("-f")
        .arg(path::absolute(script_path)?)
        .arg(path::absolute(img_path)?);

    let (status, stderr) = run_command_with_timeout(cmd, "debugfs", timeout)?;
    let unexpected: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("debugfs "))
        .collect();
    if !status.success() || !unexpected.is_empty() {
        let detail = if unexpected.is_empty() {
            format!("exited with {status}: {}", stderr.trim())
        } else {
            format!("exited with {status}: {}", unexpected.join("; "))
        };
        return Err(ImageError::RootDiskToolFailed {
            tool: "debugfs",
            detail,
        });
    }
    Ok(())
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still active")
    }

    pub(super) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run_command_with_timeout(
    mut cmd: Command,
    tool: &'static str,
    timeout: Duration,
) -> Result<(ExitStatus, String), ImageError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| ImageError::RootDiskToolFailed {
        tool,
        detail: format!("failed to spawn: {e}"),
    })?;

    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stderr_thread = thread::spawn(move || read_capped(stderr_pipe, MAX_CAPTURED_STDERR_BYTES));

    let mut guard = ChildGuard::new(child);
    let deadline = Instant::now() + timeout;
    let mut poll_sleep = Duration::from_millis(2);

    let status = loop {
        match guard.as_mut().try_wait() {
            Ok(Some(status)) => {
                guard.disarm();
                break status;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = guard.as_mut().kill();
                    let _ = guard.as_mut().wait();
                    guard.disarm();
                    let _ = stderr_thread.join();
                    return Err(ImageError::RootDiskToolFailed {
                        tool,
                        detail: format!("timed out after {timeout:?}"),
                    });
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(poll_sleep.min(remaining));
                poll_sleep = (poll_sleep * 2).min(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(ImageError::RootDiskToolFailed {
                    tool,
                    detail: format!("failed while waiting: {e}"),
                });
            }
        }
    };

    let stderr_bytes = stderr_thread.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    Ok((status, stderr))
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tool discovery, unique paths, RAII guards, Unix helpers
// ---------------------------------------------------------------------------

pub(super) fn find_executable_in(
    name: &str,
    path_dirs: &[PathBuf],
    extra_dirs: &[&Path],
) -> Option<PathBuf> {
    for dir in path_dirs
        .iter()
        .map(PathBuf::as_path)
        .chain(extra_dirs.iter().copied())
    {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

#[cfg(unix)]
pub(super) fn bytes_to_os_str(bytes: &[u8]) -> Result<&OsStr, ImageError> {
    Ok(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
pub(super) fn bytes_to_os_str(bytes: &[u8]) -> Result<&OsStr, ImageError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|_| ImageError::InvalidPath("non-UTF-8 path not supported on non-Unix".into()))?;
    Ok(OsStr::new(s))
}

#[cfg(unix)]
pub(super) fn set_mode_unix(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(super) fn set_mode_unix(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(super) fn create_symlink_unix(target: &[u8], dst: &Path) -> Result<(), ImageError> {
    symlink(OsStr::from_bytes(target), dst)?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn create_symlink_unix(_target: &[u8], _dst: &Path) -> Result<(), ImageError> {
    Err(ImageError::InvalidFormat(
        "symlinks are only supported on Unix".into(),
    ))
}

#[cfg(unix)]
pub(super) fn allocated_file_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.blocks().saturating_mul(512))
}

#[cfg(not(unix))]
pub(super) fn allocated_file_bytes(path: &Path) -> io::Result<u64> {
    Ok(fs::metadata(path)?.len())
}

/// A directory nobody else on the host can enter, from the moment it exists.
#[cfg(unix)]
pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    set_mode_unix(path, 0o700)
}

#[cfg(not(unix))]
pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// A new file for the owner only; an entry already at `path` is an error, never followed.
#[cfg(unix)]
pub(super) fn create_staged_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
pub(super) fn create_staged_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Removes the extended attributes the host gave a staged entry, such as an ACL inherited from
/// the work directory: `mke2fs -d` would copy them onto the disk. What the host will not let go
/// of (a security label) is recorded for the script to remove from the disk instead.
pub(super) fn strip_host_xattrs(
    path: &Path,
    node_idx: usize,
    kept: &mut HashMap<usize, Vec<Vec<u8>>>,
) -> io::Result<()> {
    let names = remove_host_xattrs(path)?;
    if !names.is_empty() {
        kept.insert(node_idx, names);
    }
    Ok(())
}

/// The names that could not be removed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn remove_host_xattrs(path: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut buf = vec![0u8; 1024];
    let len = loop {
        match rustix::fs::llistxattr(path, buf.as_mut_slice()) {
            Ok(len) => break len,
            Err(rustix::io::Errno::RANGE) => buf.resize(buf.len() * 4, 0),
            Err(rustix::io::Errno::NOTSUP) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
    };
    Ok(buf[..len]
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .filter(|name| rustix::fs::lremovexattr(path, *name).is_err())
        .map(<[u8]>::to_vec)
        .collect())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn remove_host_xattrs(_path: &Path) -> io::Result<Vec<Vec<u8>>> {
    Ok(Vec::new())
}

pub(super) fn create_unique_work_dir(parent: &Path) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..1024 {
        let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!(".vd-{pid}-{seq}"));
        match create_private_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "failed to allocate unique vivid disk work directory",
    ))
}

pub(super) fn unique_sibling_tmp_path(out: &Path) -> Result<PathBuf, ImageError> {
    let file_name = out
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| ImageError::InvalidPath(format!("invalid output path {}", out.display())))?;
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!("{}{pid}-{seq}", sibling_tmp_prefix(file_name))))
}

pub(super) fn sibling_tmp_prefix(file_name: &str) -> String {
    format!(".{file_name}.tmp-")
}

pub(super) struct RemoveDirOnDrop(pub(super) PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) struct RemoveFileOnDrop(Option<PathBuf>);

impl RemoveFileOnDrop {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(super) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}
