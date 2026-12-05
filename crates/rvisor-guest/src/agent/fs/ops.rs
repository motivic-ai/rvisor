//! Local filesystem CRUD and streaming I/O operations for `rvisor-vivid-agent`.

use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use rvisor_protocol::{
    MAX_FS_CHUNK_BYTES, MAX_FS_DIR_ENTRIES, RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsStat,
    validate_fs_path,
};

pub(crate) const ERRNO_ENOENT: i32 = -2;
pub(crate) const ERRNO_EIO: i32 = -5;
pub(crate) const ERRNO_E2BIG: i32 = -7;
pub(crate) const ERRNO_EACCES: i32 = -13;
pub(crate) const ERRNO_EBUSY: i32 = -16;
pub(crate) const ERRNO_EEXIST: i32 = -17;
pub(crate) const ERRNO_ENOTDIR: i32 = -20;
pub(crate) const ERRNO_EISDIR: i32 = -21;
pub(crate) const ERRNO_EINVAL: i32 = -22;
pub(crate) const ERRNO_ENOTEMPTY: i32 = -39;

/// Structured filesystem error carrying a negative POSIX errno code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FsError {
    pub(crate) code: i32,
    pub(crate) message: String,
}

impl FsError {
    pub(crate) fn errno(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<io::Error> for FsError {
    fn from(err: io::Error) -> Self {
        Self {
            code: io_error_to_errno(&err),
            message: err.to_string(),
        }
    }
}

/// Map a standard I/O error to a negative POSIX errno code.
pub(crate) fn io_error_to_errno(err: &io::Error) -> i32 {
    if let Some(raw) = err.raw_os_error()
        && raw > 0
    {
        return -raw;
    }
    match err.kind() {
        ErrorKind::NotFound => ERRNO_ENOENT,
        ErrorKind::PermissionDenied => ERRNO_EACCES,
        ErrorKind::AlreadyExists => ERRNO_EEXIST,
        ErrorKind::InvalidInput | ErrorKind::InvalidData => ERRNO_EINVAL,
        ErrorKind::NotADirectory => ERRNO_ENOTDIR,
        ErrorKind::IsADirectory => ERRNO_EISDIR,
        ErrorKind::DirectoryNotEmpty => ERRNO_ENOTEMPTY,
        ErrorKind::ResourceBusy => ERRNO_EBUSY,
        _ => ERRNO_EIO,
    }
}

/// Resolve a guest path against an optional confined `fs_root`.
///
/// When `fs_root` is `Some(root)`, leading `/` is stripped and any `..` traversal
/// component is rejected with `ERRNO_EINVAL` so callers cannot escape `root`.
pub(crate) fn resolve_path(root: Option<&Path>, raw_path: &str) -> Result<PathBuf, FsError> {
    validate_fs_path(raw_path, "fs.path")
        .map_err(|e| FsError::errno(ERRNO_EINVAL, format!("invalid path: {e}")))?;

    match root {
        None => {
            if raw_path.starts_with('/') {
                Ok(PathBuf::from(raw_path))
            } else {
                Ok(Path::new("/").join(raw_path))
            }
        }
        Some(root) => {
            let mut out = root.to_path_buf();
            for comp in Path::new(raw_path).components() {
                match comp {
                    Component::RootDir | Component::CurDir => {}
                    Component::Normal(seg) => out.push(seg),
                    Component::ParentDir | Component::Prefix(_) => {
                        return Err(FsError::errno(
                            ERRNO_EINVAL,
                            "path traversal outside fs_root is not allowed",
                        ));
                    }
                }
            }
            Ok(out)
        }
    }
}

/// Convert a host path back into a guest-visible absolute path.
pub(crate) fn guest_path_from_host(root: Option<&Path>, host_path: &Path) -> String {
    match root {
        Some(root) => match host_path.strip_prefix(root) {
            Ok(rel) if rel.as_os_str().is_empty() => "/".to_owned(),
            Ok(rel) => format!("/{}", rel.to_string_lossy()),
            Err(_) => "/".to_owned(),
        },
        None => {
            let s = host_path.to_string_lossy();
            if s.is_empty() {
                "/".to_owned()
            } else {
                s.into_owned()
            }
        }
    }
}

fn file_kind_from_metadata(meta: &Metadata) -> RuntimeFsFileKind {
    let ft = meta.file_type();
    if ft.is_file() {
        RuntimeFsFileKind::Regular
    } else if ft.is_dir() {
        RuntimeFsFileKind::Directory
    } else if ft.is_symlink() {
        RuntimeFsFileKind::Symlink
    } else if ft.is_fifo() {
        RuntimeFsFileKind::Fifo
    } else if ft.is_char_device() {
        RuntimeFsFileKind::CharDev
    } else if ft.is_block_device() {
        RuntimeFsFileKind::BlockDev
    } else if ft.is_socket() {
        RuntimeFsFileKind::Socket
    } else {
        RuntimeFsFileKind::Other
    }
}

fn unix_ns(sec: i64, nsec: i64) -> i64 {
    sec.saturating_mul(1_000_000_000).saturating_add(nsec)
}

/// Stat a guest path (`follow_symlinks = true` uses `stat`, `false` uses `lstat`).
pub(crate) fn stat(
    root: Option<&Path>,
    path: &str,
    follow_symlinks: bool,
) -> Result<RuntimeFsStat, FsError> {
    let resolved = resolve_path(root, path)?;
    let meta = if follow_symlinks {
        fs::metadata(&resolved)?
    } else {
        fs::symlink_metadata(&resolved)?
    };
    let kind = file_kind_from_metadata(&meta);
    let symlink_target = if !follow_symlinks && kind == RuntimeFsFileKind::Symlink {
        fs::read_link(&resolved)
            .ok()
            .map(|target| target.to_string_lossy().into_owned())
    } else {
        None
    };
    Ok(RuntimeFsStat {
        kind,
        size: meta.size(),
        mode: meta.mode(),
        uid: meta.uid(),
        gid: meta.gid(),
        nlink: meta.nlink(),
        ino: meta.ino(),
        atime_ns: unix_ns(meta.atime(), meta.atime_nsec()),
        mtime_ns: unix_ns(meta.mtime(), meta.mtime_nsec()),
        ctime_ns: unix_ns(meta.ctime(), meta.ctime_nsec()),
        symlink_target,
    })
}

/// List entries in a directory sorted by name, bounded by [`MAX_FS_DIR_ENTRIES`].
pub(crate) fn ls(root: Option<&Path>, path: &str) -> Result<Vec<RuntimeFsDirEntry>, FsError> {
    let resolved = resolve_path(root, path)?;
    let dir_meta = fs::metadata(&resolved)?;
    if !dir_meta.is_dir() {
        return Err(FsError::errno(ERRNO_ENOTDIR, "not a directory"));
    }

    let mut entries = Vec::new();
    for item in fs::read_dir(&resolved)? {
        let entry = item?;
        if entries.len() >= MAX_FS_DIR_ENTRIES {
            return Err(FsError::errno(
                ERRNO_E2BIG,
                format!("directory exceeds {MAX_FS_DIR_ENTRIES} entries"),
            ));
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        match fs::symlink_metadata(entry.path()) {
            Ok(meta) => entries.push(RuntimeFsDirEntry {
                name,
                kind: file_kind_from_metadata(&meta),
                ino: meta.ino(),
                size: meta.size(),
                mode: meta.mode(),
                mtime_ns: unix_ns(meta.mtime(), meta.mtime_nsec()),
            }),
            Err(_) => {
                let kind = entry
                    .file_type()
                    .ok()
                    .map(|ft| {
                        if ft.is_file() {
                            RuntimeFsFileKind::Regular
                        } else if ft.is_dir() {
                            RuntimeFsFileKind::Directory
                        } else if ft.is_symlink() {
                            RuntimeFsFileKind::Symlink
                        } else {
                            RuntimeFsFileKind::Other
                        }
                    })
                    .unwrap_or(RuntimeFsFileKind::Other);
                entries.push(RuntimeFsDirEntry {
                    name,
                    kind,
                    ino: 0,
                    size: 0,
                    mode: 0,
                    mtime_ns: 0,
                });
            }
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Create a directory (and missing parents when `parents` is `true`).
pub(crate) fn mkdir(
    root: Option<&Path>,
    path: &str,
    mode: u32,
    parents: bool,
) -> Result<(), FsError> {
    let resolved = resolve_path(root, path)?;
    if parents {
        fs::create_dir_all(&resolved)?;
    } else {
        fs::create_dir(&resolved)?;
    }
    let perm_bits = mode & 0o7777;
    if perm_bits != 0 {
        fs::set_permissions(&resolved, Permissions::from_mode(perm_bits))?;
    }
    Ok(())
}

/// Remove a file, symlink, or directory. Never removes `/`.
pub(crate) fn rm(
    root: Option<&Path>,
    path: &str,
    recursive: bool,
    force: bool,
) -> Result<(), FsError> {
    validate_fs_path(path, "fs.path")
        .map_err(|e| FsError::errno(ERRNO_EINVAL, format!("invalid path: {e}")))?;

    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(FsError::errno(ERRNO_EBUSY, "cannot remove root directory"));
    }
    let final_comp = trimmed.rsplit('/').next().unwrap_or("");
    if final_comp == "." || final_comp == ".." {
        return Err(FsError::errno(ERRNO_EINVAL, "invalid path component"));
    }

    let resolved = resolve_path(root, path)?;
    if root.is_some_and(|r| resolved == r) || resolved == Path::new("/") {
        return Err(FsError::errno(ERRNO_EBUSY, "cannot remove root directory"));
    }

    let meta = match fs::symlink_metadata(&resolved) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound && force => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    let res = if !meta.is_dir() {
        fs::remove_file(&resolved)
    } else if !recursive {
        fs::remove_dir(&resolved)
    } else {
        fs::remove_dir_all(&resolved)
    };

    match res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound && force => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Rename or move `src` to `dst`. Fails with `-EEXIST` when `!replace` and `dst` exists.
pub(crate) fn mv(root: Option<&Path>, src: &str, dst: &str, replace: bool) -> Result<(), FsError> {
    let src_resolved = resolve_path(root, src)?;
    let dst_resolved = resolve_path(root, dst)?;
    if !replace && fs::symlink_metadata(&dst_resolved).is_ok() {
        return Err(FsError::errno(ERRNO_EEXIST, "destination already exists"));
    }
    fs::rename(&src_resolved, &dst_resolved)?;
    Ok(())
}

/// Open a regular file for streaming reads starting at `offset`.
pub(crate) fn open_read(root: Option<&Path>, path: &str, offset: u64) -> Result<File, FsError> {
    let resolved = resolve_path(root, path)?;
    let mut file = File::open(&resolved)?;
    if file.metadata()?.is_dir() {
        return Err(FsError::errno(ERRNO_EISDIR, "is a directory"));
    }
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    Ok(file)
}

/// Active streaming write handle, either direct or backed by an atomic sibling temp file.
pub(crate) struct OpenWriteStream {
    file: Option<File>,
    target_path: PathBuf,
    temp_path: Option<PathBuf>,
    mode: u32,
    finished: bool,
}

impl OpenWriteStream {
    /// Open a new write stream for `path`.
    pub(crate) fn open(
        root: Option<&Path>,
        path: &str,
        atomic: bool,
        mode: u32,
        create_parents: bool,
        stream_id: u64,
    ) -> Result<Self, FsError> {
        validate_fs_path(path, "fs.path")
            .map_err(|e| FsError::errno(ERRNO_EINVAL, format!("invalid path: {e}")))?;
        if path.ends_with('/') {
            return Err(FsError::errno(ERRNO_EISDIR, "cannot write to a directory"));
        }

        let target_path = resolve_path(root, path)?;
        if root.is_some_and(|r| target_path == r) || target_path == Path::new("/") {
            return Err(FsError::errno(ERRNO_EISDIR, "cannot write to root"));
        }

        let Some(parent) = target_path.parent() else {
            return Err(FsError::errno(ERRNO_EINVAL, "path has no parent directory"));
        };
        if create_parents {
            fs::create_dir_all(parent)?;
        }

        let perm_bits = mode & 0o7777;
        let (file, temp_path) = if atomic {
            use std::os::unix::fs::OpenOptionsExt;
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

            let pid = std::process::id();
            let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".rvisor-tmp-{pid}-{stream_id}-{seq}"));
            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            (f, Some(tmp))
        } else {
            let f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&target_path)?;
            (f, None)
        };

        Ok(Self {
            file: Some(file),
            target_path,
            temp_path,
            mode: perm_bits,
            finished: false,
        })
    }

    /// Append a bounded chunk to the open stream.
    pub(crate) fn write_chunk(&mut self, data: &[u8]) -> Result<(), FsError> {
        if data.len() > MAX_FS_CHUNK_BYTES {
            return Err(FsError::errno(
                ERRNO_EINVAL,
                format!("chunk length {} exceeds {MAX_FS_CHUNK_BYTES}", data.len()),
            ));
        }
        let Some(file) = self.file.as_mut() else {
            return Err(FsError::errno(ERRNO_EINVAL, "write stream already closed"));
        };
        file.write_all(data)?;
        Ok(())
    }

    /// Flush, apply permissions, close, and atomically rename into place (when `atomic = true`).
    pub(crate) fn finish(mut self) -> Result<(), FsError> {
        let Some(mut file) = self.file.take() else {
            return Err(FsError::errno(ERRNO_EINVAL, "write stream already closed"));
        };
        file.flush()?;
        if self.mode != 0 {
            file.set_permissions(Permissions::from_mode(self.mode))?;
        }
        drop(file);
        if let Some(temp) = self.temp_path.take()
            && let Err(err) = fs::rename(&temp, &self.target_path)
        {
            let _ = fs::remove_file(&temp);
            return Err(err.into());
        }
        self.finished = true;
        Ok(())
    }

    /// Abort the stream and unlink any unfinished atomic temporary file.
    pub(crate) fn abort(mut self) {
        self.file.take();
        if let Some(temp) = self.temp_path.take() {
            let _ = fs::remove_file(temp);
        }
        self.finished = true;
    }
}

impl Drop for OpenWriteStream {
    fn drop(&mut self) {
        if !self.finished {
            self.file.take();
            if let Some(temp) = self.temp_path.take() {
                let _ = fs::remove_file(temp);
            }
        }
    }
}

#[cfg(test)]
#[path = "ops_test.rs"]
mod tests;
