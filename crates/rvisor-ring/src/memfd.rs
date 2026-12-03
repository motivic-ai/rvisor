//! Safe RAII wrapper around anonymous shared-memory file descriptors (`memfd_create` on Linux,
//! unlinked temporary file fallback on other Unix targets).
//!
//! # Security Model
//!
//! Host daemons (such as `rvisor-worker-pager`) receive `MemfdRegion` file descriptors from
//! potentially compromised wardens that may keep writable `MAP_SHARED` mappings open or call
//! `ftruncate` concurrently.
//!
//! [`MemfdRegion::read_at_private`] therefore uses kernel `pread(2)` directly into a process-private
//! owned `Vec<u8>`, avoiding any `mmap` in the reader:
//! - **Zero `SIGBUS`:** concurrent truncation by the peer returns a clean [`RingError::Truncated`].
//! - **Zero data-race UB:** the kernel copies bytes into memory exclusively owned by the caller.
//! - **Consistent snapshot:** once returned, the private buffer cannot be mutated by the peer
//!   between hashing and uploading.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

use crate::error::RingError;

/// Maximum name length passed to `memfd_create` (Linux enforces 249 bytes excluding `"memfd:"`).
const MAX_MEMFD_NAME_LEN: usize = 240;

/// Safe RAII wrapper over an anonymous memory-backed file descriptor.
#[derive(Debug)]
pub struct MemfdRegion {
    fd: OwnedFd,
}

impl MemfdRegion {
    /// Creates a new zero-initialized memory-backed region of `len` bytes.
    ///
    /// On Linux this uses `memfd_create(2)` with `MFD_CLOEXEC`. On non-Linux Unix targets it
    /// creates a file with `O_CLOEXEC` in a fresh directory of its own under
    /// `std::env::temp_dir()` and removes the file's name and the directory before returning.
    pub fn create(name: &str, len: usize) -> Result<Self, RingError> {
        let fd = create_anonymous_shm_fd(name, len, false)?;
        Ok(Self { fd })
    }

    /// Wraps an existing [`OwnedFd`] received from another process (e.g. via `SCM_RIGHTS`).
    ///
    /// Validates via `fstat(2)` that `fd` refers to a regular file / memfd (rejecting pipes,
    /// sockets, directories, and device nodes).
    pub fn from_fd(fd: OwnedFd) -> Result<Self, RingError> {
        let _ = stat_regular_file_len(fd.as_fd())?;
        Ok(Self { fd })
    }

    /// Queries the current byte length of the backing file via `fstat(2)`.
    ///
    /// Dynamically queries the kernel so any peer truncation is observed immediately.
    pub fn len(&self) -> Result<usize, RingError> {
        stat_regular_file_len(self.fd.as_fd())
    }

    /// Returns `true` if the backing region currently has zero length.
    pub fn is_empty(&self) -> Result<bool, RingError> {
        Ok(self.len()? == 0)
    }

    /// Resizes the backing file via `ftruncate(2)`.
    pub fn set_len(&self, new_len: usize) -> Result<(), RingError> {
        ftruncate_retry(self.fd.as_fd(), new_len)
    }

    /// Writes `data` at byte `offset` using `pwrite(2)` without modifying the file offset.
    ///
    /// Returns [`RingError::InvalidRange`] if `offset + data.len()` exceeds the current region
    /// length or overflows `off_t`.
    pub fn write_at(&self, offset: usize, data: &[u8]) -> Result<(), RingError> {
        let region_len = self.len()?;
        let end = checked_end(offset, data.len(), region_len)?;
        if end > region_len {
            return Err(RingError::InvalidRange {
                offset,
                len: data.len(),
                region_len,
            });
        }

        let mut written = 0usize;
        while written < data.len() {
            let cur_off = to_off_t(offset + written, offset, data.len(), region_len)?;
            let slice = &data[written..];
            // SAFETY: `self.fd` is a valid open file descriptor, `slice.as_ptr()` is valid for
            // `slice.len()` readable bytes, and `cur_off` is a non-negative `off_t`.
            let rc = unsafe {
                libc::pwrite(
                    self.fd.as_raw_fd(),
                    slice.as_ptr().cast::<libc::c_void>(),
                    slice.len(),
                    cur_off,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(RingError::Io(err));
            }
            if rc == 0 {
                return Err(RingError::Io(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pwrite returned 0 bytes",
                )));
            }
            written += rc as usize;
        }
        Ok(())
    }

    /// Copies `len` bytes starting at `offset` into a freshly allocated private `Vec<u8>` using
    /// `pread(2)`.
    ///
    /// Safe against untrusted peers that concurrently mutate or truncate the memfd:
    /// - Never maps the memfd into the caller's address space (eliminating `SIGBUS`).
    /// - Returns [`RingError::Truncated`] if the backing file is shorter than `offset + len`
    ///   either before or during the read.
    pub fn read_at_private(&self, offset: usize, len: usize) -> Result<Vec<u8>, RingError> {
        let region_len = self.len()?;
        let end = checked_end(offset, len, region_len)?;
        if end > region_len {
            return Err(RingError::Truncated {
                expected: len,
                actual: region_len.saturating_sub(offset),
            });
        }

        let mut buf = vec![0u8; len];
        self.read_at_private_into_unchecked_len(offset, &mut buf, region_len)?;
        Ok(buf)
    }

    /// Copies bytes starting at `offset` into caller-provided private buffer `dst` using `pread(2)`.
    ///
    /// Returns [`RingError::Truncated`] if EOF is reached before `dst` is completely filled.
    pub fn read_at_private_into(&self, offset: usize, dst: &mut [u8]) -> Result<(), RingError> {
        let region_len = self.len()?;
        let end = checked_end(offset, dst.len(), region_len)?;
        if end > region_len {
            return Err(RingError::Truncated {
                expected: dst.len(),
                actual: region_len.saturating_sub(offset),
            });
        }
        self.read_at_private_into_unchecked_len(offset, dst, region_len)
    }

    fn read_at_private_into_unchecked_len(
        &self,
        offset: usize,
        dst: &mut [u8],
        region_len: usize,
    ) -> Result<(), RingError> {
        let mut total = 0usize;
        while total < dst.len() {
            let cur_off = to_off_t(offset + total, offset, dst.len(), region_len)?;
            let slice = &mut dst[total..];
            // SAFETY: `self.fd` is a valid open file descriptor, `slice.as_mut_ptr()` points to
            // `slice.len()` exclusively owned writable bytes, and `cur_off` is non-negative.
            let rc = unsafe {
                libc::pread(
                    self.fd.as_raw_fd(),
                    slice.as_mut_ptr().cast::<libc::c_void>(),
                    slice.len(),
                    cur_off,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(RingError::Io(err));
            }
            if rc == 0 {
                return Err(RingError::Truncated {
                    expected: dst.len(),
                    actual: total,
                });
            }
            total += rc as usize;
        }
        Ok(())
    }

    /// Duplicates the underlying file descriptor with `FD_CLOEXEC` set.
    pub fn try_clone_fd(&self) -> Result<OwnedFd, RingError> {
        self.fd.try_clone().map_err(RingError::Io)
    }

    /// Consumes the region and returns its underlying [`OwnedFd`].
    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }
}

impl AsFd for MemfdRegion {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsRawFd for MemfdRegion {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Validates that `fd` is a regular file (including Linux `memfd`) and returns its byte length.
pub(crate) fn stat_regular_file_len(fd: BorrowedFd<'_>) -> Result<usize, RingError> {
    // SAFETY: `libc::stat` is a plain C struct safe to zero-initialize before `fstat`.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `fd` is a valid borrowed file descriptor and `st` is a valid writable `libc::stat`.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &mut st) };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(RingError::Corrupted(
            "backing file descriptor is not a regular file or memfd",
        ));
    }
    if st.st_size < 0 {
        return Err(RingError::Corrupted("backing file reported negative size"));
    }
    usize::try_from(st.st_size)
        .map_err(|_| RingError::Corrupted("backing file size overflows usize"))
}

/// Creates a zeroed anonymous shared-memory file descriptor of `len` bytes.
///
/// When `seal_size` is `true` on Linux, applies `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` so a
/// potentially compromised peer cannot `ftruncate` a shared-memory ring and cause `SIGBUS`.
pub(crate) fn create_anonymous_shm_fd(
    name: &str,
    len: usize,
    seal_size: bool,
) -> Result<OwnedFd, RingError> {
    if name.is_empty() || name.len() > MAX_MEMFD_NAME_LEN {
        return Err(RingError::InvalidConfig("memfd name must be 1..=240 bytes"));
    }
    let c_name =
        CString::new(name).map_err(|_| RingError::InvalidConfig("memfd name contains NUL byte"))?;

    let fd = create_platform_shm_fd(&c_name, seal_size)?;
    ftruncate_retry(fd.as_fd(), len)?;

    #[cfg(target_os = "linux")]
    if seal_size {
        seal_ring_size(fd.as_fd())?;
    }

    Ok(fd)
}

#[cfg(target_os = "linux")]
fn create_platform_shm_fd(c_name: &CString, allow_sealing: bool) -> Result<OwnedFd, RingError> {
    use std::os::fd::FromRawFd;

    let mut flags = libc::MFD_CLOEXEC;
    if allow_sealing {
        flags |= libc::MFD_ALLOW_SEALING;
    }
    // SAFETY: `c_name` is a valid NUL-terminated C string and `flags` are valid `memfd_create` flags.
    let raw = unsafe { libc::memfd_create(c_name.as_ptr(), flags) };
    if raw < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `memfd_create` succeeded and returned a brand-new owned file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(target_os = "linux")]
fn seal_ring_size(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: `fd` is a valid memfd created with `MFD_ALLOW_SEALING` and `F_ADD_SEALS` takes `c_int`.
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

/// Verifies on Linux that a ring's shared-memory backing is sealed against shrinking (`F_SEAL_SHRINK`)
/// so an untrusted peer cannot trigger `SIGBUS` via `ftruncate`.
#[cfg(target_os = "linux")]
pub(crate) fn verify_ring_size_sealed(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    // SAFETY: `fd` is a valid borrowed file descriptor; `F_GET_SEALS` takes no extra argument.
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(RingError::Corrupted(
            "ring backing does not support Linux memfd seals",
        ));
    }
    if (seals & libc::F_SEAL_SHRINK) == 0 {
        return Err(RingError::Corrupted(
            "ring backing is missing F_SEAL_SHRINK seal",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn verify_ring_size_sealed(_fd: BorrowedFd<'_>) -> Result<(), RingError> {
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn create_platform_shm_fd(c_name: &CString, _allow_sealing: bool) -> Result<OwnedFd, RingError> {
    create_unlinked_file_in(&std::env::temp_dir(), c_name)
}

/// Creates a file in a fresh directory of its own under `parent` and removes both names before
/// it returns, so only the returned descriptor refers to the file.
#[cfg(any(test, not(target_os = "linux")))]
fn create_unlinked_file_in(
    parent: &std::path::Path,
    c_name: &CString,
) -> Result<OwnedFd, RingError> {
    use std::fs::{self, DirBuilder, OpenOptions, Permissions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let tag: String = c_name
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();

    for _ in 0..64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("rvisor-{tag}-{pid}-{seq}"));
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(RingError::Io(err)),
        }
        let path = dir.join("shm");
        // The umask can take the owner's bits from the directory; chmod is not subject to it.
        let file = fs::set_permissions(&dir, Permissions::from_mode(0o700)).and_then(|()| {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            fs::remove_file(&path)?;
            Ok(file)
        });
        let removed = fs::remove_dir(&dir);
        let file = file.map_err(RingError::Io)?;
        removed.map_err(RingError::Io)?;
        return Ok(file.into());
    }

    Err(RingError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique unlinked temporary shm file",
    )))
}

fn ftruncate_retry(fd: BorrowedFd<'_>, len: usize) -> Result<(), RingError> {
    let off = libc::off_t::try_from(len)
        .map_err(|_| RingError::InvalidConfig("region length exceeds off_t::MAX"))?;
    loop {
        // SAFETY: `fd` is a valid open file descriptor and `off` is a valid non-negative `off_t`.
        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), off) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(RingError::Io(err));
    }
}

fn checked_end(offset: usize, len: usize, region_len: usize) -> Result<usize, RingError> {
    let end = offset.checked_add(len).ok_or(RingError::InvalidRange {
        offset,
        len,
        region_len,
    })?;
    if libc::off_t::try_from(end).is_err() {
        return Err(RingError::InvalidRange {
            offset,
            len,
            region_len,
        });
    }
    Ok(end)
}

fn to_off_t(
    pos: usize,
    offset: usize,
    len: usize,
    region_len: usize,
) -> Result<libc::off_t, RingError> {
    libc::off_t::try_from(pos).map_err(|_| RingError::InvalidRange {
        offset,
        len,
        region_len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_fallback_file_is_made_in_its_own_directory_and_leaves_no_name() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let parent = TempDir(std::env::temp_dir().join(format!(
            "rvisor-ring-fallback-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir(&parent.0).unwrap();
        let name = CString::new("a/b").unwrap();
        let fds: Vec<OwnedFd> = (0..2)
            .map(|_| create_unlinked_file_in(&parent.0, &name).unwrap())
            .collect();
        assert_eq!(std::fs::read_dir(&parent.0).unwrap().count(), 0);

        #[cfg(target_os = "linux")]
        for fd in &fds {
            let link = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
            assert_eq!(link.file_name().unwrap(), "shm (deleted)");
            let dir = link.parent().unwrap();
            let prefix = format!("rvisor-a_b-{}-", std::process::id());
            assert!(
                dir.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(&prefix)
            );
            assert_eq!(dir.parent().unwrap(), parent.0.canonicalize().unwrap());
        }

        let files: Vec<std::fs::File> = fds.into_iter().map(Into::into).collect();
        let metas: Vec<_> = files.iter().map(|f| f.metadata().unwrap()).collect();
        for meta in &metas {
            assert!(meta.is_file());
            assert_eq!(meta.nlink(), 0);
            assert_eq!(meta.mode() & 0o177, 0);
        }
        assert_ne!(metas[0].ino(), metas[1].ino());
        let region = MemfdRegion::from_fd(files.into_iter().next().unwrap().into()).unwrap();
        region.set_len(8192).unwrap();
        region.write_at(4096, b"ring").unwrap();
        assert_eq!(region.read_at_private(4096, 4).unwrap(), b"ring");
    }
}
