//! Crash-safe filesystem helpers.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically write `bytes` to `path` via a unique sibling temporary file, `sync_all`, and `rename`.
///
/// On any write/sync/rename failure, the temporary file is removed best-effort before returning the
/// error so no stale partial file is left behind.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_file_inner(path, bytes, false)
}

/// Atomically write sensitive `bytes` (such as private keys) to `path` via a unique sibling
/// temporary file created with mode `0o600` on Unix, `sync_all`, and `rename`.
pub fn atomic_write_secret_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_file_inner(path, bytes, true)
}

fn atomic_write_file_inner(path: &Path, bytes: &[u8], secret: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");

    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path: PathBuf = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_result = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if secret {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = secret;
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Atomically write a bound [`SocketAddr`] (terminated with `\n`) to `path`.
pub fn write_addr_file(path: &Path, addr: SocketAddr) -> io::Result<()> {
    atomic_write_file(path, format!("{addr}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_and_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.bin");

        atomic_write_file(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        atomic_write_file(&target, b"second-payload").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second-payload");

        // No leftover temp files in directory.
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn write_addr_file_writes_parseable_addr() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("listen.addr");
        let addr: SocketAddr = "127.0.0.1:4242".parse().unwrap();

        write_addr_file(&target, addr).unwrap();
        let text = fs::read_to_string(&target).unwrap();
        assert_eq!(text, "127.0.0.1:4242\n");
        assert_eq!(text.trim().parse::<SocketAddr>().unwrap(), addr);
    }
}
