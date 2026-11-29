//! Raw Linux helpers for the probe: `ioctl`, shared `mmap`, `memfd`, and `SCM_RIGHTS`.

use std::ffi::CString;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

/// Issues `ioctl(fd, request, arg)`.
///
/// # Safety
///
/// `arg` must point to a buffer matching the kernel ABI of `request`, and any user
/// pointers embedded in it must stay valid for the duration of the call.
pub unsafe fn ioctl(fd: RawFd, request: u64, arg: *mut libc::c_void) -> io::Result<i32> {
    // SAFETY: forwarded from the caller; `request as libc::Ioctl` matches glibc and musl.
    let rc = unsafe { libc::ioctl(fd, request as libc::Ioctl, arg) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// A `MAP_SHARED` read/write mapping, unmapped on drop.
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    /// Maps `len` bytes of `fd` at `offset`; `addr != 0` requests exactly that address.
    pub fn shared(fd: RawFd, len: usize, addr: u64, offset: u64) -> io::Result<Self> {
        let flags = if addr == 0 {
            libc::MAP_SHARED
        } else {
            libc::MAP_SHARED | libc::MAP_FIXED_NOREPLACE
        };
        // SAFETY: a fresh mapping; with `MAP_FIXED_NOREPLACE` the kernel never replaces
        // an existing mapping.
        let ptr = unsafe {
            libc::mmap(
                addr as usize as *mut libc::c_void,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                fd,
                offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let map = Self {
            ptr: ptr.cast(),
            len,
        };
        if addr != 0 && map.addr() != addr {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        Ok(map)
    }

    pub fn addr(&self) -> u64 {
        self.ptr as usize as u64
    }

    pub fn read(&self, off: usize, dst: &mut [u8]) {
        assert!(off + dst.len() <= self.len);
        for (i, b) in dst.iter_mut().enumerate() {
            // SAFETY: in bounds of a live mapping; volatile because it may be device memory.
            *b = unsafe { self.ptr.add(off + i).read_volatile() };
        }
    }

    pub fn write(&self, off: usize, src: &[u8]) {
        assert!(off + src.len() <= self.len);
        for (i, b) in src.iter().enumerate() {
            // SAFETY: in bounds of a live writable mapping.
            unsafe { self.ptr.add(off + i).write_volatile(*b) };
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` describe a mapping owned by `self`.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// Creates a `len`-byte `memfd`.
pub fn memfd(name: &str, len: u64) -> io::Result<OwnedFd> {
    let cname = CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `cname` is NUL-terminated.
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    std::fs::File::from(fd.try_clone()?).set_len(len)?;
    Ok(fd)
}

/// Returns a connected `AF_UNIX` `SOCK_SEQPACKET` pair (message boundaries preserved).
pub fn seqpacket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` has room for two descriptors.
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are fresh and owned here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Bounds every blocking receive on `sock`.
pub fn set_recv_timeout(sock: RawFd, secs: i64) -> io::Result<()> {
    let tv = libc::timeval {
        tv_sec: secs,
        tv_usec: 0,
    };
    // SAFETY: `tv` is a valid `timeval` for `SO_RCVTIMEO`.
    let rc = unsafe {
        libc::setsockopt(
            sock,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const tv).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

const CMSG_BUF: usize = 64;

/// Sends one message, optionally carrying one descriptor via `SCM_RIGHTS`.
pub fn send_msg(sock: RawFd, msg: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: msg.as_ptr() as *mut libc::c_void,
        iov_len: msg.len(),
    };
    let mut cbuf = [0u64; CMSG_BUF / 8];
    // SAFETY: `msghdr` is plain data; zero is a valid initial state.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    if let Some(fd) = fd {
        // SAFETY: CMSG_* macros on a correctly sized, aligned control buffer.
        unsafe {
            hdr.msg_control = cbuf.as_mut_ptr().cast();
            hdr.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&hdr);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            libc::CMSG_DATA(cmsg).cast::<RawFd>().write_unaligned(fd);
        }
    }
    // SAFETY: `hdr` references live buffers.
    let n = unsafe { libc::sendmsg(sock, &hdr, libc::MSG_NOSIGNAL) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Receives one message and at most one `SCM_RIGHTS` descriptor; `Ok(None)` on EOF.
pub fn recv_msg(sock: RawFd) -> io::Result<Option<(String, Option<OwnedFd>)>> {
    let mut buf = [0u8; 4096];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut cbuf = [0u64; CMSG_BUF / 8];
    // SAFETY: `msghdr` is plain data; zero is a valid initial state.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cbuf.as_mut_ptr().cast();
    hdr.msg_controllen = CMSG_BUF as _;
    // SAFETY: `hdr` references live buffers.
    let n = unsafe { libc::recvmsg(sock, &mut hdr, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n == 0 {
        return Ok(None);
    }
    let mut fd = None;
    // SAFETY: walking the control buffer the kernel just filled.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&hdr);
        if !cmsg.is_null()
            && (*cmsg).cmsg_level == libc::SOL_SOCKET
            && (*cmsg).cmsg_type == libc::SCM_RIGHTS
        {
            let raw = libc::CMSG_DATA(cmsg).cast::<RawFd>().read_unaligned();
            fd = Some(OwnedFd::from_raw_fd(raw));
        }
    }
    let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
    Ok(Some((text, fd)))
}
